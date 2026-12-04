package dev.penflow

import android.app.Activity
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView

/**
 * Top-level entry. Wires the Surface, the network client, and the pen
 * capture together. Phase 1 is intentionally minimal — connect on launch,
 * forward pen events, render incoming video.
 */
class MainActivity : Activity() {

    private lateinit var surfaceView: SurfaceView
    private lateinit var statusView: TextView
    private lateinit var client: PenflowClient
    private lateinit var penCapture: PenInputCapture
    private lateinit var touchCapture: TouchInputCapture

    @Volatile
    private var currentSurface: android.view.Surface? = null

    /** Rect (root-view pixels) the SurfaceView covers; smaller than the
     *  root when source aspect ≠ panel. Recomputed on each Connected. */
    @Volatile
    private var activeRect: Rect = Rect()

    /** Mirrors the PC's CLIENT_CONFIG SCREEN_OFF bit. Sticky per
     *  session; re-evaluated on reconnect. */
    @Volatile
    private var screenOff: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        setContentView(R.layout.activity_main)
        surfaceView = findViewById(R.id.video_surface)
        statusView = findViewById(R.id.status)

        // Hide system UI for fullscreen pen-display experience.
        window.decorView.systemUiVisibility = (
            View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
            View.SYSTEM_UI_FLAG_FULLSCREEN or
            View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
            View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
            View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or
            View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
        )

        surfaceView.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                currentSurface = holder.surface
                Log.i(TAG, "surface ready ${surfaceView.width}x${surfaceView.height}")
                if (::client.isInitialized) client.onSurfaceReady(holder.surface)
            }

            override fun surfaceChanged(holder: SurfaceHolder, fmt: Int, w: Int, h: Int) {
                currentSurface = holder.surface
            }

            override fun surfaceDestroyed(holder: SurfaceHolder) {
                currentSurface = null
                if (::client.isInitialized) client.onSurfaceLost()
            }
        })

        // Capture pen events anywhere on the root view.
        val root = findViewById<View>(android.R.id.content)
        root.isFocusable = true
        root.isFocusableInTouchMode = true
        // Deliver pen (and touch) events as they arrive instead of batched to the
        // next vsync: up to a frame less pen latency (Android 11+).
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            root.requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_POINTER)
        }

        penCapture = PenInputCapture(
            activeRect = { activeRect },
            onEvent = { sample ->
                client.sendPenEvent(sample)
            }
        )

        touchCapture = TouchInputCapture(
            activeRect = { activeRect },
            onSnapshot = { snap ->
                client.sendTouchSnapshot(snap)
            }
        )

        // Both touch and hover events go through dispatchGenericMotionEvent /
        // dispatchTouchEvent. Subclassing the root view would be cleaner;
        // for now we override the activity-level hooks below.

        val hud = findViewById<HudView>(R.id.hud)

        client = PenflowClient(
            abstractName = "penflow",
            onState = { st -> runOnUiThread { renderState(st) } },
            surfaceProvider = { currentSurface },
            hud = hud,
            onClientConfig = { cfg ->
                runOnUiThread {
                    val vis = if (cfg.hudEnabled) android.view.View.VISIBLE
                              else android.view.View.GONE
                    // The HUD toggle hides BOTH overlays the user sees on the
                    // tablet: the right-side latency panel (HudView) and the
                    // top-left status / resolution readout. They're separate
                    // Views but conceptually one "instrumentation overlay".
                    hud.visibility = vis
                    statusView.visibility = vis

                    // Screen-off: hide the video surface and dim the panel
                    // (no video will arrive). Pen + touch input still flow.
                    screenOff = cfg.screenOff
                    surfaceView.visibility =
                        if (cfg.screenOff) android.view.View.GONE
                        else android.view.View.VISIBLE
                    applyScreenBrightness(cfg.screenOff)
                    applyKeepScreenOn(cfg.screenOff)
                }
            },
        )
    }

    override fun onStart() {
        super.onStart()
        // Back within the grace period: the session never ended.
        client.cancelPendingDisconnect()
        if (!client.isRunning) client.connect(detectDeviceCaps())
    }

    override fun onStop() {
        // The tablet's screen turned off (or another app came to the
        // front). Ending the session right away removed the PC's virtual
        // display, and Windows moved its windows to the main screen; a
        // short sleep now keeps the session, and the video resumes with a
        // keyframe when the screen comes back.
        client.disconnectAfter(SLEEP_GRACE_MS)
        super.onStop()
    }

    override fun onDestroy() {
        client.close()
        super.onDestroy()
    }

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        // Pen events first (they use a different toolType so don't conflict with
        // touch). If the pen capture rejects the event (toolType=FINGER), fall
        // through to touch capture.
        if (penCapture.consume(ev)) return true
        if (touchCapture.consume(ev)) return true
        return super.dispatchTouchEvent(ev)
    }

    override fun dispatchGenericMotionEvent(ev: MotionEvent): Boolean {
        // Hover events from the pen go through here while not contacting.
        if (penCapture.consume(ev)) return true
        return super.dispatchGenericMotionEvent(ev)
    }

    private fun renderState(st: PenflowClient.State) {
        if (st !is PenflowClient.State.Connected) {
            // Session over: hand the display back to the system timeout,
            // and undo the screen-off dimming so the status is readable
            // (it used to stay black until the next session).
            applyKeepScreenOn(false)
            if (screenOff) applyScreenBrightness(false)
        }
        statusView.text = when (st) {
            PenflowClient.State.Disconnected -> "disconnected"
            PenflowClient.State.Connecting -> "connecting…"
            is PenflowClient.State.Connected -> if (screenOff)
                "pen tablet — display off (${st.width}x${st.height} target)"
            else
                "connected ${st.width}x${st.height}@${st.fps}"
            is PenflowClient.State.Error -> "error: ${st.message}"
        }
        if (st is PenflowClient.State.Connected) {
            // Run the contain layout in both modes so activeRect preserves
            // the target monitor's aspect ratio — otherwise pen strokes
            // would be stretched in screen_off when panel and monitor
            // aspects differ. SurfaceView resize is a no-op when GONE.
            // TODO: expose a "Mapping" setting in the GUI (aspect-fit /
            // stretch / custom rect) so power users can pick.
            applyContainLayout(st.width, st.height)
        }
    }

    /**
     * Keep the display on during an input-only (screen_off) session.
     *
     * Android stops the activity when the display times out, and onStop
     * ends the session. In input-only mode the panel is already dimmed to
     * the minimum, so a pause in drawing longer than the timeout used to
     * drop the connection until the user pressed the power button. Mirror
     * and extend sessions keep following the system timeout, as decided in
     * 93ea1d2.
     */
    private fun applyKeepScreenOn(on: Boolean) {
        val flag = WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON
        val isOn = (window.attributes.flags and flag) != 0
        if (on == isOn) return
        if (on) window.addFlags(flag) else window.clearFlags(flag)
        Log.i(TAG, "keep screen on = $on")
    }

    /** Per-window brightness override; no WRITE_SETTINGS needed. */
    private fun applyScreenBrightness(dim: Boolean) {
        val lp = window.attributes
        val target = if (dim) {
            WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_OFF
        } else {
            WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
        }
        if (lp.screenBrightness != target) {
            lp.screenBrightness = target
            window.attributes = lp
            Log.i(TAG, "screen_off=$dim — brightness override = $target")
        }
    }

    /** Contain-fit the SurfaceView to source dimensions. Posted to root
     *  so layout has finished — `Connected` can fire before `onLayout`. */
    private fun applyContainLayout(sourceWidth: Int, sourceHeight: Int) {
        if (sourceWidth <= 0 || sourceHeight <= 0) return
        val root = findViewById<View>(android.R.id.content)
        root.post {
            val pw = root.width
            val ph = root.height
            if (pw <= 0 || ph <= 0) return@post

            // contain: smaller scale fits both axes; other axis = bars.
            val scale = minOf(pw.toFloat() / sourceWidth, ph.toFloat() / sourceHeight)
            val rectW = (sourceWidth * scale).toInt().coerceAtLeast(1)
            val rectH = (sourceHeight * scale).toInt().coerceAtLeast(1)
            val left = (pw - rectW) / 2
            val top = (ph - rectH) / 2

            activeRect = Rect(left, top, left + rectW, top + rectH)

            val lp = surfaceView.layoutParams as? FrameLayout.LayoutParams
                ?: FrameLayout.LayoutParams(rectW, rectH)
            lp.width = rectW
            lp.height = rectH
            lp.gravity = Gravity.CENTER
            surfaceView.layoutParams = lp

            Log.i(TAG, "contain layout: panel=${pw}x${ph} source=${sourceWidth}x${sourceHeight} active=$activeRect")
        }
    }

    /**
     * Reports our static device capabilities to the PC. These are read
     * from the actual InputDevice when possible, with safe defaults for
     * the Wacom Pro Pen 3 if no device is enumerated yet.
     */
    private fun detectDeviceCaps(): PenflowClient.DeviceCaps {
        val display = windowManager.defaultDisplay
        val size = android.graphics.Point()
        @Suppress("DEPRECATION")
        display.getRealSize(size)

        // Defaults match Wacom Pro Pen 3 specs. Android InputDevice
        // normalizes pressure to 0..1, so reading getMotionRange().max
        // for AXIS_PRESSURE always yields 1.0 — useless. We hardcode the
        // raw resolution because PEN_EVENT carries normalized floats over
        // the wire anyway, and this field is informational for the PC.
        val pressureMax = 8191
        var tiltMin = -90
        var tiltMax = 90
        val buttons = 3

        // Read real tilt range from any present stylus InputDevice.
        for (id in android.view.InputDevice.getDeviceIds()) {
            val dev = android.view.InputDevice.getDevice(id) ?: continue
            if (dev.sources and android.view.InputDevice.SOURCE_STYLUS == 0) continue
            dev.getMotionRange(MotionEvent.AXIS_TILT)?.let {
                // AXIS_TILT in Android is reported in radians.
                tiltMin = Math.toDegrees(it.min.toDouble()).toInt()
                tiltMax = Math.toDegrees(it.max.toDouble()).toInt()
            }
            break
        }

        return PenflowClient.DeviceCaps(
            displayWidth = size.x,
            displayHeight = size.y,
            penMaxPressure = pressureMax,
            penTiltMinDeg = tiltMin,
            penTiltMaxDeg = tiltMax,
            penButtonsCount = buttons,
            codecCaps = MediaCodecCaps.queryHardwareDecodeBitmask(),
        )
    }

    companion object {
        private const val TAG = "MainActivity"
        /** How long the session survives the screen being off. */
        private const val SLEEP_GRACE_MS = 5 * 60_000L
    }
}

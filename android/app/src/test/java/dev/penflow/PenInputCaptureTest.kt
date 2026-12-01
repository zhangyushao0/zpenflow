package dev.penflow

import android.view.MotionEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Scenario tests for the pen decoder: scripted MotionEvent-shaped input in,
 * wire samples out. Runs on the plain JVM through [PenMotion].
 */
class PenInputCaptureTest {

    private class Ev(
        override val actionMasked: Int,
        val px: Float,
        val py: Float,
        override val eventTime: Long,
        override val buttonState: Int = 0,
        val p: Float = 0f,
        val tools: IntArray = intArrayOf(MotionEvent.TOOL_TYPE_STYLUS),
        override val actionIndex: Int = 0,
    ) : PenMotion {
        override val pointerCount get() = tools.size
        override val historySize get() = 0
        override fun toolType(i: Int) = tools[i]
        override fun x(i: Int) = px
        override fun y(i: Int) = py
        override fun pressure(i: Int) = p
        override fun tilt(i: Int) = 0f
        override fun orientation(i: Int) = 0f
        override fun historicalX(i: Int, h: Int) = px
        override fun historicalY(i: Int, h: Int) = py
        override fun historicalPressure(i: Int, h: Int) = p
        override fun historicalEventTime(h: Int) = eventTime
    }

    /** Manual clock for the decoder's deferred work. */
    private class FakeScheduler : PenScheduler {
        var now = 0L
        private val pending = mutableListOf<Pair<Long, () -> Unit>>()
        override fun schedule(delayMs: Long, block: () -> Unit): () -> Unit {
            val entry = (now + delayMs) to block
            pending.add(entry)
            return { pending.remove(entry) }
        }
        fun advance(ms: Long) {
            now += ms
            pending.filter { it.first <= now }.forEach { pending.remove(it); it.second() }
        }
    }

    private val out = mutableListOf<PenInputCapture.PenSample>()
    private val scheduler = FakeScheduler()
    private var rect = PenInputCapture.ActiveRect(0, 0, 1000, 1000)
    private val cap = PenInputCapture({ rect }, { out.add(it) }, scheduler)

    private var t = 1000L
    private fun send(action: Int, x: Float = 500f, y: Float = 500f, buttons: Int = 0, p: Float = 0f) {
        t += 8
        scheduler.advance(8)
        cap.consume(Ev(action, x, y, t, buttons, p))
    }

    private fun phases() = out.map { it.phase }

    @Test
    fun strokePhases() {
        send(MotionEvent.ACTION_HOVER_ENTER)
        send(MotionEvent.ACTION_DOWN, p = 0.5f)
        send(MotionEvent.ACTION_MOVE, x = 510f, p = 0.5f)
        send(MotionEvent.ACTION_UP, x = 510f)
        assertEquals(listOf(0, 1, 2, 3), phases())
        assertEquals(0.51f, out[2].xNorm, 1e-4f)
    }

    /**
     * Android's input dispatcher sends ACTION_HOVER_EXIT right before
     * ACTION_DOWN when a hovering stylus touches the screen. Forwarding it as
     * "pen left proximity" made every stroke reach the PC as leave + brand new
     * pen arrival with the tip already down, and released/re-pressed any held
     * barrel binding at every stroke start.
     */
    @Test
    fun hoverExitBeforeDownIsNotALeave() {
        send(MotionEvent.ACTION_HOVER_ENTER)
        send(MotionEvent.ACTION_HOVER_MOVE)
        send(MotionEvent.ACTION_HOVER_EXIT)
        send(MotionEvent.ACTION_DOWN, p = 0.5f)
        send(MotionEvent.ACTION_MOVE, p = 0.5f)
        send(MotionEvent.ACTION_UP)
        send(MotionEvent.ACTION_HOVER_ENTER, x = 600f)
        scheduler.advance(1000)
        assertEquals(listOf(0, 0, 1, 2, 3, 0), phases())
    }

    /** A real proximity exit still reaches the PC, after a short grace period. */
    @Test
    fun realHoverExitEmitsLeave() {
        send(MotionEvent.ACTION_HOVER_MOVE, x = 300f)
        send(MotionEvent.ACTION_HOVER_EXIT, x = 300f)
        scheduler.advance(1000)
        assertEquals(listOf(0, 4), phases())
        assertEquals(0.3f, out.last().xNorm, 1e-4f)
    }

    @Test
    fun cancelEmitsLeaveImmediately() {
        send(MotionEvent.ACTION_DOWN, p = 0.5f)
        send(MotionEvent.ACTION_CANCEL)
        assertEquals(listOf(1, 4), phases())
    }

    /**
     * Lifting the pen while it is over a letterbox bar used to drop the UP
     * entirely: the PC kept the tip down until the next stroke, which then
     * continued the old stroke instead of starting a new one.
     */
    @Test
    fun upInLetterboxStillReachesPc() {
        rect = PenInputCapture.ActiveRect(0, 100, 1000, 700)
        send(MotionEvent.ACTION_HOVER_MOVE, y = 400f)
        send(MotionEvent.ACTION_DOWN, y = 400f, p = 0.5f)
        send(MotionEvent.ACTION_MOVE, y = 120f, p = 0.5f)
        send(MotionEvent.ACTION_MOVE, y = 50f, p = 0.5f)   // into the bar: dropped
        send(MotionEvent.ACTION_UP, y = 50f)               // lift in the bar
        assertEquals(listOf(0, 1, 2, 3), phases())
        // UP lands where the stroke last was, not teleported.
        assertEquals(out[2].yNorm, out[3].yNorm, 1e-6f)
    }

    @Test
    fun leaveInLetterboxStillReachesPc() {
        rect = PenInputCapture.ActiveRect(0, 100, 1000, 700)
        send(MotionEvent.ACTION_HOVER_MOVE, y = 400f)
        send(MotionEvent.ACTION_HOVER_MOVE, y = 50f)       // dropped
        send(MotionEvent.ACTION_HOVER_EXIT, y = 50f)
        scheduler.advance(1000)
        assertEquals(listOf(0, 4), phases())
    }

    /** Pressing both stylus buttons together must not flap 0b100 → 0b011. */
    @Test
    fun chordStaysTertiaryWhileHeld() {
        val both = MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_STYLUS_SECONDARY
        send(MotionEvent.ACTION_HOVER_MOVE)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = both)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = both)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = both)
        send(MotionEvent.ACTION_HOVER_MOVE)
        assertEquals(listOf(0, 0b100, 0b100, 0b100, 0), out.map { it.buttons })
    }

    @Test
    fun singleButtonsDecode() {
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = MotionEvent.BUTTON_STYLUS_PRIMARY)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = MotionEvent.BUTTON_STYLUS_SECONDARY)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = MotionEvent.BUTTON_TERTIARY)
        assertEquals(listOf(0b001, 0b010, 0b100), out.map { it.buttons })
    }

    /** Palm lands first: the pen is pointer 1, and still drives the stroke. */
    @Test
    fun penAtHigherPointerIndex() {
        val tools = intArrayOf(MotionEvent.TOOL_TYPE_FINGER, MotionEvent.TOOL_TYPE_STYLUS)
        t += 8
        cap.consume(Ev(MotionEvent.ACTION_POINTER_DOWN, 500f, 500f, t, p = 0.5f, tools = tools, actionIndex = 1))
        t += 8
        cap.consume(Ev(MotionEvent.ACTION_MOVE, 510f, 500f, t, p = 0.5f, tools = tools))
        assertEquals(listOf(1, 2), phases())
        assertTrue(out.all { it.tool == 0 })
    }

    /** Staggered release of a chord stays btn3 until both bits are clear. */
    @Test
    fun chordStaggeredReleaseHasNoPhantomButton() {
        val both = MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_STYLUS_SECONDARY
        send(MotionEvent.ACTION_HOVER_MOVE)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = both)
        send(MotionEvent.ACTION_HOVER_MOVE, buttons = MotionEvent.BUTTON_STYLUS_SECONDARY)
        send(MotionEvent.ACTION_HOVER_MOVE)
        assertEquals(listOf(0, 0b100, 0b100, 0), out.map { it.buttons })
    }

    /** A tap made entirely inside a letterbox bar sends nothing at all. */
    @Test
    fun tapInsideBarSendsNothing() {
        rect = PenInputCapture.ActiveRect(0, 100, 1000, 700)
        send(MotionEvent.ACTION_HOVER_MOVE, y = 50f, buttons = MotionEvent.BUTTON_STYLUS_PRIMARY)
        send(MotionEvent.ACTION_DOWN, y = 50f, p = 0.5f, buttons = MotionEvent.BUTTON_STYLUS_PRIMARY)
        send(MotionEvent.ACTION_UP, y = 50f, buttons = MotionEvent.BUTTON_STYLUS_PRIMARY)
        send(MotionEvent.ACTION_HOVER_EXIT, y = 50f)
        scheduler.advance(1000)
        assertEquals(emptyList<Int>(), phases())
    }

    /** An UP from inside a bar keeps the buttons the PC already has. */
    @Test
    fun barTerminalKeepsKnownButtons() {
        rect = PenInputCapture.ActiveRect(0, 100, 1000, 700)
        send(MotionEvent.ACTION_DOWN, y = 400f, p = 0.5f)
        send(MotionEvent.ACTION_UP, y = 50f, buttons = MotionEvent.BUTTON_STYLUS_PRIMARY)
        assertEquals(listOf(0, 0), out.map { it.buttons })
    }
}

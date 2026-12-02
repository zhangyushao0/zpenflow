//! DXGI Output Duplication wrapper (Windows-only).
//!
//! References:
//!   - design.md §6.1 ("Capture Layer")
//!   - HANDOFF.md §1.2 (Sunshine MUST-adopt tricks)
//!   - HANDOFF.md §4.4b (DPI-awareness, multi-format DDA list)
//!
//! Sunshine `display_base.cpp` figured out most of the operational pitfalls
//! ten years ago; the comments below cite the specific tricks rather than
//! re-deriving them.

use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{
    DXGI_STATUS_OCCLUDED, E_ACCESSDENIED, E_INVALIDARG, S_OK, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8G8B8A8_UNORM,
    },
    IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
    DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};

use super::cursor_shape::{decode_shape, CursorShape};
use crate::d3d11::D3d11Context;
use crate::error::{ApiContext, EngineError, EngineResult};
use crate::monitors::MonitorInfo;

// SAFETY: All COM objects inside live on a single thread (the pipeline
// capture thread). DDA + D3D11 device with SetMultithreadProtected serialise
// access. Send is the move from the main thread that constructed the
// capturer to the pipeline thread; never &-shared across threads.
unsafe impl Send for DxgiCapturer {}

/// Holds an `IDXGIOutputDuplication` against a specific output, with
/// transparent recovery from `DXGI_ERROR_ACCESS_LOST` /
/// `DXGI_ERROR_ACCESS_DENIED`.
pub struct DxgiCapturer {
    /// Re-opened on every reinit (the duplication is bound to a specific
    /// IDXGIOutput instance; if the desktop session changes, we re-EnumOutputs).
    monitor: MonitorInfo,
    /// The D3D11 context whose device backs this duplication. The output
    /// MUST belong to the same adapter as `ctx.adapter` — checked in `new`.
    ctx: D3d11Context,
    /// `None` between releasing a lost duplication and opening its
    /// replacement (see [`DxgiCapturer::reinit`]).
    duplication: Option<IDXGIOutputDuplication>,
    /// Size and rotation of the frames this duplication delivers, from
    /// `DXGI_OUTDUPL_DESC`. On a rotated output the frames come in the
    /// display mode's unrotated orientation, so this differs from the
    /// desktop rectangle in `monitor`.
    mode: DuplicationMode,
    /// True iff a frame is currently held (between `acquire` and `release`).
    /// IDXGIOutputDuplication forbids re-acquiring while one is held.
    frame_held: bool,
    /// True iff we successfully called `SetThreadExecutionState` with
    /// `ES_DISPLAY_REQUIRED` and need to clear it on drop.
    display_required: bool,
    losses: LossTracker,
    /// Set while duplication can't be reopened for a reason that passes
    /// (see [`is_temporary_reopen_failure`]): when to try again, and since
    /// when it has been failing.
    reopen: Option<(Instant, Instant)>,
}

/// How often to try reopening duplication while the secure desktop (lock
/// screen, UAC prompt, Ctrl+Alt+Del) is up.
const REOPEN_RETRY: Duration = Duration::from_millis(250);

/// After this many losses without a frame, wait [`LOSS_BACKOFF`] before
/// each reopen, so a duplication that is lost right after every reopen
/// isn't recreated hundreds of times a second.
const LOSS_BACKOFF_AFTER: u32 = 10;
const LOSS_BACKOFF: Duration = Duration::from_millis(10);

/// Errors from reopening duplication that go away by themselves. While the
/// secure desktop is shown (UAC prompt, lock screen, Ctrl+Alt+Del) a user
/// process can't duplicate the output: `DuplicateOutput` fails with
/// E_ACCESSDENIED until it is dismissed. A disconnected remote session and
/// "too many duplications / fullscreen exclusive app" pass too.
pub fn is_temporary_reopen_failure(e: &EngineError) -> bool {
    match e {
        EngineError::Win32(w) | EngineError::Api { source: w, .. } => [
            E_ACCESSDENIED,
            DXGI_ERROR_ACCESS_DENIED,
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_SESSION_DISCONNECTED,
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
        ]
        .contains(&w.code()),
        _ => false,
    }
}

/// Desktop duplication can never work for this process on this output:
/// `DuplicateOutput` fails with DXGI_ERROR_UNSUPPORTED. On a laptop with
/// two GPUs this happens when the process runs on the dedicated GPU while
/// the screen is wired to the integrated one (the outputs then show up
/// under the dedicated adapter, but can't be duplicated from it).
pub fn is_unsupported_here(e: &EngineError) -> bool {
    match e {
        EngineError::Win32(w) | EngineError::Api { source: w, .. } => {
            w.code() == DXGI_ERROR_UNSUPPORTED
        }
        _ => false,
    }
}

/// Recognises a duplication that loses access over and over without ever
/// delivering a frame. A mode change or a fullscreen app costs one or two
/// `ACCESS_LOST`s; in a Hyper-V VM with a GPU partition every reopened
/// duplication is lost again within milliseconds, about 1000 times a
/// second, and no frame ever arrives.
#[derive(Debug, Default)]
pub struct LossTracker {
    /// Losses since the last delivered frame, and when the first of them was.
    count: u32,
    since: Option<Instant>,
}

impl LossTracker {
    /// This many losses without a frame in between...
    pub const LIMIT: u32 = 50;
    /// ...within this long means duplication doesn't work here.
    pub const WINDOW: Duration = Duration::from_secs(2);

    pub fn lost(&mut self, now: Instant) {
        match self.since {
            Some(t) if now.duration_since(t) <= Self::WINDOW => self.count += 1,
            _ => {
                self.since = Some(now);
                self.count = 1;
            }
        }
    }

    pub fn frame(&mut self) {
        *self = Self::default();
    }

    /// At least [`Self::LIMIT`] losses, the first of them no longer than
    /// [`Self::WINDOW`] ago. A burst that ended earlier (and was never
    /// followed by a frame because nothing changed on screen) doesn't count.
    pub fn keeps_losing(&self, now: Instant) -> bool {
        self.count >= Self::LIMIT
            && self
                .since
                .is_some_and(|t| now.duration_since(t) <= Self::WINDOW)
    }

    /// Forget the losses so far.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

/// One acquired DDA frame. Drops automatically release the duplication so the
/// next `acquire_frame` call works.
pub struct AcquiredFrame<'a> {
    pub texture: ID3D11Texture2D,
    pub captured_at: Instant,
    pub frame_info: DXGI_OUTDUPL_FRAME_INFO,
    capturer: &'a mut DxgiCapturer,
}

/// Cursor screen position reported alongside one DDA frame.
///
/// `visible == false` means the OS thinks the cursor is on a different
/// monitor, or hidden — the compositor should skip the blit.
/// Coordinates are in the duplicated output's local pixel space, with
/// origin (0,0) at the top-left of THIS monitor (not the virtual screen).
#[derive(Clone, Copy, Debug)]
pub struct PointerPosition {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

impl<'a> AcquiredFrame<'a> {
    /// True iff this frame's `LastPresentTime == 0`, meaning DDA had no new
    /// content but woke us up because the cursor moved. Encoder pipelines
    /// generally treat this as "no new frame, reuse keepalive".
    pub fn is_cursor_only(&self) -> bool {
        self.frame_info.LastPresentTime == 0
    }

    /// Cursor position iff DDA reports a non-zero `LastMouseUpdateTime`
    /// (i.e. the cursor moved since the previous frame). When `None`, the
    /// caller should reuse whatever position it last cached. The `visible`
    /// flag distinguishes "cursor is on this monitor" from "cursor is
    /// elsewhere or hidden" — the compositor blits only when visible.
    pub fn pointer_position(&self) -> Option<PointerPosition> {
        if self.frame_info.LastMouseUpdateTime == 0 {
            return None;
        }
        Some(PointerPosition {
            x: self.frame_info.PointerPosition.Position.x,
            y: self.frame_info.PointerPosition.Position.y,
            visible: self.frame_info.PointerPosition.Visible.as_bool(),
        })
    }

    /// Pull the latest cursor shape from DDA, if this frame includes one.
    ///
    /// `frame_info.PointerShapeBufferSize == 0` means "no shape change
    /// this frame, reuse the one you already have." For non-zero values we
    /// allocate (or reuse) a buffer of that size, call `GetFramePointerShape`,
    /// and decode into the engine-side BGRA representation.
    ///
    /// Returns `Ok(None)` when no shape was provided this frame.
    pub fn take_shape_update(&mut self) -> EngineResult<Option<CursorShape>> {
        let needed = self.frame_info.PointerShapeBufferSize;
        if needed == 0 {
            return Ok(None);
        }
        let mut buf = vec![0u8; needed as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required: u32 = 0;
        let Some(dup) = self.capturer.duplication.as_ref() else {
            return Ok(None);
        };
        unsafe {
            dup.GetFramePointerShape(needed, buf.as_mut_ptr() as *mut _, &mut required, &mut info)?;
        }
        // The buffer may not be entirely filled — `required` is the actual
        // payload length when smaller than `needed`. Truncate so decode
        // sees only valid bytes.
        if (required as usize) < buf.len() {
            buf.truncate(required as usize);
        }
        let shape = decode_shape(
            info.Type,
            info.Width,
            info.Height,
            info.Pitch,
            info.HotSpot.x,
            info.HotSpot.y,
            &buf,
        )?;
        Ok(Some(shape))
    }
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        if self.capturer.frame_held {
            if let Some(dup) = &self.capturer.duplication {
                let _ = unsafe { dup.ReleaseFrame() };
            }
            self.capturer.frame_held = false;
        }
    }
}

impl DxgiCapturer {
    /// Create a capturer for the given monitor. The provided `D3d11Context`
    /// MUST be on the same adapter that owns the monitor (LUID-equality);
    /// otherwise `DuplicateOutput1` fails with E_INVALIDARG.
    pub fn new(ctx: D3d11Context, monitor: MonitorInfo) -> EngineResult<Self> {
        if ctx.adapter_luid != monitor.adapter_luid {
            return Err(EngineError::AdapterMismatch {
                output_luid: monitor.adapter_luid,
                device_luid: ctx.adapter_luid,
            });
        }

        let output = monitor.open_output(&ctx.adapter)?;
        let duplication = create_duplication(&output, &ctx)?;
        let mode = DuplicationMode::of(&duplication);
        if mode.rotation != 1 {
            eprintln!(
                "[dxgi] {} is rotated (DXGI rotation {}); capturing {}x{} frames in the mode's orientation",
                monitor.device_name, mode.rotation, mode.width, mode.height
            );
        }

        // The "keep the display on" request is taken in `acquire_frame`, not
        // here: it belongs to the calling thread, and the engine creates the
        // capturer on one thread (a long-lived tokio worker) but captures
        // and drops it on another. Taken here, Drop cleared it on the wrong
        // thread and the PC's display never slept again after a session.
        Ok(Self {
            mode,
            monitor,
            ctx,
            duplication: Some(duplication),
            frame_held: false,
            display_required: false,
            losses: LossTracker::default(),
            reopen: None,
        })
    }

    /// Has duplication kept losing access without delivering a frame
    /// (see [`LossTracker`])? Then it won't work on this system and the
    /// caller should capture another way.
    pub fn keeps_losing_access(&self) -> bool {
        self.losses.keeps_losing(Instant::now())
    }

    /// Forget earlier losses, e.g. those while the secure desktop was up.
    pub fn forget_losses(&mut self) {
        self.losses.reset();
    }

    pub fn losses_without_frame(&self) -> u32 {
        self.losses.count()
    }

    /// Size of the captured frames (the display mode's unrotated size).
    pub fn output_size(&self) -> (u32, u32) {
        (self.mode.width, self.mode.height)
    }

    /// Size and rotation of the captured frames.
    pub fn mode(&self) -> DuplicationMode {
        self.mode
    }

    pub fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }

    pub fn d3d11(&self) -> &D3d11Context {
        &self.ctx
    }

    /// Block for up to `timeout` waiting for the next frame.
    ///
    /// Returns:
    ///   - `Ok(Some(frame))` — frame ready; drop the `AcquiredFrame` to release.
    ///   - `Ok(None)` — DDA timeout (no new content within `timeout`). Caller
    ///     typically falls back to keepalive frame.
    ///   - `Err(EngineError::Win32)` — fatal HRESULT after recovery attempt.
    pub fn acquire_frame(&mut self, timeout: Duration) -> EngineResult<Option<AcquiredFrame<'_>>> {
        // Sunshine display_base.cpp:239 — without ES_DISPLAY_REQUIRED, an idle
        // desktop sleeps the monitor → AcquireNextFrame returns ACCESS_LOST →
        // reinit wakes the monitor → infinite cycle. The request is per
        // thread: take it on the thread that captures (and later drops the
        // capturer, which clears it in Drop). SetThreadExecutionState
        // returns 0 on failure (not an HRESULT).
        if !self.display_required {
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
            self.display_required = prev.0 != 0;
        }
        if self.frame_held {
            // Defensive: previous AcquiredFrame must have been dropped. If we
            // ever see this, fix the caller — DDA refuses re-acquire otherwise.
            if let Some(dup) = &self.duplication {
                let _ = unsafe { dup.ReleaseFrame() };
            }
            self.frame_held = false;
        }

        if let Some((next, since)) = self.reopen {
            let now = Instant::now();
            if now < next {
                // Nothing to capture meanwhile; the pipeline repeats the
                // last frame. Wait like a timeout would.
                std::thread::sleep((next - now).min(timeout));
                return Ok(None);
            }
            match self.reinit() {
                Ok(()) => {
                    eprintln!(
                        "[dxgi] duplication of {} reopened after {:?}",
                        self.monitor.device_name,
                        since.elapsed()
                    );
                    self.reopen = None;
                }
                Err(e) if is_temporary_reopen_failure(&e) => {
                    self.reopen = Some((Instant::now() + REOPEN_RETRY, since));
                    return Ok(None);
                }
                Err(e) => return Err(e),
            }
        }

        let Some(dup) = &self.duplication else {
            // Released, and its replacement couldn't be opened yet.
            let now = Instant::now();
            self.reopen = Some((now + REOPEN_RETRY, now));
            return Ok(None);
        };
        let timeout_ms = clamp_timeout_ms(timeout);
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let r = unsafe { dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) };

        match r {
            Ok(()) => {
                self.frame_held = true;
                self.losses.frame();
                let resource = resource.ok_or_else(|| {
                    EngineError::Win32(windows::core::Error::from_hresult(E_INVALIDARG))
                })?;
                let texture: ID3D11Texture2D = resource.cast()?;
                Ok(Some(AcquiredFrame {
                    texture,
                    captured_at: Instant::now(),
                    frame_info,
                    capturer: self,
                }))
            }
            Err(e)
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT || e.code().0 == WAIT_TIMEOUT.0 as i32 =>
            {
                Ok(None)
            }
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST
                    || e.code() == DXGI_ERROR_ACCESS_DENIED
                    || e.code() == DXGI_ERROR_INVALID_CALL
                    || e.code() == DXGI_STATUS_OCCLUDED =>
            {
                // Transparent reinit: another fullscreen app stole the
                // duplication, or the desktop session was switched. If the
                // secure desktop is up (UAC prompt, lock screen), reopening
                // fails until it goes away: keep the session and retry
                // instead of ending it. Other failures end the session.
                //
                // Intel's driver (Iris Xe, Windows 11) reports the switch to
                // the lock screen as DXGI_ERROR_INVALID_CALL rather than
                // ACCESS_LOST; the duplication is just as dead.
                if e.code() == DXGI_ERROR_INVALID_CALL {
                    eprintln!(
                        "[dxgi] AcquireNextFrame on {}: invalid call (0x887A0001); reopening",
                        self.monitor.device_name
                    );
                }
                self.losses.lost(Instant::now());
                if self.losses.count() > LOSS_BACKOFF_AFTER {
                    // Lost again and again: don't reopen in a tight loop.
                    std::thread::sleep(LOSS_BACKOFF.min(timeout));
                }
                match self.reinit() {
                    Ok(()) => Ok(None),
                    Err(e) if is_temporary_reopen_failure(&e) => {
                        eprintln!(
                            "[dxgi] can't reopen duplication of {} ({e}); secure desktop or lock \
                             screen? Repeating the last frame and retrying every {:?}",
                            self.monitor.device_name, REOPEN_RETRY
                        );
                        let now = Instant::now();
                        self.reopen = Some((now + REOPEN_RETRY, now));
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(Err::<(), _>(e)
                .api("IDXGIOutputDuplication::AcquireNextFrame")
                .unwrap_err()),
        }
    }

    /// Tear down the existing duplication and create a new one against the
    /// same output. Used after `DXGI_ERROR_ACCESS_LOST` / `_ACCESS_DENIED`,
    /// which is also what a mode change, rotation or hotplug looks like.
    ///
    /// The output is looked up again by device name: after a hotplug the
    /// adapter's output indices can shift, and reopening by index used to
    /// capture a different monitor. If the display is gone, or now has a
    /// different size or rotation than the encoder was set up for, this
    /// fails with `DisplayChanged` instead of streaming a black or frozen
    /// picture.
    pub fn reinit(&mut self) -> EngineResult<()> {
        if self.frame_held {
            if let Some(dup) = &self.duplication {
                let _ = unsafe { dup.ReleaseFrame() };
            }
            self.frame_held = false;
        }
        // Release the lost duplication before opening a new one. Opened
        // while the old one was still alive, the new one kept losing access
        // after a lock screen or UAC prompt and never delivered a frame
        // (desktop PC with an NVIDIA GPU, laptop with an Intel GPU).
        self.duplication = None;
        let output = self.monitor.find_current_output()?.ok_or_else(|| {
            EngineError::DisplayChanged(format!("{} was disconnected", self.monitor.device_name))
        })?;
        let dup = create_duplication(&output, &self.ctx)?;
        let now = DuplicationMode::of(&dup);
        self.duplication = Some(dup);
        if let Some(why) = self.mode.change_to(&now) {
            return Err(EngineError::DisplayChanged(format!(
                "{}: {why}",
                self.monitor.device_name
            )));
        }
        Ok(())
    }
}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        if self.frame_held {
            if let Some(dup) = &self.duplication {
                let _ = unsafe { dup.ReleaseFrame() };
            }
        }
        if self.display_required {
            let _ = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

/// The frame size and rotation a duplication delivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DuplicationMode {
    pub width: u32,
    pub height: u32,
    /// `DXGI_MODE_ROTATION` (1 = identity, 2 = 90°, 3 = 180°, 4 = 270°).
    pub rotation: u32,
}

impl DuplicationMode {
    fn of(dup: &IDXGIOutputDuplication) -> Self {
        let d = unsafe { dup.GetDesc() };
        Self {
            width: d.ModeDesc.Width,
            height: d.ModeDesc.Height,
            rotation: d.Rotation.0 as u32,
        }
    }

    /// Why `now` can't continue a stream set up for `self`, if it can't.
    pub fn change_to(&self, now: &DuplicationMode) -> Option<String> {
        if (self.width, self.height) != (now.width, now.height) {
            Some(format!(
                "resolution {}x{} -> {}x{}",
                self.width, self.height, now.width, now.height
            ))
        } else if self.rotation != now.rotation {
            Some(format!(
                "rotation {} -> {}",
                rotation_degrees(self.rotation),
                rotation_degrees(now.rotation)
            ))
        } else {
            None
        }
    }
}

fn rotation_degrees(dxgi: u32) -> u32 {
    match dxgi {
        2 => 90,
        3 => 180,
        4 => 270,
        _ => 0,
    }
}

/// Run `IDXGIOutput5::DuplicateOutput1` with the design's 4-format scan-out
/// preference list (gate-2 finding: a single-format list silently fails on
/// some configurations and falls back to `IDXGIOutput1::DuplicateOutput`).
/// Falls back to `IDXGIOutput1::DuplicateOutput` if the Output5 path errors
/// or the interface isn't available.
fn create_duplication(
    output: &IDXGIOutput,
    ctx: &D3d11Context,
) -> EngineResult<IDXGIOutputDuplication> {
    if let Ok(o5) = output.cast::<IDXGIOutput5>() {
        let formats = [
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
        ];
        match unsafe { o5.DuplicateOutput1(&ctx.device, 0, &formats) } {
            Ok(d) => return Ok(d),
            Err(e) => {
                // Some adapters (older Intel, virtual displays) reject Output5;
                // fall through to the simpler API. Keep the reason: if the
                // fallback fails too, this is usually the more telling one.
                eprintln!(
                    "[dxgi] DuplicateOutput1 failed: {} (HRESULT 0x{:08X}); trying DuplicateOutput",
                    e.message(),
                    e.code().0
                );
            }
        }
    }
    let o1: IDXGIOutput1 = output.cast().api("IDXGIOutput -> IDXGIOutput1")?;
    Ok(unsafe {
        o1.DuplicateOutput(&ctx.device)
            .api("IDXGIOutput1::DuplicateOutput (desktop duplication)")?
    })
}

fn clamp_timeout_ms(d: Duration) -> u32 {
    let ms = d.as_millis();
    if ms == 0 {
        // 0 means "poll, return immediately if no frame" — the kernel APIs
        // accept 0 explicitly.
        return 0;
    }
    if ms > u32::MAX as u128 {
        u32::MAX
    } else {
        ms as u32
    }
}

// Suppress "unused" for symbols only consumed via `match arms`.
#[allow(dead_code)]
fn _ok_alias() -> windows::core::HRESULT {
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d11::create_dxgi_factory;

    #[test]
    fn secure_desktop_failures_are_temporary() {
        use crate::error::ApiContext;
        let api = |code: windows::core::HRESULT| -> EngineError {
            let r: Result<(), windows::core::Error> = Err(windows::core::Error::from_hresult(code));
            r.api("IDXGIOutput1::DuplicateOutput (desktop duplication)")
                .unwrap_err()
        };
        // What DuplicateOutput returns while a UAC prompt or the lock
        // screen is up, however the error was wrapped.
        assert!(is_temporary_reopen_failure(&api(E_ACCESSDENIED)));
        assert!(is_temporary_reopen_failure(&EngineError::Win32(
            windows::core::Error::from_hresult(E_ACCESSDENIED)
        )));
        assert!(is_temporary_reopen_failure(&api(
            DXGI_ERROR_SESSION_DISCONNECTED
        )));
        assert!(is_temporary_reopen_failure(&api(
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        )));
        // A display that went away or changed mode ends the session.
        assert!(!is_temporary_reopen_failure(&EngineError::DisplayChanged(
            "\\\\.\\DISPLAY2 was disconnected".into()
        )));
        assert!(!is_temporary_reopen_failure(&api(E_INVALIDARG)));
    }

    #[test]
    fn hybrid_gpu_refusal_is_recognised() {
        let api = |code: windows::core::HRESULT| -> EngineError {
            let r: Result<(), windows::core::Error> = Err(windows::core::Error::from_hresult(code));
            r.api("IDXGIOutput1::DuplicateOutput (desktop duplication)")
                .unwrap_err()
        };
        // Issue #47: a GTX 960M laptop, 0x887A0004 from DuplicateOutput.
        assert!(is_unsupported_here(&api(DXGI_ERROR_UNSUPPORTED)));
        assert!(!is_unsupported_here(&api(E_ACCESSDENIED)));
        assert!(!is_unsupported_here(&EngineError::DisplayChanged(
            "\\\\.\\DISPLAY2 was disconnected".into()
        )));
    }

    #[test]
    fn a_loss_storm_is_recognised() {
        let mut t = LossTracker::default();
        let start = Instant::now();
        // The GPU-partition VM: a loss every millisecond, never a frame.
        for i in 0..LossTracker::LIMIT {
            let now = start + Duration::from_millis(i as u64);
            assert!(!t.keeps_losing(now), "after {i} losses");
            t.lost(now);
        }
        assert!(t.keeps_losing(start + Duration::from_millis(LossTracker::LIMIT as u64)));
    }

    #[test]
    fn occasional_losses_are_not_a_storm() {
        let mut t = LossTracker::default();
        let start = Instant::now();
        // Many losses, but a frame in between each few (fullscreen apps
        // coming and going): never a storm.
        for i in 0..(LossTracker::LIMIT * 4) {
            let now = start + Duration::from_millis(i as u64);
            t.lost(now);
            if i % 3 == 2 {
                t.frame();
            }
            assert!(!t.keeps_losing(now));
        }
        // Losses spread out so the window keeps restarting: no storm.
        let mut t = LossTracker::default();
        let mut now = start;
        for i in 0..(LossTracker::LIMIT * 2) {
            now = start + LossTracker::WINDOW * i + Duration::from_millis(1);
            t.lost(now);
        }
        assert!(!t.keeps_losing(now));
    }

    #[test]
    fn a_burst_that_ended_is_not_a_storm() {
        // A real PC after a UAC prompt: a burst of losses, then nothing
        // changes on screen, so no frame resets the count. Once the burst
        // is older than the window it no longer means duplication is broken.
        let mut t = LossTracker::default();
        let start = Instant::now();
        for i in 0..LossTracker::LIMIT {
            t.lost(start + Duration::from_millis(i as u64));
        }
        assert!(t.keeps_losing(start + Duration::from_millis(100)));
        assert!(!t.keeps_losing(start + LossTracker::WINDOW + Duration::from_millis(1)));
        t.reset();
        assert!(!t.keeps_losing(start + Duration::from_millis(100)));
    }

    #[test]
    fn a_new_size_or_rotation_ends_the_stream() {
        let m = |width, height, rotation| DuplicationMode {
            width,
            height,
            rotation,
        };
        let start = m(2880, 1800, 1);
        assert_eq!(start.change_to(&m(2880, 1800, 1)), None);
        assert_eq!(
            start.change_to(&m(1920, 1200, 1)).as_deref(),
            Some("resolution 2880x1800 -> 1920x1200")
        );
        // Rotating keeps the mode's size but turns the picture.
        assert_eq!(
            start.change_to(&m(2880, 1800, 2)).as_deref(),
            Some("rotation 0 -> 90")
        );
    }
    use crate::monitors;

    /// The engine creates the capturer on the thread that starts it (a
    /// tokio worker, which lives as long as the app) and then moves it to
    /// the capture thread, which acquires frames and drops it. The
    /// "keep the display on" request must not stay behind on the creating
    /// thread, or the PC's display never sleeps again after a session.
    #[test]
    #[ignore = "requires real D3D11 hardware (DXGI Desktop Duplication); GitHub windows-latest VM has no GPU"]
    fn display_request_does_not_outlive_the_capturer() {
        let _g = crate::test_lock::DDA_LOCK.lock().unwrap();
        let factory = create_dxgi_factory().expect("factory");
        let mons = monitors::enumerate(&factory).expect("enumerate");
        let mon = mons
            .iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software)
            .expect("at least one attached non-software output")
            .clone();
        let adapter = mon.open_adapter(&factory).expect("open adapter");
        let ctx = D3d11Context::create_on_adapter(adapter).expect("d3d11 ctx");
        let cap = DxgiCapturer::new(ctx, mon).expect("capturer");
        std::thread::spawn(move || {
            let mut cap = cap;
            for _ in 0..3 {
                if cap.acquire_frame(Duration::from_millis(100)).is_ok() {
                    break;
                }
            }
            drop(cap);
        })
        .join()
        .unwrap();
        // Returns this thread's previous state (and clears it).
        let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        assert_eq!(
            prev.0 & ES_DISPLAY_REQUIRED.0,
            0,
            "the creating thread still holds ES_DISPLAY_REQUIRED (state {:#x})",
            prev.0
        );
    }

    /// End-to-end: open the first attached output and grab one frame. The
    /// timeout is generous (500 ms); CI runs may legitimately have a static
    /// desktop and time out, so a None result is also acceptable.
    #[test]
    #[ignore = "requires real D3D11 hardware (DXGI Desktop Duplication); GitHub windows-latest VM has no GPU"]
    fn capture_one_frame() {
        let _g = crate::test_lock::DDA_LOCK.lock().unwrap();
        let factory = create_dxgi_factory().expect("factory");
        let mons = monitors::enumerate(&factory).expect("enumerate");
        let mon = mons
            .iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software)
            .expect("at least one attached non-software output")
            .clone();
        let adapter = mon.open_adapter(&factory).expect("open adapter");
        let ctx = D3d11Context::create_on_adapter(adapter).expect("d3d11 ctx");
        let mut cap = DxgiCapturer::new(ctx, mon).expect("capturer");
        let (w, h) = cap.output_size();
        assert!(w > 0 && h > 0, "output size was zero");

        // First call may legitimately hit ACCESS_LOST during session setup
        // (DDA can race); accept either Ok(Some), Ok(None), or one retry.
        let mut got_frame_or_timeout = false;
        for _ in 0..3 {
            match cap.acquire_frame(Duration::from_millis(500)) {
                Ok(_) => {
                    got_frame_or_timeout = true;
                    break;
                }
                Err(EngineError::Win32(_)) => continue,
                Err(e) => panic!("non-Win32 error: {e:?}"),
            }
        }
        assert!(
            got_frame_or_timeout,
            "DDA never returned a frame or timeout"
        );
    }
}

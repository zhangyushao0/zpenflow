//! Frame capture.
//!
//! Two Windows backends behind [`Capturer`]:
//! - `dxgi`: DXGI desktop duplication (DDA). Lowest latency, cursor
//!   reported separately.
//! - `wgc`: Windows.Graphics.Capture.
//!
//! Which one, on which GPU, is the route's choice (`crate::route`). While
//! streaming, a duplication that keeps losing access without delivering
//! frames (e.g. in a Hyper-V VM with a GPU partition) is replaced by WGC on
//! the same GPU, and the route is demoted for that display setup.
//!
//! While the PC is locked or a UAC prompt is up, the user's desktop is not
//! on screen; [`Capturer::user_desktop_shown`] reports that so the
//! pipeline streams black instead of what was (or, for WGC, still is)
//! behind the lock screen.

#[cfg(windows)]
pub mod cursor_shape;
#[cfg(windows)]
pub mod dxgi;
#[cfg(windows)]
pub mod wgc;

#[cfg(windows)]
pub use self::windows_capture::*;

#[cfg(windows)]
mod windows_capture {
    use std::time::{Duration, Instant};

    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    use super::cursor_shape::CursorShape;
    use super::dxgi::{AcquiredFrame, DuplicationMode, DxgiCapturer, PointerPosition};
    use super::wgc::{WgcCapturer, WgcFrame};
    use crate::d3d11::D3d11Context;
    use crate::error::{EngineError, EngineResult};
    use crate::monitors::MonitorInfo;
    use crate::route::{self, CaptureMethod};

    enum Backend {
        Dxgi(DxgiCapturer),
        Wgc(WgcCapturer),
    }

    pub struct Capturer {
        backend: Backend,
        /// Last answer of [`user_desktop_shown`] and when it was asked.
        desktop: Option<(bool, Instant)>,
        /// The desktop came back after being hidden: restart WGC. A WGC
        /// session stops delivering frames for good when the Windows
        /// session is disconnected and reconnected (seen in the test VM,
        /// e.g. switching to Remote Desktop and back).
        restart_wgc: bool,
        /// When the desktop last came back after being hidden. Losing
        /// duplication around a lock screen or UAC prompt is expected, so
        /// it doesn't count as "duplication doesn't work here" until
        /// [`SECURE_DESKTOP_SETTLE`] later.
        desktop_back_at: Option<Instant>,
        /// The display setup the route was chosen for (`Facts::setup_key`),
        /// to demote duplication there if it has to be replaced.
        setup_key: String,
        /// Replacing a failing duplication with WGC was tried and failed.
        wgc_switch_failed: bool,
    }

    /// How often [`Capturer::user_desktop_shown`] asks Windows.
    const DESKTOP_CHECK: Duration = Duration::from_millis(250);

    /// After a lock screen or UAC prompt goes away, desktop duplication can
    /// lose access dozens of times in a row before it delivers frames again
    /// (seen on a desktop PC with an NVIDIA GPU). Ignore losses for this
    /// long, so it isn't mistaken for a system where duplication never
    /// works (the GPU-partition VM) and swapped for WGC for good.
    const SECURE_DESKTOP_SETTLE: Duration = Duration::from_secs(5);

    /// While the desktop is hidden, [`Capturer::acquire_frame`] waits this
    /// long at most instead of capturing.
    const HIDDEN_POLL: Duration = Duration::from_millis(50);

    /// Is the user's own desktop the one on screen? False while the PC is
    /// locked, at Ctrl+Alt+Del, or while a UAC prompt is up.
    ///
    /// The input desktop alone isn't enough: on a Windows 11 laptop (Intel
    /// Iris Xe) the input desktop reads as "Default" again a fraction of a
    /// second after locking, while the lock screen is still up. The
    /// session's lock state covers that; the input desktop covers UAC
    /// prompts and Ctrl+Alt+Del, which don't lock the session.
    pub fn user_desktop_shown() -> bool {
        session_locked() != Some(true) && input_desktop_is_default()
    }

    /// Is this Windows session locked? `None` if Windows won't say.
    fn session_locked() -> Option<bool> {
        use windows::core::PWSTR;
        use windows::Win32::System::RemoteDesktop::{
            WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
            WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
            WTS_SESSIONSTATE_UNLOCK,
        };
        let mut buf = PWSTR::null();
        let mut len = 0u32;
        unsafe {
            WTSQuerySessionInformationW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buf,
                &mut len,
            )
        }
        .ok()?;
        if buf.is_null() {
            return None;
        }
        let flags = (len as usize >= std::mem::size_of::<WTSINFOEXW>())
            .then(|| {
                // SAFETY: Windows returned a WTSINFOEXW of `len` bytes.
                let info = unsafe { &*(buf.0 as *const WTSINFOEXW) };
                (info.Level == 1).then_some(unsafe { info.Data.WTSInfoExLevel1.SessionFlags })
            })
            .flatten();
        unsafe { WTSFreeMemory(buf.0.cast()) };
        match flags? as u32 {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        }
    }

    /// Is the input desktop the user's "Default" one? It is Winlogon's
    /// while a UAC prompt or Ctrl+Alt+Del is up, which a normal process
    /// can't open.
    fn input_desktop_is_default() -> bool {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
            DESKTOP_READOBJECTS, UOI_NAME,
        };
        let Ok(desk) =
            (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
        else {
            return false;
        };
        let mut name = [0u16; 64];
        let mut needed = 0u32;
        let got = unsafe {
            GetUserObjectInformationW(
                HANDLE(desk.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                (name.len() * 2) as u32,
                Some(&mut needed),
            )
        };
        let _ = unsafe { CloseDesktop(desk) };
        if got.is_err() {
            // Can't tell: assume it's shown rather than blank the stream.
            return true;
        }
        let name = String::from_utf16_lossy(&name);
        name.trim_end_matches('\0').eq_ignore_ascii_case("Default")
    }

    impl Capturer {
        /// Capture `monitor` with `method` on `ctx`'s GPU. Desktop
        /// duplication needs the adapter DXGI lists the monitor under.
        /// `setup_key` is `route::Facts::setup_key` of the monitor.
        pub fn open(
            ctx: &D3d11Context,
            monitor: MonitorInfo,
            method: CaptureMethod,
            setup_key: String,
        ) -> EngineResult<Self> {
            let backend = match method {
                CaptureMethod::Dda => Backend::Dxgi(DxgiCapturer::new(ctx.clone(), monitor)?),
                CaptureMethod::Wgc => Backend::Wgc(WgcCapturer::new(ctx, monitor)?),
            };
            Ok(Self {
                backend,
                desktop: None,
                restart_wgc: false,
                desktop_back_at: None,
                setup_key,
                wgc_switch_failed: false,
            })
        }

        /// Desktop duplication on `ctx` (or what `PENFLOW_CAPTURE` says),
        /// for tests and probes that don't go through a route.
        pub fn new(ctx: &D3d11Context, monitor: MonitorInfo) -> EngineResult<Self> {
            let method = route::forced_method().unwrap_or(CaptureMethod::Dda);
            Self::open(ctx, monitor, method, String::new())
        }

        /// The D3D11 device the frames are on. Convert and encode with it.
        pub fn d3d11(&self) -> &D3d11Context {
            match &self.backend {
                Backend::Dxgi(d) => d.d3d11(),
                Backend::Wgc(w) => w.d3d11(),
            }
        }

        /// May a duplication that keeps losing access be replaced by WGC
        /// now? Not while the secure desktop is up, nor shortly after.
        fn losses_mean_broken(&self) -> bool {
            !matches!(self.desktop, Some((false, _)))
                && self
                    .desktop_back_at
                    .map_or(true, |t| t.elapsed() >= SECURE_DESKTOP_SETTLE)
        }

        /// [`user_desktop_shown`], asked at most every 250 ms. Logs changes.
        pub fn user_desktop_shown(&mut self) -> bool {
            if let Some((shown, at)) = self.desktop {
                if at.elapsed() < DESKTOP_CHECK {
                    return shown;
                }
            }
            let shown = user_desktop_shown();
            // Until the first check the desktop counts as shown.
            let before = !matches!(self.desktop, Some((false, _)));
            if shown != before {
                eprintln!(
                    "[capture] {}",
                    if shown {
                        "the desktop is back on screen"
                    } else {
                        "the PC is locked or a secure desktop (UAC prompt) is up; streaming black"
                    }
                );
                // Losses so far belonged to the other desktop.
                if let Backend::Dxgi(d) = &mut self.backend {
                    d.forget_losses();
                }
                if shown {
                    self.restart_wgc = matches!(self.backend, Backend::Wgc(_));
                    self.desktop_back_at = Some(Instant::now());
                }
            }
            self.desktop = Some((shown, Instant::now()));
            shown
        }

        /// Which backend is capturing, for logs.
        pub fn method(&self) -> &'static str {
            match self.backend {
                Backend::Dxgi(_) => "desktop duplication",
                Backend::Wgc(_) => "Windows.Graphics.Capture",
            }
        }

        /// Size and rotation of the frames. WGC frames are upright.
        pub fn frame_mode(&self) -> DuplicationMode {
            match &self.backend {
                Backend::Dxgi(d) => d.mode(),
                Backend::Wgc(w) => {
                    let (width, height) = w.output_size();
                    DuplicationMode {
                        width,
                        height,
                        rotation: 1,
                    }
                }
            }
        }

        pub fn monitor(&self) -> &MonitorInfo {
            match &self.backend {
                Backend::Dxgi(d) => d.monitor(),
                Backend::Wgc(w) => w.monitor(),
            }
        }

        /// Next frame within `timeout`, or `Ok(None)` if nothing changed.
        ///
        /// When desktop duplication keeps losing access, switches to WGC.
        /// If WGC frames have a different size or orientation (a rotated
        /// display), the stream can't continue with them: this fails with
        /// `DisplayChanged`, and the next session starts with WGC because
        /// the route was demoted.
        pub fn acquire_frame(&mut self, timeout: Duration) -> EngineResult<Option<Frame<'_>>> {
            if matches!(self.desktop, Some((false, _))) {
                // Locked or a UAC prompt: the pipeline streams black, and
                // duplication only loses access over and over. Leave the
                // backend alone until the desktop is back.
                std::thread::sleep(timeout.clamp(Duration::from_millis(5), HIDDEN_POLL));
                return Ok(None);
            }
            let switch = matches!(&self.backend, Backend::Dxgi(d) if d.keeps_losing_access())
                && !self.wgc_switch_failed
                && self.losses_mean_broken()
                && route::forced_method() != Some(CaptureMethod::Dda);
            if switch {
                match self.switch_to_wgc()? {
                    Some(w) => self.backend = Backend::Wgc(w),
                    None => self.wgc_switch_failed = true,
                }
            }
            if std::mem::take(&mut self.restart_wgc) {
                if let Backend::Wgc(w) = &self.backend {
                    match WgcCapturer::new(w.d3d11(), w.monitor().clone()) {
                        Ok(fresh) if fresh.output_size() == w.output_size() => {
                            eprintln!("[capture] restarted Windows.Graphics.Capture");
                            self.backend = Backend::Wgc(fresh);
                        }
                        Ok(fresh) => {
                            return Err(EngineError::DisplayChanged(format!(
                                "{}: resolution {}x{} -> {}x{}",
                                w.monitor().device_name,
                                w.output_size().0,
                                w.output_size().1,
                                fresh.output_size().0,
                                fresh.output_size().1
                            )))
                        }
                        Err(e) => {
                            eprintln!("[capture] restarting Windows.Graphics.Capture failed: {e}")
                        }
                    }
                }
            }
            match &mut self.backend {
                Backend::Dxgi(d) => Ok(d.acquire_frame(timeout)?.map(Frame::Dxgi)),
                Backend::Wgc(w) => Ok(w.acquire_frame(timeout)?.map(Frame::Wgc)),
            }
        }

        fn switch_to_wgc(&self) -> EngineResult<Option<WgcCapturer>> {
            let Backend::Dxgi(d) = &self.backend else {
                return Ok(None);
            };
            eprintln!(
                "[capture] desktop duplication of {} lost access {} times in a row without a frame; \
                 switching to Windows.Graphics.Capture",
                d.monitor().device_name,
                d.losses_without_frame()
            );
            let started = Instant::now();
            let wgc = match WgcCapturer::new(d.d3d11(), d.monitor().clone()) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("[capture] Windows.Graphics.Capture failed ({e}); staying with desktop duplication");
                    return Ok(None);
                }
            };
            route::demote(&self.setup_key, CaptureMethod::Dda, d.d3d11().adapter_luid);
            let mode = d.mode();
            if wgc.output_size() != (mode.width, mode.height) || mode.rotation != 1 {
                return Err(EngineError::DisplayChanged(format!(
                    "{}: switching to Windows.Graphics.Capture, whose frames are {}x{} upright \
                     (duplication: {}x{}, rotation {})",
                    d.monitor().device_name,
                    wgc.output_size().0,
                    wgc.output_size().1,
                    mode.width,
                    mode.height,
                    mode.rotation
                )));
            }
            eprintln!("[capture] switched in {:?}", started.elapsed());
            Ok(Some(wgc))
        }
    }

    /// One captured frame from either backend.
    pub enum Frame<'a> {
        Dxgi(AcquiredFrame<'a>),
        Wgc(WgcFrame),
    }

    impl Frame<'_> {
        pub fn texture(&self) -> &ID3D11Texture2D {
            match self {
                Self::Dxgi(f) => &f.texture,
                Self::Wgc(f) => &f.texture,
            }
        }

        pub fn captured_at(&self) -> Instant {
            match self {
                Self::Dxgi(f) => f.captured_at,
                Self::Wgc(f) => f.captured_at,
            }
        }

        /// Where to draw the cursor, if it moved. WGC frames already contain
        /// the cursor, so they report it hidden: nothing gets drawn on top.
        pub fn pointer_position(&self) -> Option<PointerPosition> {
            match self {
                Self::Dxgi(f) => f.pointer_position(),
                Self::Wgc(_) => Some(PointerPosition {
                    x: 0,
                    y: 0,
                    visible: false,
                }),
            }
        }

        pub fn take_shape_update(&mut self) -> EngineResult<Option<CursorShape>> {
            match self {
                Self::Dxgi(f) => f.take_shape_update(),
                Self::Wgc(_) => Ok(None),
            }
        }
    }
}

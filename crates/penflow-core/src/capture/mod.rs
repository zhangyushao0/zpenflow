//! Frame capture.
//!
//! Two Windows backends behind [`Capturer`]:
//! - `dxgi`: DXGI desktop duplication (DDA). The default: lowest latency,
//!   cursor reported separately.
//! - `wgc`: Windows.Graphics.Capture. The fallback when duplication keeps
//!   losing access without delivering frames (e.g. in a Hyper-V VM with a
//!   GPU partition). Once that happened, later sessions in the same process
//!   start with WGC.
//!
//! `PENFLOW_CAPTURE=wgc` or `=dda` forces one backend (for testing).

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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    use super::cursor_shape::CursorShape;
    use super::dxgi::{AcquiredFrame, DuplicationMode, DxgiCapturer, PointerPosition};
    use super::wgc::{WgcCapturer, WgcFrame};
    use crate::d3d11::D3d11Context;
    use crate::error::{EngineError, EngineResult};
    use crate::monitors::MonitorInfo;

    /// Set once desktop duplication was found not to work in this process.
    static PREFER_WGC: AtomicBool = AtomicBool::new(false);
    /// Set once WGC failed to start, so we don't retry it every frame.
    static WGC_FAILED: AtomicBool = AtomicBool::new(false);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Forced {
        Dda,
        Wgc,
    }

    fn forced() -> Option<Forced> {
        match std::env::var("PENFLOW_CAPTURE")
            .ok()?
            .to_ascii_lowercase()
            .as_str()
        {
            "wgc" => Some(Forced::Wgc),
            "dda" | "dxgi" => Some(Forced::Dda),
            _ => None,
        }
    }

    pub enum Capturer {
        Dxgi(DxgiCapturer),
        Wgc(WgcCapturer),
    }

    impl Capturer {
        /// Desktop duplication, unless it was already found not to work in
        /// this process (or `PENFLOW_CAPTURE` says otherwise).
        pub fn new(ctx: &D3d11Context, monitor: MonitorInfo) -> EngineResult<Self> {
            let want_wgc = match forced() {
                Some(f) => f == Forced::Wgc,
                None => PREFER_WGC.load(Ordering::Acquire),
            };
            if want_wgc {
                match WgcCapturer::new(ctx, monitor.clone()) {
                    Ok(w) => return Ok(Self::Wgc(w)),
                    Err(e) => {
                        eprintln!("[capture] Windows.Graphics.Capture failed ({e}); using desktop duplication");
                        WGC_FAILED.store(true, Ordering::Release);
                    }
                }
            }
            Ok(Self::Dxgi(DxgiCapturer::new(ctx.clone(), monitor)?))
        }

        /// Which backend is capturing, for logs.
        pub fn method(&self) -> &'static str {
            match self {
                Self::Dxgi(_) => "desktop duplication",
                Self::Wgc(_) => "Windows.Graphics.Capture",
            }
        }

        /// Size and rotation of the frames. WGC frames are upright.
        pub fn frame_mode(&self) -> DuplicationMode {
            match self {
                Self::Dxgi(d) => d.mode(),
                Self::Wgc(w) => {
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
            match self {
                Self::Dxgi(d) => d.monitor(),
                Self::Wgc(w) => w.monitor(),
            }
        }

        /// Next frame within `timeout`, or `Ok(None)` if nothing changed.
        ///
        /// When desktop duplication keeps losing access, switches to WGC.
        /// If WGC frames have a different size or orientation (a rotated
        /// display), the stream can't continue with them: this fails with
        /// `DisplayChanged` and the next session starts with WGC.
        pub fn acquire_frame(&mut self, timeout: Duration) -> EngineResult<Option<Frame<'_>>> {
            let switch = matches!(self, Self::Dxgi(d) if d.keeps_losing_access())
                && forced() != Some(Forced::Dda)
                && !WGC_FAILED.load(Ordering::Acquire);
            if switch {
                if let Some(w) = self.switch_to_wgc()? {
                    *self = Self::Wgc(w);
                }
            }
            match self {
                Self::Dxgi(d) => Ok(d.acquire_frame(timeout)?.map(Frame::Dxgi)),
                Self::Wgc(w) => Ok(w.acquire_frame(timeout)?.map(Frame::Wgc)),
            }
        }

        fn switch_to_wgc(&self) -> EngineResult<Option<WgcCapturer>> {
            let Self::Dxgi(d) = self else {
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
                    WGC_FAILED.store(true, Ordering::Release);
                    return Ok(None);
                }
            };
            PREFER_WGC.store(true, Ordering::Release);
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

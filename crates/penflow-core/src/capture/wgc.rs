//! Windows.Graphics.Capture (WGC) monitor capture: the fallback when
//! desktop duplication can't deliver frames.
//!
//! Desktop duplication (DDA, `dxgi.rs`) is the primary path: lowest
//! latency, and it reports the cursor separately. On some systems it
//! loses access again within milliseconds of every reopen and never
//! delivers a frame, e.g. in a Hyper-V VM with a GPU partition (measured:
//! about 1000 `DXGI_ERROR_ACCESS_LOST` per second on every output). WGC
//! takes frames from the compositor instead and works there.
//!
//! Differences from DDA that the pipeline relies on:
//! - Frames are BGRA8, already composed with the cursor, so there is no
//!   pointer position or shape to composite.
//! - Frames come in the orientation the desktop is shown in, so rotation
//!   is always identity and the size is the desktop rectangle's.
//! - Frames arrive only when something changed, like DDA.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{factory, Interface, BOOL};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::d3d11::D3d11Context;
use crate::error::{ApiContext, EngineError, EngineResult};
use crate::monitors::MonitorInfo;

// SAFETY: the frame pool is free-threaded (agile) and the D3D11 device is
// multithread-protected; the capturer is built on one thread and then used
// only by the pipeline thread, like `DxgiCapturer`.
unsafe impl Send for WgcCapturer {}

/// Frames waiting in the pool. The pool is created with 2 buffers; WGC
/// drops frames when both are held, so frames are closed promptly.
const POOL_BUFFERS: i32 = 2;

/// GDI's device name (`\\.\DISPLAY1`) for a monitor handle.
fn gdi_monitor_name(h: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(h, &mut info as *mut _ as *mut MONITORINFO) }
        .as_bool()
        .then(|| {
            let n = info.szDevice.iter().position(|&c| c == 0).unwrap_or(32);
            String::from_utf16_lossy(&info.szDevice[..n])
        })
}

/// The monitor handle GDI has for a display, looked up by device name.
fn gdi_monitor(device_name: &str) -> Option<HMONITOR> {
    unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
        (*(l.0 as *mut Vec<HMONITOR>)).push(h);
        true.into()
    }
    let mut all: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut all as *mut _ as isize),
        );
    }
    all.into_iter()
        .find(|&h| gdi_monitor_name(h).as_deref() == Some(device_name))
}

/// Set by the `FrameArrived` handler, cleared by the capture thread.
#[derive(Default)]
struct Signal {
    arrived: Mutex<bool>,
    cond: Condvar,
}

pub struct WgcCapturer {
    ctx: D3d11Context,
    monitor: MonitorInfo,
    size: (u32, u32),
    // Kept alive for the duration of the capture; dropping the session or
    // pool stops it.
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    signal: Arc<Signal>,
    /// Set when the item closes, i.e. the display went away.
    closed: Arc<AtomicBool>,
    /// As in `DxgiCapturer`: the display stays on while capturing. Taken on
    /// the capturing thread, cleared on drop.
    display_required: bool,
}

/// One WGC frame. Closing it (on drop) returns its buffer to the pool.
pub struct WgcFrame {
    pub texture: ID3D11Texture2D,
    pub captured_at: Instant,
    frame: Direct3D11CaptureFrame,
}

impl Drop for WgcFrame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

impl WgcCapturer {
    /// Is WGC available on this system (Windows 10 1903 or later)?
    pub fn is_supported() -> bool {
        GraphicsCaptureSession::IsSupported().unwrap_or(false)
    }

    pub fn new(ctx: &D3d11Context, monitor: MonitorInfo) -> EngineResult<Self> {
        // WinRT activation needs an initialised apartment on this thread.
        // S_FALSE (already initialised) and RPC_E_CHANGED_MODE (an STA is
        // already set up) both leave it usable.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

        let output = monitor.find_current_output()?.ok_or_else(|| {
            EngineError::DisplayChanged(format!("{} was disconnected", monitor.device_name))
        })?;
        let hmonitor = unsafe { output.GetDesc() }
            .api("IDXGIOutput::GetDesc")?
            .Monitor;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .api("GraphicsCaptureItem activation factory")?;
        let item: GraphicsCaptureItem = match unsafe { interop.CreateForMonitor(hmonitor) } {
            Ok(item) => item,
            Err(e) => {
                // #47: on a Windows 10 laptop with two GPUs this failed with
                // E_FAIL for the HMONITOR DXGI reports. Try the one GDI has
                // for the same display, and log both for the next report.
                let gdi = gdi_monitor(&monitor.device_name);
                eprintln!(
                    "[wgc] CreateForMonitor({}) failed for the HMONITOR from DXGI ({:#x}, GDI name {:?}): {e}; \
                     GDI's HMONITOR for it: {}",
                    monitor.device_name,
                    hmonitor.0 as usize,
                    gdi_monitor_name(hmonitor),
                    gdi.map_or("none".into(), |h| format!("{:#x}", h.0 as usize)),
                );
                match gdi.filter(|&h| h != hmonitor) {
                    Some(h) => unsafe { interop.CreateForMonitor(h) }
                        .inspect(|_| eprintln!("[wgc] GDI's HMONITOR works"))
                        .api("IGraphicsCaptureItemInterop::CreateForMonitor")?,
                    None => return Err(e).api("IGraphicsCaptureItemInterop::CreateForMonitor"),
                }
            }
        };
        let size = item.Size().api("GraphicsCaptureItem::Size")?;

        let dxgi_device: IDXGIDevice = ctx.device.cast().api("ID3D11Device -> IDXGIDevice")?;
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .api("CreateDirect3D11DeviceFromDXGIDevice")?
            .cast()
            .api("IInspectable -> IDirect3DDevice")?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            POOL_BUFFERS,
            size,
        )
        .api("Direct3D11CaptureFramePool::CreateFreeThreaded")?;

        let signal = Arc::new(Signal::default());
        let s = Arc::clone(&signal);
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            *s.arrived.lock().unwrap() = true;
            s.cond.notify_one();
            Ok(())
        }))
        .api("Direct3D11CaptureFramePool::FrameArrived")?;
        let closed = Arc::new(AtomicBool::new(false));
        let c = Arc::clone(&closed);
        let s = Arc::clone(&signal);
        item.Closed(&TypedEventHandler::new(move |_, _| {
            c.store(true, Ordering::Release);
            s.cond.notify_one();
            Ok(())
        }))
        .api("GraphicsCaptureItem::Closed")?;

        let session = pool
            .CreateCaptureSession(&item)
            .api("Direct3D11CaptureFramePool::CreateCaptureSession")?;
        // The cursor is part of the picture (there is no separate pointer
        // information to composite, unlike DDA).
        let _ = session.SetIsCursorCaptureEnabled(true);
        // No yellow capture border. Windows 11 allows this for desktop
        // apps; on Windows 10 the call fails and the border stays.
        let _ = session.SetIsBorderRequired(false);
        session
            .StartCapture()
            .api("GraphicsCaptureSession::StartCapture")?;
        eprintln!(
            "[wgc] capturing {} ({}x{}) with Windows.Graphics.Capture",
            monitor.device_name, size.Width, size.Height
        );
        Ok(Self {
            ctx: ctx.clone(),
            monitor,
            size: (size.Width as u32, size.Height as u32),
            _item: item,
            pool,
            session,
            signal,
            closed,
            display_required: false,
        })
    }

    /// Size of the captured frames (the desktop rectangle, as displayed).
    pub fn output_size(&self) -> (u32, u32) {
        self.size
    }

    pub fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }

    pub fn d3d11(&self) -> &D3d11Context {
        &self.ctx
    }

    /// Wait up to `timeout` for a new frame; `Ok(None)` if nothing changed.
    /// When several frames are queued, returns the newest.
    pub fn acquire_frame(&mut self, timeout: Duration) -> EngineResult<Option<WgcFrame>> {
        if !self.display_required {
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
            self.display_required = prev.0 != 0;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(EngineError::DisplayChanged(format!(
                    "{} was disconnected",
                    self.monitor.device_name
                )));
            }
            if let Some(frame) = self.newest_frame()? {
                return Ok(Some(frame));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let guard = self.signal.arrived.lock().unwrap();
            let (mut guard, _) = self
                .signal
                .cond
                .wait_timeout_while(guard, deadline - now, |arrived| {
                    !*arrived && !self.closed.load(Ordering::Acquire)
                })
                .unwrap();
            *guard = false;
        }
    }

    fn newest_frame(&mut self) -> EngineResult<Option<WgcFrame>> {
        // `TryGetNextFrame` fails (null result) when no frame is queued.
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = newest.replace(f) {
                let _ = old.Close();
            }
        }
        let Some(frame) = newest else {
            return Ok(None);
        };
        let content = frame
            .ContentSize()
            .api("Direct3D11CaptureFrame::ContentSize")?;
        if (content.Width as u32, content.Height as u32) != self.size {
            let _ = frame.Close();
            return Err(EngineError::DisplayChanged(format!(
                "{}: resolution {}x{} -> {}x{}",
                self.monitor.device_name, self.size.0, self.size.1, content.Width, content.Height
            )));
        }
        let access: IDirect3DDxgiInterfaceAccess = frame
            .Surface()
            .api("Direct3D11CaptureFrame::Surface")?
            .cast()
            .api("IDirect3DSurface -> IDirect3DDxgiInterfaceAccess")?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .api("IDirect3DDxgiInterfaceAccess::GetInterface (ID3D11Texture2D)")?;
        Ok(Some(WgcFrame {
            texture,
            captured_at: Instant::now(),
            frame,
        }))
    }
}

impl Drop for WgcCapturer {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if self.display_required {
            let _ = unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors;
    use windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    /// WGC starts on the first attached display and delivers a BGRA8 frame
    /// of the reported size (WGC always sends one frame when it starts).
    #[test]
    #[ignore = "requires a desktop session with a GPU; GitHub windows-latest VM has no GPU"]
    fn wgc_delivers_a_frame_of_the_display_size() {
        let _g = crate::test_lock::DDA_LOCK.lock().unwrap();
        assert!(WgcCapturer::is_supported());
        let factory = crate::d3d11::create_dxgi_factory().expect("factory");
        let mon = monitors::enumerate(&factory)
            .expect("monitors")
            .into_iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software)
            .expect("attached output");
        let adapter = mon.open_adapter(&factory).expect("adapter");
        let ctx = D3d11Context::create_on_adapter(adapter).expect("d3d11");
        let mut cap = WgcCapturer::new(&ctx, mon).expect("WGC capturer");
        let frame = cap
            .acquire_frame(Duration::from_secs(2))
            .expect("acquire")
            .expect("no frame within 2 s");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.texture.GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), cap.output_size());
        assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
    }
}

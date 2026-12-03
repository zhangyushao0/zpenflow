//! Which ways of capturing the screen work for this process? Written for
//! #47: on a Windows 10 laptop with Intel HD 530 + GTX 960M, Penflow (which
//! asks for the dedicated GPU) got DXGI_ERROR_UNSUPPORTED from desktop
//! duplication and E_FAIL from `IGraphicsCaptureItemInterop::CreateForMonitor`.
//!
//! Prints, on an MTA thread as the engine uses:
//! - the adapters in DXGI order (the first is the GPU this process runs on)
//!   and their outputs, with the HMONITOR DXGI reports and the one GDI has
//!   for the same device name;
//! - `CreateForMonitor` for both HMONITORs;
//! - for every hardware adapter and monitor: whether a WGC session on that
//!   adapter delivers a frame within 1.5 s;
//! - for every hardware adapter and its outputs: whether desktop
//!   duplication delivers a frame within 1 s.
//!
//! Build it twice to compare where the process runs: plain (Windows'
//! default GPU, usually the integrated one) and with the exports that
//! penflow-gui.exe has (dedicated GPU):
//! `cargo rustc --release -p penflow-core --example hybrid_capture_probe --
//! -C link-arg=/EXPORT:NvOptimusEnablement
//! -C link-arg=/EXPORT:AmdPowerXpressRequestHighPerformance`.

use std::time::{Duration, Instant};

use penflow_core::d3d11::D3d11Context;
use windows::core::{factory, Interface, BOOL};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIResource,
    DXGI_ERROR_NOT_FOUND, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

/// Read by the GPU drivers when this example is built with the exports
/// (see the module docs); unused otherwise.
#[no_mangle]
#[used]
pub static NvOptimusEnablement: u32 = 1;
#[no_mangle]
#[used]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

fn wide(s: &[u16]) -> String {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n])
}

fn monitor_name(h: HMONITOR) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(h, &mut info as *mut _ as *mut MONITORINFO) }
        .as_bool()
        .then(|| wide(&info.szDevice))
}

fn gdi_monitors() -> Vec<(String, HMONITOR)> {
    unsafe extern "system" fn cb(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> BOOL {
        (*(l.0 as *mut Vec<HMONITOR>)).push(h);
        true.into()
    }
    let mut v: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v.into_iter()
        .map(|h| (monitor_name(h).unwrap_or_else(|| "?".into()), h))
        .collect()
}

fn item_for(h: HMONITOR) -> Result<GraphicsCaptureItem, String> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("factory: {e}"))?;
    unsafe { interop.CreateForMonitor::<GraphicsCaptureItem>(h) }
        .map_err(|e| format!("{:#010x} {}", e.code().0, e.message()))
}

fn describe(r: &Result<GraphicsCaptureItem, String>) -> String {
    match r {
        Ok(item) => match item.Size() {
            Ok(s) => format!("ok {}x{}", s.Width, s.Height),
            Err(e) => format!("ok, Size failed: {e}"),
        },
        Err(e) => format!("FAILED {e}"),
    }
}

fn wgc_frame(ctx: &D3d11Context, item: &GraphicsCaptureItem) -> Result<(), String> {
    let dxgi: IDXGIDevice = ctx.device.cast().map_err(|e| e.to_string())?;
    let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .and_then(|i| i.cast())
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
    let size = item.Size().map_err(|e| e.to_string())?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|e| format!("CreateFreeThreaded: {e}"))?;
    let session = pool
        .CreateCaptureSession(item)
        .map_err(|e| format!("CreateCaptureSession: {e}"))?;
    session
        .StartCapture()
        .map_err(|e| format!("StartCapture: {e}"))?;
    let start = Instant::now();
    let result = loop {
        if let Ok(frame) = pool.TryGetNextFrame() {
            let _ = frame.Close();
            break Ok(());
        }
        if start.elapsed() > Duration::from_millis(1500) {
            break Err("no frame in 1.5 s".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = session.Close();
    let _ = pool.Close();
    result
}

fn dda_frame(ctx: &D3d11Context, output: &IDXGIOutput1) -> Result<(), String> {
    let dup = unsafe { output.DuplicateOutput(&ctx.device) }
        .map_err(|e| format!("DuplicateOutput {:#010x} {}", e.code().0, e.message()))?;
    let start = Instant::now();
    loop {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(200, &mut info, &mut res) } {
            Ok(()) => {
                let _ = unsafe { dup.ReleaseFrame() };
                if info.LastPresentTime != 0 || start.elapsed() > Duration::from_millis(1000) {
                    return Ok(());
                }
            }
            Err(e) if start.elapsed() > Duration::from_millis(1000) => {
                return Err(format!(
                    "AcquireNextFrame {:#010x} {}",
                    e.code().0,
                    e.message()
                ))
            }
            Err(_) => {}
        }
    }
}

fn run() {
    println!(
        "GraphicsCaptureSession::IsSupported = {:?}",
        GraphicsCaptureSession::IsSupported()
    );
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.expect("CreateDXGIFactory1");
    let gdi = gdi_monitors();
    let mut adapters: Vec<(IDXGIAdapter1, String, bool)> = Vec::new();
    let mut i = 0;
    println!("adapters (the first is the GPU this process runs on):");
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => {
                println!("  EnumAdapters1({i}): {e}");
                break;
            }
        };
        i += 1;
        let desc = unsafe { adapter.GetDesc1() }.unwrap_or_default();
        let name = wide(&desc.Description);
        let software = desc.Flags & 2 != 0;
        println!(
            "  [{}] {name} vendor={:#06x} vram={} MB{}",
            i - 1,
            desc.VendorId,
            desc.DedicatedVideoMemory / (1 << 20),
            if software { " (software)" } else { "" }
        );
        let mut j = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(j) } {
            j += 1;
            let Ok(d) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            let dev = wide(&d.DeviceName);
            let gdi_h = gdi.iter().find(|(n, _)| *n == dev).map(|(_, h)| *h);
            println!(
                "      output {dev} attached={} dxgi hmonitor={:#x} (GetMonitorInfo: {:?}) gdi hmonitor={}",
                d.AttachedToDesktop.as_bool(),
                d.Monitor.0 as usize,
                monitor_name(d.Monitor),
                gdi_h.map_or("none".into(), |h| format!("{:#x}", h.0 as usize)),
            );
            println!(
                "        CreateForMonitor(dxgi hmonitor): {}",
                describe(&item_for(d.Monitor))
            );
        }
        adapters.push((adapter, name, software));
    }

    println!("monitors (GDI):");
    for (name, h) in &gdi {
        println!(
            "  {name} hmonitor={:#x}: CreateForMonitor {}",
            h.0 as usize,
            describe(&item_for(*h))
        );
    }

    for (adapter, name, software) in &adapters {
        if *software {
            continue;
        }
        let ctx = match D3d11Context::create_on_adapter(adapter.clone()) {
            Ok(c) => c,
            Err(e) => {
                println!("device on {name}: {e}");
                continue;
            }
        };
        for (mon, h) in &gdi {
            let r = item_for(*h).and_then(|item| wgc_frame(&ctx, &item));
            println!(
                "WGC  {mon} with a device on {name}: {}",
                r.map_or_else(|e| format!("FAILED {e}"), |_| "frame ok".into())
            );
        }
        let mut j = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(j) } {
            j += 1;
            let dev = unsafe { output.GetDesc() }
                .map(|d| wide(&d.DeviceName))
                .unwrap_or_default();
            let r = output
                .cast::<IDXGIOutput1>()
                .map_err(|e| e.to_string())
                .and_then(|o| dda_frame(&ctx, &o));
            println!(
                "DDA  {dev} on {name}: {}",
                r.map_or_else(|e| format!("FAILED {e}"), |_| "frame ok".into())
            );
        }
    }
}

fn main() {
    let os = std::process::Command::new("cmd")
        .args(["/c", "ver"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("{os}");
    println!("{}", penflow_core::sysinfo::summary());
    std::thread::spawn(|| {
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        run();
    })
    .join()
    .unwrap();
}

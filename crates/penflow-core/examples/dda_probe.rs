//! Desktop duplication probe: for every adapter × output, open duplication
//! every way we know (`IDXGIOutput5::DuplicateOutput1` with several formats,
//! `IDXGIOutput1::DuplicateOutput`) and count what `AcquireNextFrame`
//! returns for a few seconds. Keep something changing on screen meanwhile
//! (tools/vm/guest/Show-TestPattern.ps1).
//!
//! Run: `cargo run -p penflow-core --example dda_probe -- [seconds] [dpi|nodpi] [output name]`.
//! With `dpi`, the process is per-monitor DPI aware (v2) first, as the GUI
//! is; `DuplicateOutput1` needs that. Each duplication is reopened after
//! `DXGI_ERROR_ACCESS_LOST`, as the capturer does.

use std::time::{Duration, Instant};

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIAdapter1, IDXGIFactory6, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource, DXGI_CREATE_FACTORY_FLAGS, DXGI_OUTDUPL_FRAME_INFO,
};

fn device_on(adapter: &IDXGIAdapter1) -> Result<ID3D11Device> {
    let mut dev = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )?;
    }
    Ok(dev.unwrap())
}

fn watch(
    dup: &IDXGIOutputDuplication,
    seconds: u64,
    reopen: &dyn Fn() -> Result<IDXGIOutputDuplication>,
) {
    let mut dup = dup.clone();
    let desc = unsafe { dup.GetDesc() };
    println!(
        "            desc: {}x{} fmt={} rot={} in_sysmem={}",
        desc.ModeDesc.Width,
        desc.ModeDesc.Height,
        desc.ModeDesc.Format.0,
        desc.Rotation.0,
        desc.DesktopImageInSystemMemory.as_bool()
    );
    let (mut frames, mut presents, mut timeouts, mut accumulated) = (0, 0, 0, 0u64);
    let (mut lost, mut reopened) = (0, 0);
    let mut first_lost: Option<Duration> = None;
    let start = Instant::now();
    let mut errors: Vec<String> = Vec::new();
    let end = Instant::now() + Duration::from_secs(seconds);
    // One character per 250 ms: '#' frames only, 'x' only lost, '+' both, '.' idle.
    let mut timeline = String::new();
    let (mut bucket_frames, mut bucket_lost) = (0, 0);
    let mut bucket_end = Instant::now() + Duration::from_millis(250);
    while Instant::now() < end {
        if Instant::now() >= bucket_end {
            timeline.push(match (bucket_frames > 0, bucket_lost > 0) {
                (true, false) => '#',
                (false, true) => 'x',
                (true, true) => '+',
                (false, false) => '.',
            });
            (bucket_frames, bucket_lost) = (0, 0);
            bucket_end += Duration::from_millis(250);
        }
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(200, &mut info, &mut res) } {
            Ok(()) => {
                frames += 1;
                bucket_frames += 1;
                if info.LastPresentTime != 0 {
                    presents += 1;
                }
                accumulated += info.AccumulatedFrames as u64;
                let _ = unsafe { dup.ReleaseFrame() };
            }
            Err(e) if e.code().0 as u32 == 0x887A0027 => timeouts += 1,
            Err(e) if e.code().0 as u32 == 0x887A0026 => {
                lost += 1;
                bucket_lost += 1;
                first_lost.get_or_insert(start.elapsed());
                drop(res);
                match reopen() {
                    Ok(d) => {
                        dup = d;
                        reopened += 1;
                    }
                    Err(e) => {
                        errors.push(format!("reopen {:?}", e.code()));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            Err(e) => {
                errors.push(format!("{:?}", e.code()));
                std::thread::sleep(Duration::from_millis(100));
                if errors.len() > 20 {
                    break;
                }
            }
        }
    }
    println!(
        "            {timeline}
            {seconds}s: {frames} frames ({presents} with a present, {accumulated} accumulated), {timeouts} timeouts, {lost} lost (first after {first_lost:?}, reopened {reopened}), errors {errors:?}"
    );
}

fn main() -> Result<()> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    if std::env::args().nth(2).as_deref() == Some("dpi") {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let ok =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        println!("per-monitor DPI aware: {:?}", ok);
    }
    let only = std::env::args().nth(3);
    let factory: IDXGIFactory6 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))? };
    let mut ai = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
        let d = unsafe { adapter.GetDesc1()? };
        let name = String::from_utf16_lossy(&d.Description);
        println!("[adapter#{ai}] {}", name.trim_end_matches('\0'));
        let device = match device_on(&adapter) {
            Ok(dev) => dev,
            Err(e) => {
                println!("    device: {e:?}");
                ai += 1;
                continue;
            }
        };
        let mut oi = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(oi) } {
            let od = unsafe { output.GetDesc()? };
            let oname = String::from_utf16_lossy(&od.DeviceName);
            if only.as_deref().is_some_and(|o| !oname.contains(o)) {
                oi += 1;
                continue;
            }
            println!(
                "    output#{oi} {} attached={}",
                String::from_utf16_lossy(&od.DeviceName).trim_end_matches('\0'),
                od.AttachedToDesktop.as_bool()
            );
            if let Ok(o5) = output.cast::<IDXGIOutput5>() {
                let fmts: [(&str, DXGI_FORMAT); 3] = [
                    ("BGRA8", DXGI_FORMAT_B8G8R8A8_UNORM),
                    ("RGBA16F", DXGI_FORMAT_R16G16B16A16_FLOAT),
                    ("RGB10A2", DXGI_FORMAT_R10G10B10A2_UNORM),
                ];
                for (label, f) in fmts {
                    match unsafe { o5.DuplicateOutput1(&device, 0, &[f]) } {
                        Ok(dup) => {
                            println!("        DuplicateOutput1 [{label}]: OK");
                            watch(&dup, seconds, &|| unsafe {
                                o5.DuplicateOutput1(&device, 0, &[f])
                            });
                        }
                        Err(e) => println!(
                            "        DuplicateOutput1 [{label}]: {:?} {}",
                            e.code(),
                            e.message()
                        ),
                    }
                }
            }
            let o1: IDXGIOutput1 = output.cast()?;
            match unsafe { o1.DuplicateOutput(&device) } {
                Ok(dup) => {
                    println!("        DuplicateOutput: OK");
                    watch(&dup, seconds, &|| unsafe { o1.DuplicateOutput(&device) });
                }
                Err(e) => println!("        DuplicateOutput: {:?} {}", e.code(), e.message()),
            }
            oi += 1;
        }
        ai += 1;
    }
    Ok(())
}

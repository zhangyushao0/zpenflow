//! Capture a display through the engine's `Capturer` and check the picture
//! against tools/vm/guest/Show-TestPattern.ps1: red top-left, green
//! top-right, blue bottom-left, yellow bottom-right. Exit code 0 if all four
//! corners match.
//!
//! Run: `capture_check [\\.\DISPLAYn] [seconds]`, with the test pattern
//! showing on that display. `PENFLOW_CAPTURE=wgc|dda` forces a backend.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use penflow_core::capture::Capturer;
use penflow_core::d3d11::{create_dxgi_factory, D3d11Context};
use penflow_core::monitors;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let factory = create_dxgi_factory().expect("factory");
    let mons = monitors::enumerate(&factory).expect("monitors");
    let mon = match args.get(1) {
        Some(name) => mons.into_iter().find(|m| &m.device_name == name),
        None => mons
            .into_iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software),
    }
    .expect("no such display");
    let adapter = mon.open_adapter(&factory).expect("adapter");
    let ctx = D3d11Context::create_on_adapter(adapter).expect("d3d11");
    let mut cap = Capturer::new(&ctx, mon.clone()).expect("capturer");

    let (mut frames, start) = (0u32, Instant::now());
    // Frames per second, to see a capture survive e.g. a lock screen.
    let mut per_second: Vec<u32> = Vec::new();
    // Per second: 'S' if the user's desktop was on screen throughout, 'h'
    // if it was hidden (locked, UAC prompt) at some point.
    let mut shown: Vec<char> = Vec::new();
    let mut corners = None;
    let mut method_at_end = cap.method();
    while start.elapsed() < Duration::from_secs(seconds) {
        let sec = start.elapsed().as_secs() as usize;
        if shown.len() <= sec {
            shown.resize(sec + 1, 'S');
        }
        if !cap.user_desktop_shown() {
            shown[sec] = 'h';
        }
        match cap.acquire_frame(Duration::from_millis(100)) {
            Ok(Some(frame)) => {
                frames += 1;
                let sec = start.elapsed().as_secs() as usize;
                if per_second.len() <= sec {
                    per_second.resize(sec + 1, 0);
                }
                per_second[sec] += 1;
                corners = Some(read_corners(&ctx, frame.texture()));
            }
            Ok(None) => {}
            Err(e) => {
                println!("acquire_frame: {e}");
                return ExitCode::from(2);
            }
        }
        method_at_end = cap.method();
    }
    let mode = cap.frame_mode();
    per_second.resize(seconds as usize, 0);
    println!("frames per second: {per_second:?}");
    println!("desktop shown:     {}", shown.iter().collect::<String>());
    println!(
        "{}: {} frames in {seconds}s via {method_at_end}, {}x{} rotation {}",
        mon.device_name, frames, mode.width, mode.height, mode.rotation
    );
    let Some(corners) = corners else {
        println!("no frame captured");
        return ExitCode::from(1);
    };
    let expected = [
        ("top-left", [255, 0, 0]),
        ("top-right", [0, 255, 0]),
        ("bottom-left", [0, 0, 255]),
        ("bottom-right", [255, 255, 0]),
    ];
    let mut ok = true;
    for ((name, want), got) in expected.iter().zip(corners.iter()) {
        let matches =
            got.is_some_and(|g| g.iter().zip(want).all(|(a, b)| (*a as i32 - *b).abs() < 40));
        ok &= matches;
        println!(
            "  {name}: {got:?} (want {want:?}) {}",
            if matches { "ok" } else { "MISMATCH" }
        );
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// RGB at the centre of each corner square, or `None` for non-BGRA8 frames.
fn read_corners(ctx: &D3d11Context, tex: &ID3D11Texture2D) -> [Option<[u8; 3]>; 4] {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        println!(
            "frame format {} is not BGRA8; not checking pixels",
            desc.Format.0
        );
        return [None; 4];
    }
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        MipLevels: 1,
        ArraySize: 1,
        ..desc
    };
    let mut staging = None;
    unsafe {
        ctx.device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .expect("staging texture");
    }
    let staging = staging.unwrap();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        ctx.immediate_context.CopyResource(&staging, tex);
        ctx.immediate_context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("map");
    }
    let (w, h) = (desc.Width as usize, desc.Height as usize);
    let q = w.min(h) / 4;
    let at = |x: usize, y: usize| -> Option<[u8; 3]> {
        let p = unsafe {
            std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize + x * 4),
                4,
            )
        };
        Some([p[2], p[1], p[0]])
    };
    let r = [
        at(q / 2, q / 2),
        at(w - q / 2, q / 2),
        at(q / 2, h - q / 2),
        at(w - q / 2, h - q / 2),
    ];
    unsafe { ctx.immediate_context.Unmap(&staging, 0) };
    r
}

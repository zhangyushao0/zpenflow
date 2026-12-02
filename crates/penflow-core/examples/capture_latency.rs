//! How long after a change appears on screen does each capture backend hand
//! it to us? Compares desktop duplication (DDA) and Windows.Graphics.Capture
//! (WGC), each with a D3D11 device on every hardware GPU, which matters on
//! laptops with two GPUs (issue #47).
//!
//! A small window in the top-left corner of the display flips between
//! black and white at irregular intervals (so the flips don't lock to the
//! refresh rate). After each flip has been painted we note the time; the
//! capture side watches the window's pixel and notes when a frame with the
//! new colour arrives. The difference includes the wait for the next
//! composition (up to one refresh interval), which is the same for both
//! backends, so compare the backends against each other.
//!
//! Run in the interactive desktop: `capture_latency [seconds-per-test]`.
//! Keep the mouse away from the top-left corner while it runs.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use penflow_core::capture::dxgi::DxgiCapturer;
use penflow_core::capture::wgc::WgcCapturer;
use penflow_core::d3d11::{create_dxgi_factory, D3d11Context};
use penflow_core::monitors;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIOutput1, DXGI_ERROR_NOT_FOUND};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GdiFlush, InvalidateRect,
    UpdateWindow, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW, RegisterClassW,
    ShowWindow, TranslateMessage, MSG, PM_REMOVE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_PAINT,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WHITE: u32 = 0x00FF_FFFF;
const BLACK: u32 = 0x0000_0000;
/// Window position and size relative to the display's top-left corner.
const WIN_POS: i32 = 40;
const WIN_SIZE: i32 = 120;

static COLOR: AtomicU32 = AtomicU32::new(BLACK);
static UNKNOWN_LOGGED: AtomicU32 = AtomicU32::new(0);

/// Reads the test pixel of a captured frame.
type Reader<'a> = dyn FnMut(&ID3D11Texture2D) -> Result<Option<u32>, String> + 'a;

/// When each colour was put on screen.
type Flips = Arc<Mutex<Vec<(u32, Instant)>>>;

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(12);
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let factory = create_dxgi_factory().expect("factory");
    let mons = monitors::enumerate(&factory).expect("monitors");
    let mon = mons
        .iter()
        .find(|m| {
            m.attached_to_desktop
                && !m.adapter_is_software
                && m.desktop_coords.0 == 0
                && m.desktop_coords.1 == 0
        })
        .or_else(|| {
            mons.iter()
                .find(|m| m.attached_to_desktop && !m.adapter_is_software)
        })
        .expect("no display")
        .clone();
    println!(
        "display {} {}x{} listed under adapter \"{}\" (LUID {:#x})",
        mon.device_name, mon.width, mon.height, mon.adapter_name, mon.adapter_luid
    );

    // One device per distinct hardware GPU (by vendor+device id; the extra
    // Intel adapters some laptops list are render-only clones).
    let mut gpus: Vec<IDXGIAdapter1> = Vec::new();
    let mut seen: Vec<(u32, u32)> = Vec::new();
    let mut i = 0;
    loop {
        let a: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => panic!("EnumAdapters1: {e}"),
        };
        i += 1;
        let d = unsafe { a.GetDesc1() }.unwrap();
        if d.Flags & 2 != 0 || seen.contains(&(d.VendorId, d.DeviceId)) {
            continue;
        }
        seen.push((d.VendorId, d.DeviceId));
        gpus.push(a);
    }

    let flips: Flips = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let win = {
        let (flips, stop) = (flips.clone(), stop.clone());
        let (x, y) = (
            mon.desktop_coords.0 + WIN_POS,
            mon.desktop_coords.1 + WIN_POS,
        );
        std::thread::spawn(move || flash_window(x, y, flips, stop))
    };
    std::thread::sleep(Duration::from_millis(500));

    for adapter in &gpus {
        let ctx = match D3d11Context::create_on_adapter(adapter.clone()) {
            Ok(c) => c,
            Err(e) => {
                println!("\n[{}] device creation failed: {e}", adapter_name(adapter));
                continue;
            }
        };
        let owner = ctx.adapter_luid == mon.adapter_luid;
        println!(
            "\n=== device on {} ({})",
            ctx.adapter_name,
            if owner {
                "the adapter the display is listed under"
            } else {
                "another adapter"
            }
        );

        // Desktop duplication.
        if owner {
            match DxgiCapturer::new(ctx.clone(), mon.clone()) {
                Ok(mut cap) => {
                    let r = measure(secs, &ctx, &flips, |t, read| {
                        // Read while the frame is held: duplication invalidates
                        // the texture once the frame is released.
                        match cap.acquire_frame(t).map_err(|e| e.to_string())? {
                            Some(f) => Ok(Some((read(&f.texture)?, f.captured_at))),
                            None => Ok(None),
                        }
                    });
                    report("desktop duplication", r);
                }
                Err(e) => println!("desktop duplication: FAILED to start: {e}"),
            }
        } else {
            // The engine refuses this pairing; ask DXGI directly whether a
            // device on this GPU may duplicate the display at all.
            let r = mon
                .find_current_output()
                .map_err(|e| e.to_string())
                .and_then(|o| o.ok_or_else(|| "output not found".to_string()))
                .and_then(|o| o.cast::<IDXGIOutput1>().map_err(|e| e.to_string()))
                .and_then(|o1| {
                    unsafe { o1.DuplicateOutput(&ctx.device) }.map_err(|e| e.to_string())
                });
            match r {
                Ok(_) => {
                    println!("desktop duplication across GPUs: DuplicateOutput OK (not measured)")
                }
                Err(e) => println!("desktop duplication across GPUs: FAILED: {e}"),
            }
        }

        // Windows.Graphics.Capture.
        match WgcCapturer::new(&ctx, mon.clone()) {
            Ok(mut cap) => {
                let r = measure(secs, &ctx, &flips, |t, read| {
                    // Read while the frame is held: duplication invalidates
                    // the texture once the frame is released.
                    match cap.acquire_frame(t).map_err(|e| e.to_string())? {
                        Some(f) => Ok(Some((read(&f.texture)?, f.captured_at))),
                        None => Ok(None),
                    }
                });
                report("Windows.Graphics.Capture", r);
            }
            Err(e) => println!("Windows.Graphics.Capture: FAILED to start: {e}"),
        }
    }

    stop.store(true, Ordering::Release);
    let _ = win.join();
}

fn adapter_name(a: &IDXGIAdapter1) -> String {
    let d = unsafe { a.GetDesc1() }.unwrap();
    String::from_utf16_lossy(&d.Description)
        .trim_end_matches('\0')
        .to_string()
}

struct Stats {
    frames: u32,
    latencies_ms: Vec<f64>,
    error: Option<String>,
}

/// Capture for `secs`, matching colour changes of the test window to flips.
fn measure(
    secs: u64,
    ctx: &D3d11Context,
    flips: &Flips,
    mut acquire: impl FnMut(Duration, &mut Reader) -> Result<Option<(Option<u32>, Instant)>, String>,
) -> Stats {
    let mut s = Stats {
        frames: 0,
        latencies_ms: Vec::new(),
        error: None,
    };
    let px = (WIN_POS + WIN_SIZE / 2) as u32;
    let mut staging: Option<ID3D11Texture2D> = None;
    let mut last_color: Option<u32> = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        let mut read = |tex: &ID3D11Texture2D| read_pixel(ctx, tex, px, px, &mut staging);
        let (color, at) = match acquire(Duration::from_millis(100), &mut read) {
            Ok(Some(f)) => f,
            Ok(None) => continue,
            Err(e) => {
                s.error = Some(e);
                break;
            }
        };
        s.frames += 1;
        let Some(color) = color else { continue };
        if last_color == Some(color) {
            continue;
        }
        let first = last_color.is_none();
        last_color = Some(color);
        if first || start.elapsed() < Duration::from_millis(300) {
            continue;
        }
        // The latest flip to this colour that happened before the frame.
        let f = flips.lock().unwrap();
        if let Some((_, t0)) = f.iter().rev().find(|(c, t)| *c == color && *t <= at) {
            let ms = at.duration_since(*t0).as_secs_f64() * 1000.0;
            if ms < 500.0 {
                s.latencies_ms.push(ms);
            }
        }
    }
    s
}

fn report(name: &str, s: Stats) {
    let mut l = s.latencies_ms;
    if l.is_empty() {
        println!(
            "{name}: {} frames, no colour changes seen{}",
            s.frames,
            s.error
                .map(|e| format!(" (error: {e})"))
                .unwrap_or_default()
        );
        return;
    }
    l.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| l[((l.len() - 1) as f64 * p).round() as usize];
    let mean = l.iter().sum::<f64>() / l.len() as f64;
    println!(
        "{name}: {} frames, {} flips seen; latency ms: mean {:.1}, median {:.1}, p90 {:.1}, max {:.1}, min {:.1}{}",
        s.frames,
        l.len(),
        mean,
        pct(0.5),
        pct(0.9),
        l[l.len() - 1],
        l[0],
        s.error.map(|e| format!(" (stopped: {e})")).unwrap_or_default()
    );
}

/// The pixel at (x, y) classified as WHITE or BLACK; None if neither (e.g.
/// the window isn't there).
fn read_pixel(
    ctx: &D3d11Context,
    tex: &ID3D11Texture2D,
    x: u32,
    y: u32,
    staging: &mut Option<ID3D11Texture2D>,
) -> Result<Option<u32>, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    if !staging.as_ref().is_some_and(|s| {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { s.GetDesc(&mut d) };
        d.Format == desc.Format
    }) {
        let sd = D3D11_TEXTURE2D_DESC {
            Width: 1,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: desc.SampleDesc,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { ctx.device.CreateTexture2D(&sd, None, Some(&mut t)) }
            .map_err(|e| format!("staging texture: {e}"))?;
        *staging = t;
    }
    let st = staging.as_ref().unwrap();
    let b = D3D11_BOX {
        left: x,
        top: y,
        front: 0,
        right: x + 1,
        bottom: y + 1,
        back: 1,
    };
    unsafe {
        ctx.immediate_context
            .CopySubresourceRegion(st, 0, 0, 0, 0, tex, 0, Some(&b));
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.immediate_context
            .Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .map_err(|e| format!("map: {e}"))?;
        // BGRA8 (the only format these tests see on SDR displays).
        let p = std::slice::from_raw_parts(m.pData as *const u8, 3);
        let (b0, g, r) = (p[0], p[1], p[2]);
        ctx.immediate_context.Unmap(st, 0);
        if UNKNOWN_LOGGED.fetch_add(1, Ordering::Relaxed) < 3
            && !((b0 > 200 && g > 200 && r > 200) || (b0 < 50 && g < 50 && r < 50))
        {
            println!(
                "  (pixel at {x},{y} is b={b0} g={g} r={r}; texture {}x{} format {:?})",
                desc.Width, desc.Height, desc.Format
            );
        }
        Ok(if b0 > 200 && g > 200 && r > 200 {
            Some(WHITE)
        } else if b0 < 50 && g < 50 && r < 50 {
            Some(BLACK)
        } else {
            None
        })
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(COLORREF(COLOR.load(Ordering::Acquire)));
            let r = RECT {
                left: 0,
                top: 0,
                right: WIN_SIZE,
                bottom: WIN_SIZE,
            };
            FillRect(dc, &r, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn flash_window(x: i32, y: i32, flips: Flips, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        let inst = GetModuleHandleW(None).unwrap();
        let class: Vec<u16> = "PenflowLatencyFlash\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(class.as_ptr()),
            PCWSTR(class.as_ptr()),
            WS_POPUP,
            x,
            y,
            WIN_SIZE,
            WIN_SIZE,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .expect("window");
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Irregular intervals 90..130 ms, so flips land anywhere within a
        // refresh interval.
        let mut rng: u32 = 0x1234_5678;
        let mut next = Instant::now() + Duration::from_millis(200);
        let mut msg = MSG::default();
        while !stop.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let now = Instant::now();
            if now >= next {
                let c = if COLOR.load(Ordering::Acquire) == WHITE {
                    BLACK
                } else {
                    WHITE
                };
                COLOR.store(c, Ordering::Release);
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
                let _ = GdiFlush();
                flips.lock().unwrap().push((c, Instant::now()));
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                next = Instant::now() + Duration::from_millis(90 + (rng >> 16) as u64 % 40);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = DestroyWindow(hwnd);
    }
}

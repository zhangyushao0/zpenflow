//! `penflow-probe` — record what Windows actually delivers.
//!
//! Opens a borderless topmost window over the primary monitor and logs, as
//! JSON lines:
//!
//! - every `WM_POINTER*` message (type, flags, pen pressure / pen flags),
//! - legacy mouse messages promoted from the pointer (`WM_?BUTTON*`),
//!   `WM_CONTEXTMENU`, and every 10th `WM_MOUSEMOVE`,
//! - global keyboard / mouse events from low-level hooks (with the
//!   `injected` flag),
//!
//! and at exit a `held` record: keys / buttons Windows still considers down
//! (`GetAsyncKeyState`) — the "stuck input" check.
//!
//! ```text
//! penflow-probe <out.jsonl> [--seconds N]
//! ```
//!
//! Meant for the test VM: it grabs focus and covers the screen.

#[cfg(windows)]
fn main() {
    probe::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("penflow-probe is Windows-only");
}

#[cfg(windows)]
mod probe {
    use std::cell::RefCell;
    use std::fs::File;
    use std::io::{BufWriter, Write};
    use std::time::Instant;

    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetStockObject, HBRUSH, WHITE_BRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_MBUTTON, VK_MENU,
        VK_RBUTTON, VK_SHIFT, VK_SPACE,
    };
    use windows::Win32::UI::Input::Pointer::{GetPointerPenInfo, GetPointerType, POINTER_PEN_INFO};
    use windows::Win32::UI::WindowsAndMessaging::*;

    struct State {
        out: BufWriter<File>,
        t0: Instant,
        moves: u64,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn log(line: String) {
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                let t = st.t0.elapsed().as_micros();
                let _ = writeln!(st.out, "{{\"t_us\":{t},{line}}}");
            }
        });
    }

    fn lo(v: usize) -> i32 {
        (v & 0xFFFF) as u16 as i16 as i32
    }
    fn hi(v: usize) -> i32 {
        ((v >> 16) & 0xFFFF) as u16 as i16 as i32
    }

    fn pointer_msg_name(msg: u32) -> Option<&'static str> {
        Some(match msg {
            WM_POINTERUPDATE => "update",
            WM_POINTERDOWN => "down",
            WM_POINTERUP => "up",
            WM_POINTERENTER => "enter",
            WM_POINTERLEAVE => "leave",
            WM_POINTERCAPTURECHANGED => "capture_changed",
            _ => return None,
        })
    }

    fn mouse_msg_name(msg: u32) -> Option<&'static str> {
        Some(match msg {
            WM_LBUTTONDOWN => "l_down",
            WM_LBUTTONUP => "l_up",
            WM_RBUTTONDOWN => "r_down",
            WM_RBUTTONUP => "r_up",
            WM_MBUTTONDOWN => "m_down",
            WM_MBUTTONUP => "m_up",
            WM_LBUTTONDBLCLK => "l_dbl",
            WM_RBUTTONDBLCLK => "r_dbl",
            _ => return None,
        })
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if let Some(name) = pointer_msg_name(msg) {
            let id = (wp.0 & 0xFFFF) as u32;
            let mut ty = windows::Win32::UI::WindowsAndMessaging::POINTER_INPUT_TYPE(0);
            let _ = unsafe { GetPointerType(id, &mut ty) };
            let mut pen = POINTER_PEN_INFO::default();
            let extra = if ty == PT_PEN && unsafe { GetPointerPenInfo(id, &mut pen) }.is_ok() {
                // Pen apps (Qt/Krita) compute sub-pixel positions from the
                // HIMETRIC location and the device's rectangles, not from
                // the pixel location: log both, and the rectangles.
                let pi = &pen.pointerInfo;
                let mut prect = windows::Win32::Foundation::RECT::default();
                let mut drect = windows::Win32::Foundation::RECT::default();
                let rects = unsafe {
                    windows::Win32::UI::Input::Pointer::GetPointerDeviceRects(
                        pi.sourceDevice,
                        &mut prect,
                        &mut drect,
                    )
                }
                .is_ok();
                format!(
                    ",\"pressure\":{},\"pen_flags\":{},\"pointer_flags\":{},\"px\":[{},{}],\"him\":[{},{}],\"him_raw\":[{},{}],\"dev_rect\":{},\"disp_rect\":{}",
                    pen.pressure,
                    pen.penFlags,
                    pi.pointerFlags.0,
                    pi.ptPixelLocation.x,
                    pi.ptPixelLocation.y,
                    pi.ptHimetricLocation.x,
                    pi.ptHimetricLocation.y,
                    pi.ptHimetricLocationRaw.x,
                    pi.ptHimetricLocationRaw.y,
                    if rects { format!("[{},{},{},{}]", prect.left, prect.top, prect.right, prect.bottom) } else { "null".into() },
                    if rects { format!("[{},{},{},{}]", drect.left, drect.top, drect.right, drect.bottom) } else { "null".into() },
                )
            } else {
                String::new()
            };
            log(format!(
                "\"src\":\"pointer\",\"msg\":\"{name}\",\"id\":{id},\"type\":{},\"x\":{},\"y\":{}{extra}",
                ty.0,
                lo(lp.0 as usize),
                hi(lp.0 as usize)
            ));
        } else if let Some(name) = mouse_msg_name(msg) {
            log(format!(
                "\"src\":\"mouse\",\"msg\":\"{name}\",\"x\":{},\"y\":{},\"extra\":{}",
                lo(lp.0 as usize),
                hi(lp.0 as usize),
                unsafe { GetMessageExtraInfo() }.0
            ));
        } else if msg == WM_MOUSEMOVE {
            let n = STATE.with(|s| {
                s.borrow_mut().as_mut().map(|st| {
                    st.moves += 1;
                    st.moves
                })
            });
            if n.unwrap_or(0) % 10 == 1 {
                log(format!(
                    "\"src\":\"mouse\",\"msg\":\"move\",\"x\":{},\"y\":{}",
                    lo(lp.0 as usize),
                    hi(lp.0 as usize)
                ));
            }
        } else if msg == WM_CONTEXTMENU {
            log(format!(
                "\"src\":\"mouse\",\"msg\":\"context_menu\",\"x\":{},\"y\":{}",
                lo(lp.0 as usize),
                hi(lp.0 as usize)
            ));
            return LRESULT(0);
        } else if msg == WM_TIMER || msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
        }
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    unsafe extern "system" fn ll_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if code >= 0 {
            let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
            let name = match wp.0 as u32 {
                WM_LBUTTONDOWN => Some("l_down"),
                WM_LBUTTONUP => Some("l_up"),
                WM_RBUTTONDOWN => Some("r_down"),
                WM_RBUTTONUP => Some("r_up"),
                WM_MBUTTONDOWN => Some("m_down"),
                WM_MBUTTONUP => Some("m_up"),
                _ => None,
            };
            if let Some(name) = name {
                log(format!(
                    "\"src\":\"ll_mouse\",\"msg\":\"{name}\",\"x\":{},\"y\":{},\"injected\":{}",
                    info.pt.x,
                    info.pt.y,
                    info.flags & LLMHF_INJECTED != 0
                ));
            }
        }
        unsafe { CallNextHookEx(None, code, wp, lp) }
    }

    unsafe extern "system" fn ll_keyboard(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if code >= 0 {
            let info = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
            let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            log(format!(
                "\"src\":\"ll_key\",\"vk\":{},\"down\":{down},\"injected\":{}",
                info.vkCode,
                info.flags.0 & LLKHF_INJECTED.0 != 0
            ));
        }
        unsafe { CallNextHookEx(None, code, wp, lp) }
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some(path) = args.first() else {
            eprintln!("usage: penflow-probe <out.jsonl> [--seconds N]");
            std::process::exit(2);
        };
        let seconds: u32 = args
            .iter()
            .position(|a| a == "--seconds")
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let out = BufWriter::new(File::create(path).expect("create output"));
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                out,
                t0: Instant::now(),
                moves: 0,
            })
        });

        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let hinst = GetModuleHandleW(None).expect("module");
            let class = w!("PenflowProbe");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
                hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST,
                class,
                w!("penflow-probe"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                w,
                h,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .expect("create window");
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            let mh = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse), Some(hinst.into()), 0).ok();
            let kh =
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard), Some(hinst.into()), 0).ok();
            log(format!(
                "\"src\":\"probe\",\"msg\":\"start\",\"w\":{w},\"h\":{h}"
            ));
            SetTimer(Some(hwnd), 1, seconds * 1000, None);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let keys: [(&str, VIRTUAL_KEY); 7] = [
                ("Ctrl", VK_CONTROL),
                ("Shift", VK_SHIFT),
                ("Alt", VK_MENU),
                ("Space", VK_SPACE),
                ("MouseLeft", VK_LBUTTON),
                ("MouseRight", VK_RBUTTON),
                ("MouseMiddle", VK_MBUTTON),
            ];
            let held: Vec<String> = keys
                .iter()
                .filter(|(_, vk)| (GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000 != 0)
                .map(|(n, _)| format!("\"{n}\""))
                .collect();
            log(format!(
                "\"src\":\"probe\",\"msg\":\"held\",\"keys\":[{}]",
                held.join(",")
            ));
            if let Some(h) = mh {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = kh {
                let _ = UnhookWindowsHookEx(h);
            }
            let _ = DestroyWindow(hwnd);
        }
        STATE.with(|s| {
            if let Some(mut st) = s.borrow_mut().take() {
                let _ = st.out.flush();
            }
        });
    }
}

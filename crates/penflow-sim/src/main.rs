//! `penflow-sim` — Penflow test harness CLI.
//!
//! ```text
//! penflow-sim replay <trace.jsonl> [--synthetic] [--no-touch] [--bind SLOT=SPEC]...
//!     Offline: push a recorded trace through the production input
//!     pipeline and print what the OS would have been told. Never injects.
//!
//! penflow-sim serve [--port N] [--live] [--synthetic] [--trace out.jsonl] [--bind SLOT=SPEC]...
//!     Run a screen-off session on 127.0.0.1:N and print every OS action.
//!     --live uses the real Win32 injector (requires PENFLOW_LIVE_INJECT=1;
//!     meant for the test VM, it drives the live desktop).
//!
//! penflow-sim drive <host:port> <script.json | trace.jsonl> [--realtime] [--client-version N]
//!     Connect a fake tablet to a running session and play a JSON scenario
//!     script or a recorded trace (--realtime keeps the trace's timing).
//! ```
//!
//! Binding specs: see `penflow_sim::profile` (`1=mouse:middle`,
//! `2=hold:ctrl+shift`, `3=tap:e`, `1=none`, `1=eraser`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use penflow_core::inject::model::PenBackendKind;
use penflow_sim::headless::{self, HeadlessOptions, InjectorChoice, PrintingSink};
use penflow_sim::tablet::{movink_hello_version, FakeTablet};
use penflow_sim::{describe, profile, replay, script, still_held, trace};

fn usage() -> ! {
    eprintln!(
        "usage:\n  penflow-sim replay <trace.jsonl> [--synthetic] [--no-touch] [--bind SLOT=SPEC]...\n  \
         penflow-sim serve [--port N] [--live] [--synthetic] [--trace out.jsonl] [--bind SLOT=SPEC]...\n  \
         penflow-sim drive <host:port> <script.json|trace.jsonl> [--realtime] [--client-version N]"
    );
    std::process::exit(2)
}

struct Args {
    positional: Vec<String>,
    binds: Vec<String>,
    synthetic: bool,
    no_touch: bool,
    live: bool,
    realtime: bool,
    port: u16,
    trace: Option<PathBuf>,
    client_version: u8,
}

fn parse_args(raw: &[String]) -> Args {
    let mut a = Args {
        positional: Vec::new(),
        binds: Vec::new(),
        synthetic: false,
        no_touch: false,
        live: false,
        realtime: false,
        port: 0,
        trace: None,
        client_version: penflow_protocol::CLIENT_PROTOCOL_REAL_LEAVE,
    };
    let mut it = raw.iter();
    while let Some(s) = it.next() {
        match s.as_str() {
            "--bind" => a.binds.push(it.next().cloned().unwrap_or_else(|| usage())),
            "--synthetic" => a.synthetic = true,
            "--no-touch" => a.no_touch = true,
            "--live" => a.live = true,
            "--realtime" => a.realtime = true,
            "--port" => {
                a.port = it
                    .next()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--trace" => a.trace = Some(it.next().unwrap_or_else(|| usage()).into()),
            "--client-version" => {
                a.client_version = it
                    .next()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            f if f.starts_with("--") => usage(),
            _ => a.positional.push(s.clone()),
        }
    }
    a
}

fn backend(a: &Args) -> PenBackendKind {
    if a.synthetic {
        PenBackendKind::SyntheticPointer
    } else {
        PenBackendKind::VMulti
    }
}

#[tokio::main]
async fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = raw.split_first() else {
        usage()
    };
    let a = parse_args(rest);
    let prof = profile::parse_profile(a.binds.iter().map(String::as_str)).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2)
    });
    let code = match cmd.as_str() {
        "replay" => cmd_replay(&a, prof),
        "serve" => cmd_serve(&a, prof).await,
        "drive" => cmd_drive(&a).await,
        _ => usage(),
    };
    std::process::exit(code)
}

fn cmd_replay(a: &Args, prof: penflow_core::inject::binding::PenButtonProfile) -> i32 {
    let [path] = a.positional.as_slice() else {
        usage()
    };
    let t = match trace::load(path.as_ref()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let r = match replay::replay_offline(&t, prof, backend(a), a.no_touch) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut so_far = Vec::new();
    for s in &r.steps {
        let Some(input) = &s.input else { continue };
        println!("{:>10.3} ms  {input}", s.t_us as f64 / 1000.0);
        for act in &s.actions {
            println!("{:>14}-> {}", "", describe(act));
        }
        so_far.extend(s.actions.iter().cloned());
    }
    println!("--- end of trace; held: {:?}", still_held(&so_far));
    for act in &r.teardown {
        println!("teardown -> {}", describe(act));
    }
    println!(
        "--- after teardown; held: {:?}",
        still_held(&r.all_actions())
    );
    0
}

async fn cmd_serve(a: &Args, prof: penflow_core::inject::binding::PenButtonProfile) -> i32 {
    let injector = if a.live {
        if std::env::var("PENFLOW_LIVE_INJECT").as_deref() != Ok("1") {
            eprintln!("--live drives the real desktop; set PENFLOW_LIVE_INJECT=1 (test VM only)");
            return 2;
        }
        InjectorChoice::Live
    } else {
        InjectorChoice::Sink {
            backend: backend(a),
            make: Arc::new(|| Box::new(PrintingSink)),
        }
    };
    // Same DPI mode the injector sets, so monitor rects are physical pixels.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let monitor = penflow_core::Engine::list_monitors()
        .ok()
        .and_then(|ms| {
            ms.into_iter()
                .find(|m| m.desktop_coords.0 == 0 && m.desktop_coords.1 == 0)
        })
        .unwrap_or_else(|| headless::fake_monitor(0, 0, 2880, 1800));
    eprintln!(
        "[sim] target {} {}x{} at {:?}",
        monitor.device_name, monitor.width, monitor.height, monitor.desktop_coords
    );
    loop {
        let mut h = match headless::start(HeadlessOptions {
            monitor: monitor.clone(),
            profile: prof.clone(),
            injector: injector.clone(),
            input_trace: a.trace.clone(),
            disable_touch: a.no_touch,
            bind: format!("127.0.0.1:{}", a.port),
        })
        .await
        {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[sim] bind failed: {e}");
                return 1;
            }
        };
        eprintln!("[sim] listening on {}", h.addr);
        let r = (&mut h.task).await;
        eprintln!("[sim] session ended: {r:?}");
        if a.port == 0 {
            return 0;
        }
    }
}

async fn cmd_drive(a: &Args) -> i32 {
    let [addr, path] = a.positional.as_slice() else {
        usage()
    };
    let addr = match tokio::net::lookup_host(addr.as_str())
        .await
        .ok()
        .and_then(|mut i| i.next())
    {
        Some(a) => a,
        None => {
            eprintln!("bad address {addr}");
            return 2;
        }
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{path}: {e}");
            return 1;
        }
    };
    let tablet = match FakeTablet::connect(addr, movink_hello_version(a.client_version)).await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("connect {addr}: {e}");
            return 1;
        }
    };
    tablet
        .wait_for(penflow_protocol::MSG_HELLO_PC, Duration::from_secs(10))
        .await;
    let res = if text.trim_start().starts_with('[') {
        match script::parse(&text) {
            Ok(steps) => script::play(tablet, &steps).await,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    } else {
        match trace::parse(&text) {
            Ok(t) => play_trace(tablet, &t, a.realtime).await,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("drive: {e}");
            1
        }
    }
}

async fn play_trace(
    mut tablet: FakeTablet,
    t: &trace::Trace,
    realtime: bool,
) -> std::io::Result<()> {
    let start = std::time::Instant::now();
    for f in &t.frames {
        if realtime {
            let due = Duration::from_micros(f.t_us);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                tokio::time::sleep(wait).await;
            }
        }
        tablet.send(f.msg_id, &f.payload).await?;
    }
    tablet.drop_connection().await;
    Ok(())
}

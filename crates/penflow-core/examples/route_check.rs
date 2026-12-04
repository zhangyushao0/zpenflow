//! Start the engine on a display the way a session does, and report the
//! route it picked and the packets it produced. Runs it twice in one
//! process, so a route demoted during the first run shows up in the
//! second.
//!
//! Run: `route_check [\\.\DISPLAYn] [seconds per run]`. The `[route]`
//! lines on stderr list every route tried. `PENFLOW_CAPTURE=wgc|dda`
//! forces a capture method. Exit code 0 if both runs produced a keyframe.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use penflow_core::encoder::Codec;
use penflow_core::Engine;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    let mons = Engine::list_monitors().expect("monitors");
    let mon = match args.get(1) {
        Some(name) => mons.iter().find(|m| &m.device_name == name).cloned(),
        None => mons
            .iter()
            .find(|m| m.attached_to_desktop && !m.adapter_is_software)
            .or_else(|| mons.iter().find(|m| m.attached_to_desktop))
            .cloned(),
    }
    .unwrap_or_else(|| {
        for m in &mons {
            eprintln!(
                "{} on {} attached={} {}x{}",
                m.device_name, m.adapter_name, m.attached_to_desktop, m.width, m.height
            );
        }
        panic!("no such display");
    });

    let mut ok = true;
    for run in 1..=2 {
        let engine = match Engine::builder(mon.clone())
            .codecs(vec![Codec::Hevc, Codec::H264])
            .bitrate_bps(10_000_000)
            .start()
        {
            Ok(e) => e,
            Err(e) => {
                println!("run {run}: engine failed to start: {e}");
                ok = false;
                continue;
            }
        };
        let queue = engine.packet_queue();
        let (mut packets, mut keyframes, start) = (0u32, 0u32, Instant::now());
        while start.elapsed() < Duration::from_secs(seconds) {
            if let Some(p) = queue.pop_timeout(Duration::from_millis(100)) {
                packets += 1;
                keyframes += p.is_keyframe as u32;
            }
            if engine.failure().is_some() {
                break;
            }
        }
        println!(
            "run {run}: {} -> {}x{}, {packets} packets, {keyframes} keyframes{}",
            engine.route(),
            engine.frame_size().0,
            engine.frame_size().1,
            engine
                .failure()
                .map_or(String::new(), |f| format!(", stopped: {f}"))
        );
        ok &= keyframes > 0;
        let _ = engine.stop();
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

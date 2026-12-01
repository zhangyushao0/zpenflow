//! Exercise `VddController` the way the GUI does, for testing the VDD
//! enable/disable path and its error reporting.
//!
//! Usage: `vdd_probe <instance-id|detect> [out-file]`
//!
//! Enables the device, waits two seconds, disables it, and writes what
//! happened to stdout and `out-file` (handy when started through
//! `runas /trustlevel`, which shows no output). Run it unelevated to go
//! through the resident elevated helper (one UAC prompt). `devcon.exe`
//! must sit at `<exe-dir>\vdd\devcon.exe`, as in the installed app.

use std::io::Write;
use std::process::ExitCode;

use penflow_server::vdd;
use penflow_server::VddController;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(|s| s.as_str()) == Some("--vdd-helper") {
        return vdd::helper_main(&argv[1..]);
    }
    let Some(target) = argv.get(1) else {
        eprintln!("usage: vdd_probe <instance-id|detect> [out-file]");
        return ExitCode::from(2);
    };
    let mut out: Box<dyn Write> = match argv.get(2) {
        Some(p) => Box::new(std::fs::File::create(p).expect("create out-file")),
        None => Box::new(std::io::stdout()),
    };
    let mut ctl = if target == "detect" {
        match VddController::detect() {
            Ok(Some(c)) => c,
            other => {
                let _ = writeln!(out, "detect: {other:?}");
                return ExitCode::from(1);
            }
        }
    } else {
        VddController::for_instance(target.clone())
    };
    let _ = writeln!(out, "instance: {}", ctl.instance_id());
    let r = ctl.enable();
    let _ = writeln!(out, "enable: {r:?}");
    if r.is_ok() {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = writeln!(out, "disable: {:?}", ctl.disable());
    }
    if r.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

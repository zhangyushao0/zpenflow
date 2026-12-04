//! `penflow-media.exe`: the media worker (see `penflow_core::worker`).
//!
//! It deliberately doesn't export `NvOptimusEnablement` /
//! `AmdPowerXpressRequestHighPerformance` like penflow-gui.exe does:
//! Windows' per-app graphics preference, which the GUI sets before
//! starting it, decides which GPU it runs on.

// No console window; stdin, stdout and stderr are pipes from the GUI.
#![windows_subsystem = "windows"]

fn main() {
    #[cfg(windows)]
    std::process::exit(penflow_core::worker::run_worker());
}

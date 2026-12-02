fn main() {
    // Export `NvOptimusEnablement` and `AmdPowerXpressRequestHighPerformance`
    // (defined in main.rs) from penflow-gui.exe. Rust doesn't export
    // symbols from executables on its own, and the GPU drivers only look
    // at the export table.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:NvOptimusEnablement");
        println!("cargo:rustc-link-arg-bins=/EXPORT:AmdPowerXpressRequestHighPerformance");
    }
    tauri_build::build()
}

//! Does exporting `NvOptimusEnablement` / `AmdPowerXpressRequestHighPerformance`
//! from the executable let a process that Windows would put on the
//! integrated GPU use the dedicated GPU's encoder? On a two-GPU laptop,
//! NVIDIA's encoder MFT can't be created (0x8000FFFF) from a process that
//! runs on the integrated GPU, while the virtual display is on the NVIDIA
//! adapter.
//!
//! Creates an encoder session at 2880x1800 on every hardware adapter.
//!
//! Rust doesn't export the two statics from an executable by itself; build
//! with: `cargo rustc --release -p penflow-core --example optimus_probe --
//! -C link-arg=/EXPORT:NvOptimusEnablement
//! -C link-arg=/EXPORT:AmdPowerXpressRequestHighPerformance`
//! (penflow-gui does the same in its build.rs).

use penflow_core::d3d11::{create_dxgi_factory, D3d11Context};
use penflow_core::encoder::mf::MfBackend;
use penflow_core::encoder::{Codec, EncoderBackend, PixelFormat, SessionConfig};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, DXGI_ERROR_NOT_FOUND};

/// Read by NVIDIA's Optimus driver: run this process on the dedicated GPU.
#[no_mangle]
#[used]
pub static NvOptimusEnablement: u32 = 1;
/// The same for AMD switchable graphics.
#[no_mangle]
#[used]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

fn main() {
    let factory = create_dxgi_factory().expect("factory");
    let first = unsafe { factory.EnumAdapters1(0) }.expect("adapter 0");
    let d = unsafe { first.GetDesc1() }.unwrap();
    println!(
        "first adapter (the one this process runs on): {}",
        String::from_utf16_lossy(&d.Description).trim_end_matches('\0')
    );
    let backend = MfBackend::new().expect("MF");
    let mut seen = Vec::new();
    let mut i = 0;
    loop {
        let a: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(i) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => panic!("{e}"),
        };
        i += 1;
        let d = unsafe { a.GetDesc1() }.unwrap();
        if d.Flags & 2 != 0 || seen.contains(&(d.VendorId, d.DeviceId)) {
            continue;
        }
        seen.push((d.VendorId, d.DeviceId));
        let ctx = D3d11Context::create_on_adapter(a).expect("device");
        for codec in [Codec::Hevc, Codec::H264] {
            let r = backend.make_session(
                &ctx,
                SessionConfig {
                    width: 2880,
                    height: 1800,
                    fps: 60,
                    bitrate_bps: 40_000_000,
                    codec,
                    input_format: PixelFormat::Nv12,
                },
            );
            println!(
                "{} {codec:?}: {}",
                ctx.adapter_name,
                match r {
                    Ok(_) => "session OK".to_string(),
                    Err(e) => format!("FAILED: {e}"),
                }
            );
        }
    }
}

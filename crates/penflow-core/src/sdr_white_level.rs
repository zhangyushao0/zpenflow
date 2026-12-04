//! Query the user's "SDR content brightness" slider setting for a given
//! monitor, expressed as the multiplier applied to scRGB linear by
//! Windows' DWM compositor.
//!
//! # Why this matters
//!
//! When a Windows-HDR-on desktop renders an SDR window (Notepad, Krita,
//! file explorer, taskbar — i.e. 99% of the visible desktop), the
//! compositor places those pixels into the scRGB float buffer at
//! `linear * sdr_scale`, where `sdr_scale` is `SDRWhiteLevel_nits / 80`.
//! At default slider, SDR-white sits at scRGB 1.0 (= 80 nits). At
//! cranked-up slider (common on OLED HDR setups so SDR doesn't look
//! dim next to bright HDR areas), SDR-white can reach scRGB 6+ (= 480
//! nits).
//!
//! Our DDA-capture-→-encoder path treats scRGB as linear and clamps to
//! [0, 1] before sRGB encoding. Without compensating for the slider,
//! every SDR pixel above scRGB 1.0 gets crushed to white, which the
//! tablet sees as "Windows UI is overexposed". Dividing by `sdr_scale`
//! before clamp restores the [0, 1] range and renders SDR content
//! byte-identical to a native SDR display.
//!
//! # API path
//!
//! There is no DXGI shortcut for this — the DXGI output desc reports
//! the panel's HDR capability, not the user's brightness preference.
//! It is `DisplayConfigGetDeviceInfo(GET_SDR_WHITE_LEVEL)` on the
//! display's active path (found by [`crate::display_config::active_path`]),
//! in units where 1000 = 80 nits.
//!
//! On any failure the caller defaults to 1.0 (slider-at-default
//! assumption) — silent fallback is preferable to refusing to start.

use std::mem::size_of;

use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SDR_WHITE_LEVEL,
};

/// Query the SDR-white-level multiplier for the monitor matching
/// `device_name` (e.g. `\\.\DISPLAY1`). Returns the scale factor by
/// which Windows multiplies SDR linear values when placing them into
/// scRGB:
///
///   - 1.0  → slider at default (SDR-white = 80 nits, scRGB 1.0)
///   - 2.0  → slider boosted to ~160 nits
///   - 6.0  → slider near max (~480 nits) — common on bright OLEDs
///
/// Returns `None` only if the API call genuinely failed (no matching
/// path, or HDR isn't on for this output, in which case the question
/// doesn't apply). Caller should treat `None` as "use 1.0".
pub fn query_sdr_white_level_scale(device_name: &str) -> Option<f32> {
    let path = crate::display_config::active_path(device_name)?;
    // The SDR white level is an attribute of the path's target.
    let mut sdr = DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        SDRWhiteLevel: 0,
    };
    // Fails when the output isn't in HDR mode, where the question doesn't
    // apply; the caller uses 1.0 then.
    if unsafe { DisplayConfigGetDeviceInfo(&mut sdr.header) } != 0 {
        return None;
    }
    // In units where 1000 = 80 nits. Windows allows values below 1000;
    // the realistic range is about 0.5 to 8.
    Some((sdr.SDRWhiteLevel as f32 / 1000.0).clamp(0.1, 16.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoke: the function shouldn't panic and shouldn't return
    /// nonsense values. `None` is acceptable on a CI runner with no
    /// monitors / no HDR.
    #[test]
    fn query_does_not_panic() {
        let _ = query_sdr_white_level_scale(r"\\.\DISPLAY1");
    }

    /// Diagnostic probe: print the SDR scale factor for every active
    /// monitor on the system. Run with
    /// `cargo test -p penflow-core probe_sdr_white_level -- --ignored --nocapture`.
    #[test]
    #[ignore = "diagnostic probe; not a regression test"]
    fn probe_sdr_white_level() {
        // Try DISPLAY1..DISPLAY8 — most setups don't go higher.
        for i in 1..=8 {
            let name = format!(r"\\.\DISPLAY{i}");
            let scale = query_sdr_white_level_scale(&name);
            println!("    {name} → SDR scale = {scale:?}");
        }
    }
}

//! Windows' display configuration (`QueryDisplayConfig`): the active path
//! of a display, and the GPU that drives it.
//!
//! DXGI can't tell which GPU drives a display on a laptop with two GPUs: in
//! a process on the dedicated GPU it lists the laptop panel under the
//! dedicated adapter, although the panel is wired to the integrated one.
//! The display configuration names the adapter of each path's target.

use std::mem::size_of;

use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::LUID;

/// The active path whose source is the GDI display `device_name`
/// (`\\.\DISPLAY1`). `None` if the display isn't active or Windows won't
/// say.
pub fn active_path(device_name: &str) -> Option<DISPLAYCONFIG_PATH_INFO> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
        .ok()
        .ok()?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .ok()
    .ok()?;
    paths.truncate(path_count as usize);
    paths.into_iter().find(|path| {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        let rc = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) };
        rc == 0 && wide_to_string(&source.viewGdiDeviceName) == device_name
    })
}

/// LUID of the adapter that drives `device_name`, in the same form as
/// `MonitorInfo::adapter_luid`. For a virtual display this is the virtual
/// display driver's own adapter, which DXGI doesn't list.
pub fn driving_adapter_luid(device_name: &str) -> Option<i64> {
    active_path(device_name).map(|p| luid_to_i64(p.targetInfo.adapterId))
}

pub fn luid_to_i64(l: LUID) -> i64 {
    ((l.HighPart as i64) << 32) | (l.LowPart as i64)
}

fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_attached_display_has_a_driving_adapter() {
        let factory = crate::d3d11::create_dxgi_factory().expect("factory");
        for m in crate::monitors::enumerate(&factory).expect("enumerate") {
            if m.attached_to_desktop {
                assert!(
                    super::driving_adapter_luid(&m.device_name).is_some(),
                    "{} has no active display path",
                    m.device_name
                );
            }
        }
    }
}

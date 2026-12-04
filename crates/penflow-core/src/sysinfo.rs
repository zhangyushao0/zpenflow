//! A line about the system for the top of the log: the Windows version and
//! the GPUs, so a bug report carries them without asking (#47 needed a
//! second round trip for `winver`).

use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

const CURRENT_VERSION: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");

fn reg_string(name: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut len = std::mem::size_of_val(&buf) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            CURRENT_VERSION,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

fn reg_dword(name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut len = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            CURRENT_VERSION,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()?;
    Some(value)
}

/// `Windows 10 22H2 (build 19045.3570)`.
pub fn windows_version() -> String {
    let build = reg_string(w!("CurrentBuild")).unwrap_or_else(|| "?".into());
    // ProductName still says "Windows 10" on Windows 11.
    let name = match build.parse::<u32>() {
        Ok(b) if b >= 22000 => "Windows 11",
        Ok(_) => "Windows 10",
        Err(_) => "Windows",
    };
    let release = reg_string(w!("DisplayVersion"))
        .or_else(|| reg_string(w!("ReleaseId")))
        .unwrap_or_default();
    let ubr = reg_dword(w!("UBR")).map_or(String::new(), |u| format!(".{u}"));
    format!("{name} {release} (build {build}{ubr})")
}

/// The hardware GPUs in DXGI order. The first is the one this process runs
/// on, which matters on laptops with two GPUs.
pub fn gpus() -> Vec<String> {
    crate::d3d11::create_dxgi_factory()
        .and_then(|f| crate::route::hardware_gpus(&f))
        .map(|g| g.into_iter().map(|g| g.name).collect())
        .unwrap_or_default()
}

/// `Windows 10 22H2 (build 19045.3570); GPUs: NVIDIA GeForce GTX 960M
/// (this process), Intel(R) HD Graphics 530`.
pub fn summary() -> String {
    let gpus = gpus();
    let list = if gpus.is_empty() {
        "none found".to_string()
    } else {
        gpus.iter()
            .enumerate()
            .map(|(i, g)| {
                if i == 0 && gpus.len() > 1 {
                    format!("{g} (this process)")
                } else {
                    g.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("{}; GPUs: {list}", windows_version())
}

#[cfg(test)]
mod tests {
    #[test]
    fn summary_names_windows_and_a_gpu_list() {
        let s = super::summary();
        assert!(s.starts_with("Windows"), "{s}");
        assert!(s.contains("(build "), "{s}");
        assert!(s.contains("; GPUs: "), "{s}");
    }
}

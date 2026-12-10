//! What the log needs when Windows refuses to activate an encoder MFT.
//!
//! `IMFActivate::ActivateObject` runs Media Foundation's merit check on
//! hardware MFTs: it validates the MFT binary's certificate against the
//! system GRL (global revocation list, `%ProgramData%\Microsoft\MF\*.GRL`).
//! When that fails (`MF_E_GRL_VERSION_TOO_LOW` on one fully updated
//! Windows 10 22H2 machine) the HRESULT alone doesn't say why, so this logs,
//! once per process, everything that check depends on: the Windows edition,
//! the GPU driver, the MFT's DLL and its signature, the GRL files and the
//! Media Foundation registry settings. Every line starts with `[mf-diag]`.

use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{Interface, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, HANDLE, HWND};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT,
    HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ,
    REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};

static LOGGED: AtomicBool = AtomicBool::new(false);

/// Log why activating `activate` may have failed with `err`. Only the first
/// call in a process logs: a session retries every route on every
/// reconnect, and the answers don't change.
pub(super) fn log_activation_failure(
    activate: &IMFActivate,
    adapter: &IDXGIAdapter1,
    err: &windows::core::Error,
) {
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    let d = |s: String| eprintln!("[mf-diag] {s}");
    d(format!("activation failed: {err}"));

    for (name, value) in reg_values(
        HKEY_LOCAL_MACHINE,
        "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
    ) {
        if [
            "ProductName",
            "EditionID",
            "CompositionEditionID",
            "InstallationType",
            "DisplayVersion",
            "CurrentBuild",
            "UBR",
            "BuildLabEx",
        ]
        .contains(&name.as_str())
        {
            d(format!("os {name} = {value}"));
        }
    }

    match unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) } {
        Ok(v) => d(format!("gpu driver (UMD) version {}", version4(v as u64))),
        Err(e) => d(format!("gpu driver version unavailable: {e}")),
    }

    let attrs: &IMFAttributes = activate;
    let clsid = unsafe { attrs.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok();
    d(format!(
        "mft name {:?}, clsid {}, vendor {:?}, hardware url {:?}, codec merit attribute {}",
        attr_string(attrs, &MFT_FRIENDLY_NAME_Attribute),
        clsid.map_or("?".into(), |c| format!("{c:?}")),
        attr_string(attrs, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
        attr_string(attrs, &MFT_ENUM_HARDWARE_URL_Attribute),
        unsafe { attrs.GetUINT32(&MFT_CODEC_MERIT_Attribute) }
            .map_or_else(|e| format!("absent ({})", e.code()), |m| m.to_string()),
    ));
    if let Some(clsid) = clsid {
        log_mft_dll(&clsid);
    }

    log_grl_files();

    for key in [
        "SOFTWARE\\Microsoft\\Windows Media Foundation",
        "SOFTWARE\\Microsoft\\Windows Media Foundation\\HardwareMFT",
        "SOFTWARE\\Microsoft\\Windows Media Foundation\\Platform",
        "SOFTWARE\\Policies\\Microsoft\\Windows Media Foundation",
    ] {
        let values = reg_values(HKEY_LOCAL_MACHINE, key);
        if values.is_empty() {
            d(format!("registry HKLM\\{key}: no values (or no key)"));
        }
        for (name, value) in values {
            d(format!("registry HKLM\\{key} {name:?} = {value}"));
        }
    }
}

/// Ask Media Foundation for the merit of an MFT created without the
/// activation object, which runs the same certificate check on its own.
pub(super) fn log_merit(transform: &IMFTransform, clsid: &GUID) {
    let verifier = clsid_bytes(clsid);
    match unsafe { MFGetMFTMerit(transform, &verifier) } {
        Ok(m) => eprintln!("[mf-diag] MFGetMFTMerit on the directly created MFT: merit {m}"),
        Err(e) => eprintln!("[mf-diag] MFGetMFTMerit on the directly created MFT failed: {e}"),
    }
}

fn clsid_bytes(g: &GUID) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..16].copy_from_slice(&g.data4);
    b
}

fn log_mft_dll(clsid: &GUID) {
    let key = format!("CLSID\\{{{clsid:?}}}\\InprocServer32");
    let Some(raw) = reg_default_string(HKEY_CLASSES_ROOT, &key) else {
        eprintln!("[mf-diag] mft dll: HKCR\\{key} has no path");
        return;
    };
    let path = expand_env(&raw);
    let path = if Path::new(&path).is_absolute() {
        PathBuf::from(path)
    } else {
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        Path::new(&sys).join("System32").join(path)
    };
    let meta = std::fs::metadata(&path)
        .map(|m| {
            format!(
                "{} bytes, modified {}",
                m.len(),
                fmt_time(m.modified().ok())
            )
        })
        .unwrap_or_else(|e| format!("not readable: {e}"));
    eprintln!(
        "[mf-diag] mft dll {} ({meta}), file version {}, embedded signature: {}",
        path.display(),
        file_version(&path).unwrap_or_else(|| "?".into()),
        verify_signature(&path),
    );
}

fn log_grl_files() {
    let data = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
    let dir = Path::new(&data).join("Microsoft").join("MF");
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            let names: Vec<String> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            eprintln!("[mf-diag] {} holds {names:?}", dir.display());
        }
        Err(e) => eprintln!("[mf-diag] {} not readable: {e}", dir.display()),
    }
    for name in ["Active.GRL", "Pending.GRL"] {
        let path = dir.join(name);
        let line = match (std::fs::metadata(&path), std::fs::read(&path)) {
            (Ok(m), Ok(bytes)) => format!(
                "{} bytes, modified {}, header {}",
                bytes.len(),
                fmt_time(m.modified().ok()),
                hex(&bytes[..bytes.len().min(48)]),
            ),
            (Err(e), _) | (_, Err(e)) => format!("not readable: {e}"),
        };
        eprintln!("[mf-diag] {name}: {line}");
    }
}

fn verify_signature(path: &Path) -> String {
    let wide = HSTRING::from(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        hFile: HANDLE::default(),
        pgKnownSubject: ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    data.Anonymous.pFile = &mut file;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            HWND::default(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        WinVerifyTrust(
            HWND::default(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    if status == 0 {
        "valid".into()
    } else {
        let code = windows::core::HRESULT(status);
        format!("{code} ({})", code.message())
    }
}

fn file_version(path: &Path) -> Option<String> {
    let wide = HSTRING::from(path.as_os_str());
    let size = unsafe { GetFileVersionInfoSizeW(&wide, None) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(&wide, None, size, buf.as_mut_ptr().cast()) }.ok()?;
    let mut info: *mut core::ffi::c_void = ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe {
        VerQueryValueW(
            buf.as_ptr().cast(),
            windows::core::w!("\\"),
            &mut info,
            &mut len,
        )
    };
    if !found.as_bool()
        || info.is_null()
        || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
    {
        return None;
    }
    let fixed = unsafe { &*(info as *const VS_FIXEDFILEINFO) };
    Some(version4(
        ((fixed.dwFileVersionMS as u64) << 32) | fixed.dwFileVersionLS as u64,
    ))
}

/// `a.b.c.d` from four 16-bit fields, high to low.
fn version4(v: u64) -> String {
    format!(
        "{}.{}.{}.{}",
        (v >> 48) & 0xffff,
        (v >> 32) & 0xffff,
        (v >> 16) & 0xffff,
        v & 0xffff
    )
}

fn attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p = PWSTR(ptr::null_mut());
    let mut len = 0u32;
    unsafe { attrs.GetAllocatedString(key, &mut p, &mut len) }.ok()?;
    let s = unsafe { p.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn reg_default_string(root: HKEY, subkey: &str) -> Option<String> {
    let key = HSTRING::from(subkey);
    let mut buf = [0u16; 1024];
    let mut len = std::mem::size_of_val(&buf) as u32;
    unsafe {
        RegGetValueW(
            root,
            &key,
            PCWSTR::null(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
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

/// Every value of a key, formatted for the log. Empty if the key is absent.
fn reg_values(root: HKEY, subkey: &str) -> Vec<(String, String)> {
    let key_name = HSTRING::from(subkey);
    let mut key = HKEY::default();
    if unsafe { RegOpenKeyExW(root, &key_name, None, KEY_READ, &mut key) }.is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut name_len = name.len() as u32;
        let mut kind = 0u32;
        let mut data = [0u8; 2048];
        let mut data_len = data.len() as u32;
        let r = unsafe {
            RegEnumValueW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if r == ERROR_NO_MORE_ITEMS {
            break;
        }
        if r.is_err() {
            // Too long for the buffers: skip it, keep going.
            if index > 1000 {
                break;
            }
            continue;
        }
        let name = String::from_utf16_lossy(&name[..name_len as usize]);
        let name = if name.is_empty() {
            "(default)".into()
        } else {
            name
        };
        out.push((
            name,
            fmt_reg(REG_VALUE_TYPE(kind), &data[..data_len as usize]),
        ));
    }
    let _ = unsafe { RegCloseKey(key) };
    out
}

fn fmt_reg(kind: REG_VALUE_TYPE, data: &[u8]) -> String {
    let utf16 = |d: &[u8]| -> String {
        let w: Vec<u16> = d
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&w)
    };
    match kind {
        REG_DWORD if data.len() >= 4 => {
            let v = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            format!("{v} (0x{v:x})")
        }
        REG_QWORD if data.len() >= 8 => {
            let v = u64::from_le_bytes(data[..8].try_into().unwrap());
            format!("{v} (0x{v:x})")
        }
        REG_SZ | REG_EXPAND_SZ => format!("{:?}", utf16(data).trim_end_matches('\0')),
        REG_MULTI_SZ => {
            let s = utf16(data);
            let parts: Vec<&str> = s.split('\0').filter(|p| !p.is_empty()).collect();
            format!("{parts:?}")
        }
        _ => format!("type {} [{}]", kind.0, hex(&data[..data.len().min(32)])),
    }
}

fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        let Some(len) = rest[start + 1..].find('%') else {
            break;
        };
        let var = &rest[start + 1..start + 1 + len];
        out.push_str(&rest[..start]);
        match std::env::var(var) {
            Ok(v) => out.push_str(&v),
            Err(_) => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out.push_str(rest);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `2024-04-01 04:37:50 UTC`.
fn fmt_time(t: Option<SystemTime>) -> String {
    let Some(secs) = t
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
    else {
        return "?".into();
    };
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times_versions_and_env() {
        assert_eq!(
            fmt_time(Some(
                UNIX_EPOCH + std::time::Duration::from_secs(1_711_946_270)
            )),
            "2024-04-01 04:37:50 UTC"
        );
        assert_eq!(version4(0x001f_0000_000f_1088), "31.0.15.4232");
        std::env::set_var("PENFLOW_DIAG_TEST", "X");
        assert_eq!(
            expand_env("%PENFLOW_DIAG_TEST%\\a\\%NOPE_NOT_SET%"),
            "X\\a\\%NOPE_NOT_SET%"
        );
    }

    #[test]
    fn clsid_bytes_match_the_guid_layout() {
        let g = GUID::from_u128(0x00112233_4455_6677_8899_aabbccddeeff);
        assert_eq!(
            clsid_bytes(&g),
            [
                0x33, 0x22, 0x11, 0x00, 0x55, 0x44, 0x77, 0x66, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );
    }
}

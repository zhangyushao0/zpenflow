//! Windows-only OS integration: autostart registry entry + UAC
//! re-launch. Stubs for non-Windows platforms keep the call sites
//! cross-platform-clean.

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HWND};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, ShellExecuteW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

    /// Subkey under HKCU that Windows scans on logon. Adding a value here
    /// makes the executable launch on every user sign-in.
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Penflow";

    /// Name of the Task Scheduler task we create when "run as admin" is
    /// on. The task is configured with `/RL HIGHEST` so launching it
    /// runs Penflow elevated WITHOUT a UAC prompt — the prompt is
    /// charged once at task-creation time and never again.
    const ADMIN_TASK_NAME: &str = "Penflow";

    use penflow_core::win::{hidden, wide_z};

    pub fn current_exe() -> std::io::Result<PathBuf> {
        std::env::current_exe()
    }

    /// Whether the no-UAC admin task may point at this exe: only when it
    /// lives under Program Files, which normal users can't write to. A
    /// task pointing at a user-writable exe would hand elevation to any
    /// process that replaces the file.
    pub fn admin_task_allowed() -> bool {
        use windows::Win32::UI::Shell::{
            FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
        };
        let Ok(exe) = current_exe() else {
            return false;
        };
        let roots: Vec<PathBuf> = [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86]
            .iter()
            .filter_map(|id| unsafe {
                let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
                let s = p.to_string().ok();
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                s.map(PathBuf::from)
            })
            .collect();
        let ok = super::is_inside_any(&exe, &roots);
        if !ok {
            eprintln!(
                "[gui] {} is not under Program Files: no admin scheduled task, \
                 run-as-admin elevates through UAC",
                exe.display()
            );
        }
        ok
    }

    pub fn set_autostart(enabled: bool) -> std::io::Result<()> {
        unsafe {
            let subkey = wide_z(RUN_KEY);
            let mut hkey: HKEY = HKEY::default();
            let create = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut hkey,
                None,
            );
            if !create.is_ok() {
                return Err(std::io::Error::other(format!(
                    "RegCreateKeyExW: 0x{:08X}",
                    create.0
                )));
            }

            let value = wide_z(VALUE_NAME);
            let result: std::io::Result<()> = if enabled {
                let exe = current_exe()?;
                // Quote the path so spaces don't split it on logon.
                let cmd = format!("\"{}\"", exe.display());
                let cmd_w = wide_z(&cmd);
                let r = RegSetValueExW(
                    hkey,
                    PCWSTR(value.as_ptr()),
                    Some(0),
                    REG_SZ,
                    Some(bytes_of_u16(&cmd_w)),
                );
                if r.is_ok() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "RegSetValueExW: 0x{:08X}",
                        r.0
                    )))
                }
            } else {
                let r = RegDeleteValueW(hkey, PCWSTR(value.as_ptr()));
                if r.is_ok() || r == ERROR_FILE_NOT_FOUND {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "RegDeleteValueW: 0x{:08X}",
                        r.0
                    )))
                }
            };
            let _ = RegCloseKey(hkey);
            result
        }
    }

    fn bytes_of_u16(buf: &[u16]) -> &[u8] {
        // SAFETY: `[u16]` is `[u8; 2]`-aligned and we expose the same
        // total length in bytes; `RegSetValueExW` reads the byte buffer
        // and treats it as wide-char data via REG_SZ.
        unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, std::mem::size_of_val(buf)) }
    }

    /// Best-effort check: are we running with elevated privileges?
    pub fn is_elevated() -> bool {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut token: HANDLE = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut _ as *mut _),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        }
    }

    /// Spawn a fresh elevated copy of the running executable and return.
    /// Caller is expected to exit the current (unelevated) process.
    /// Triggers a UAC prompt; if the user declines, returns `Err`.
    pub fn relaunch_elevated() -> std::io::Result<()> {
        let exe = current_exe()?;
        let exe_w = wide_z(exe.as_os_str());
        let verb_w = wide_z("runas");
        unsafe {
            let h = ShellExecuteW(
                None,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(exe_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            // ShellExecuteW returns an HINSTANCE; values <= 32 indicate
            // failure (per docs).
            if (h.0 as isize) <= 32 {
                return Err(std::io::Error::other(format!(
                    "ShellExecuteW(runas) returned {}",
                    h.0 as isize
                )));
            }
        }
        Ok(())
    }

    /// Does a Task Scheduler task named `Penflow` exist? Used both by
    /// the launcher (decides whether `schtasks /Run` is available as a
    /// no-UAC fast path) and by save_settings (decides whether to
    /// create vs. update). Query is unprivileged.
    pub fn has_admin_task() -> bool {
        let mut cmd = Command::new("schtasks.exe");
        cmd.args(["/Query", "/TN", ADMIN_TASK_NAME])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hidden(&mut cmd)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Create or replace the `Penflow` task. Run level `HIGHEST` is the
    /// magic that makes subsequent `/Run` invocations skip UAC. When
    /// `with_logon_trigger` is true, the task fires on every user
    /// logon (autostart-as-admin); otherwise it only runs on demand.
    /// Creating a Highest-level task requires admin → first call burns
    /// one UAC prompt; future calls (e.g. flipping autostart later)
    /// reuse that elevation if we're already running as admin.
    pub fn create_admin_task(with_logon_trigger: bool) -> std::io::Result<()> {
        let exe = current_exe()?;
        let user = current_user();
        let xml = super::admin_task_xml(&exe.to_string_lossy(), &user, with_logon_trigger);
        // schtasks /XML wants a file; UTF-16 LE with a BOM is what Task
        // Scheduler itself exports.
        let path = std::env::temp_dir().join(format!("penflow-task-{}.xml", std::process::id()));
        let mut bytes = vec![0xFF, 0xFE];
        for u in xml.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&path, bytes)?;
        let path_s = path.to_string_lossy().into_owned();
        let r = run_schtasks(&["/Create", "/TN", ADMIN_TASK_NAME, "/XML", &path_s, "/F"]);
        let _ = std::fs::remove_file(&path);
        r
    }

    /// `DOMAIN\user` of the signed-in user, for the logon trigger and the
    /// task principal.
    fn current_user() -> String {
        let user = std::env::var("USERNAME").unwrap_or_default();
        match std::env::var("USERDOMAIN") {
            Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
            _ => user,
        }
    }

    /// Delete the `Penflow` task. No-op if it doesn't exist. Needs admin
    /// only because the task we created is `RL HIGHEST` (Microsoft
    /// gates manipulation of elevated tasks).
    pub fn delete_admin_task() -> std::io::Result<()> {
        if !has_admin_task() {
            return Ok(());
        }
        run_schtasks(&["/Delete", "/TN", ADMIN_TASK_NAME, "/F"])
    }

    /// Trigger an immediate run of the task. Returns once schtasks
    /// reports the start (the task itself runs async). The newly-
    /// spawned penflow-gui.exe inherits Highest run level → elevated,
    /// no UAC. Caller is expected to exit the current (unelevated)
    /// process.
    pub fn run_admin_task() -> std::io::Result<()> {
        let mut cmd = Command::new("schtasks.exe");
        cmd.args(["/Run", "/TN", ADMIN_TASK_NAME])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = hidden(&mut cmd).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "schtasks /Run /TN {ADMIN_TASK_NAME} exit={status:?}"
            )))
        }
    }

    /// Invoke schtasks.exe with the given args. If we're already
    /// elevated, spawn directly; otherwise re-run schtasks via
    /// `ShellExecuteEx("runas")` which costs one UAC prompt. We block
    /// on the elevated child so the caller knows whether the task
    /// operation actually completed.
    fn run_schtasks(args: &[&str]) -> std::io::Result<()> {
        if is_elevated() {
            let mut cmd = Command::new("schtasks.exe");
            cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = hidden(&mut cmd).output()?;
            return if out.status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "schtasks {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            };
        }

        // Unelevated path: runas via ShellExecuteEx, wait for exit code.
        let params = serialize_args(args);
        let exe_w = wide_z("schtasks.exe");
        let params_w = wide_z(&params);
        let verb_w = wide_z("runas");

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: HWND::default(),
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            lpDirectory: PCWSTR::null(),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut sei) }
            .map_err(|e| std::io::Error::other(format!("ShellExecuteExW(runas): {e}")))?;
        let process = sei.hProcess;
        if process.is_invalid() {
            return Err(std::io::Error::other(
                "ShellExecuteEx returned no process handle (UAC declined?)",
            ));
        }
        let _ = unsafe { WaitForSingleObject(process, INFINITE) };
        let mut code: u32 = 0;
        let _ = unsafe { GetExitCodeProcess(process, &mut code) };
        let _ = unsafe { CloseHandle(process) };
        if code == 0 {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("schtasks exit={code}")))
        }
    }

    /// Run an arbitrary executable elevated, wait for completion,
    /// return its exit code. UAC prompt unless we're already elevated.
    /// Used by the VMulti fallback-install command (issue #23 follow-up).
    /// Whether a VMulti device node (`pentablet\hid`) exists, working or
    /// not. Same check as the MSI: `devcon find` needs no elevation.
    pub fn vmulti_node_exists(devcon: &std::path::Path) -> std::io::Result<bool> {
        let out = hidden(Command::new(devcon).args(["find", r"pentablet\hid"])).output()?;
        Ok(!String::from_utf8_lossy(&out.stdout).contains("No matching"))
    }

    pub fn run_elevated_wait(exe: &std::path::Path, params: &str) -> std::io::Result<i32> {
        let exe_w = wide_z(exe.as_os_str());
        let params_w = wide_z(params);
        let verb_w = wide_z("runas");

        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: HWND::default(),
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params_w.as_ptr()),
            lpDirectory: PCWSTR::null(),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut sei) }
            .map_err(|e| std::io::Error::other(format!("ShellExecuteExW(runas): {e}")))?;
        let process = sei.hProcess;
        if process.is_invalid() {
            return Err(std::io::Error::other(
                "ShellExecuteEx returned no process handle (UAC declined?)",
            ));
        }
        let _ = unsafe { WaitForSingleObject(process, INFINITE) };
        let mut code: u32 = 0;
        let _ = unsafe { GetExitCodeProcess(process, &mut code) };
        let _ = unsafe { CloseHandle(process) };
        Ok(code as i32)
    }

    /// Quote each argv element for the Windows command line. The
    /// rules ShellExecute uses are CommandLineToArgvW-compatible:
    /// wrap in `"` if it has whitespace or quotes; double interior
    /// quotes by escaping with backslashes.
    fn serialize_args(args: &[&str]) -> String {
        args.iter()
            .map(|a| {
                let needs_quote =
                    a.is_empty() || a.contains(|c: char| c.is_whitespace() || c == '"');
                if needs_quote {
                    let escaped = a.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("\"{escaped}\"")
                } else {
                    (*a).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn is_autostart_enabled() -> bool {
        false
    }
    pub fn set_autostart(_enabled: bool) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "autostart only implemented on Windows",
        ))
    }
    pub fn is_elevated() -> bool {
        false
    }
    pub fn relaunch_elevated() -> std::io::Result<()> {
        Err(std::io::Error::other(
            "elevated re-launch only implemented on Windows",
        ))
    }
    pub fn has_admin_task() -> bool {
        false
    }
    pub fn admin_task_allowed() -> bool {
        false
    }
    pub fn create_admin_task(_with_logon_trigger: bool) -> std::io::Result<()> {
        Err(std::io::Error::other(
            "admin task only implemented on Windows",
        ))
    }
    pub fn delete_admin_task() -> std::io::Result<()> {
        Ok(())
    }
    pub fn run_admin_task() -> std::io::Result<()> {
        Err(std::io::Error::other(
            "admin task only implemented on Windows",
        ))
    }
    pub fn vmulti_node_exists(_devcon: &std::path::Path) -> std::io::Result<bool> {
        Ok(false)
    }
    pub fn run_elevated_wait(_exe: &std::path::Path, _params: &str) -> std::io::Result<i32> {
        Err(std::io::Error::other(
            "elevated run only implemented on Windows",
        ))
    }
}

pub use imp::*;

/// Is `path` inside one of `roots`? Compares whole path components,
/// case-insensitively (Windows paths), so `C:\Program Files Evil\x.exe`
/// is not inside `C:\Program Files`. Paths with `..` never count.
pub fn is_inside_any(path: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    use std::path::{Component, Path, PathBuf};
    fn norm(p: &Path) -> Option<PathBuf> {
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                Component::ParentDir => return None,
                Component::CurDir => {}
                c => out.push(c.as_os_str().to_string_lossy().to_lowercase()),
            }
        }
        Some(out)
    }
    let Some(p) = norm(path) else {
        return false;
    };
    roots.iter().filter_map(|r| norm(r)).any(|r| {
        r.components().any(|c| matches!(c, Component::Normal(_))) && p.starts_with(&r) && p != r
    })
}

/// Task Scheduler definition for the "run as administrator" task.
///
/// `schtasks /Create /SC ONLOGON /RL HIGHEST` left everything else at Task
/// Scheduler's defaults: don't start on battery and stop when the laptop
/// is unplugged, kill after 72 hours, below-normal priority, and a logon
/// trigger that fires for *every* user. For a program that runs all day
/// that meant Penflow vanished when a laptop was unplugged or after three
/// days, and captured/encoded at low priority. Here every one of those is
/// set explicitly. Without the logon trigger the task has no trigger at
/// all and only runs on demand (`schtasks /Run`).
pub fn admin_task_xml(exe: &str, user: &str, with_logon_trigger: bool) -> String {
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }
    let (exe, user) = (esc(exe), esc(user));
    let triggers = if with_logon_trigger {
        format!(
            "<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>"
        )
    } else {
        String::new()
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts Penflow with administrator rights without a UAC prompt.</Description></RegistrationInfo>
  {triggers}
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{exe}</Command></Exec>
  </Actions>
</Task>
"#
    )
}

#[cfg(test)]
mod location_tests {
    use super::is_inside_any;
    use std::path::{Path, PathBuf};

    #[test]
    fn only_exes_under_program_files_count() {
        let roots = [
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        let yes = [
            r"C:\Program Files\Penflow\penflow-gui.exe",
            r"c:\program files\Penflow\penflow-gui.exe",
            r"C:\Program Files (x86)\Penflow\penflow-gui.exe",
        ];
        let no = [
            r"C:\Users\me\AppData\Local\Penflow\penflow-gui.exe",
            r"C:\repo\zpenflow\target\release\penflow-gui.exe",
            r"C:\Program Files Evil\penflow-gui.exe",
            r"C:\Program Files\..\Users\me\penflow-gui.exe",
            r"C:\Program Files",
            r"D:\Program Files\Penflow\penflow-gui.exe",
        ];
        for p in yes {
            assert!(is_inside_any(Path::new(p), &roots), "{p}");
        }
        for p in no {
            assert!(!is_inside_any(Path::new(p), &roots), "{p}");
        }
    }
}

#[cfg(test)]
mod task_xml_tests {
    use super::admin_task_xml;

    #[test]
    fn task_survives_battery_and_long_runs_at_normal_priority() {
        let x = admin_task_xml(r"C:\Program Files\Penflow\penflow-gui.exe", r"PC\me", true);
        for needle in [
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<Priority>4</Priority>",
            "<RunLevel>HighestAvailable</RunLevel>",
            r"<LogonTrigger><Enabled>true</Enabled><UserId>PC\me</UserId></LogonTrigger>",
            r"<Command>C:\Program Files\Penflow\penflow-gui.exe</Command>",
        ] {
            assert!(x.contains(needle), "missing {needle} in\n{x}");
        }
    }

    #[test]
    fn on_demand_task_has_no_trigger() {
        let x = admin_task_xml(r"C:\p.exe", "me", false);
        assert!(!x.contains("<Triggers>"));
    }

    #[test]
    fn paths_and_names_are_escaped() {
        let x = admin_task_xml(r"C:\R&D <x>\p.exe", "a&b", true);
        assert!(x.contains(r"C:\R&amp;D &lt;x&gt;\p.exe"));
        assert!(x.contains("<UserId>a&amp;b</UserId>"));
    }

    /// Register the XML with the real Task Scheduler (needs an elevated
    /// shell, e.g. in the test VM) and read back what it stored.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs elevation; registers and deletes a scheduled task"]
    fn task_scheduler_accepts_the_definition() {
        let name = format!("PenflowTaskTest{}", std::process::id());
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap(),
            std::env::var("USERNAME").unwrap()
        );
        let xml = admin_task_xml(r"C:\Windows\System32\notepad.exe", &user, true);
        let path = std::env::temp_dir().join(format!("{name}.xml"));
        let mut bytes = vec![0xFF, 0xFE];
        for u in xml.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let run = |args: &[&str]| {
            std::process::Command::new("schtasks.exe")
                .args(args)
                .output()
                .unwrap()
        };
        let created = run(&[
            "/Create",
            "/TN",
            &name,
            "/XML",
            &path.to_string_lossy(),
            "/F",
        ]);
        let stored = run(&["/Query", "/TN", &name, "/XML"]);
        let _ = run(&["/Delete", "/TN", &name, "/F"]);
        let _ = std::fs::remove_file(&path);
        assert!(
            created.status.success(),
            "create failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let stored = String::from_utf8_lossy(&stored.stdout).into_owned();
        for needle in [
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<Priority>4</Priority>",
            "<RunLevel>HighestAvailable</RunLevel>",
        ] {
            assert!(
                stored.contains(needle),
                "stored task lacks {needle}:\n{stored}"
            );
        }
    }
}

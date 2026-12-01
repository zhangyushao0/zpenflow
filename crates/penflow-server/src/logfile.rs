//! Persistent log file for release builds.
//!
//! Release builds of the GUI have no console (`windows_subsystem =
//! "windows"`), so every `eprintln!` diagnostic in the engine, session and
//! transport was silently dropped. That's why bug reports like #47 carried
//! nothing but a truncated status line.
//!
//! [`redirect_stderr`] points the process's standard-error handle at
//! `<dir>/penflow.log` (Rust's `eprintln!` looks the handle up on every
//! write), after rotating previous logs to `penflow.1.log` ...
//! `penflow.<keep>.log`. No call site changes needed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Log file name inside the log directory.
pub const LOG_NAME: &str = "penflow.log";

/// `%APPDATA%\Penflow\logs`.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Penflow").join("logs"))
}

/// Shift `penflow.log` → `penflow.1.log` → … keeping at most `keep` old
/// logs. Missing files are fine; a non-empty current log is never lost
/// unless `keep` is 0.
pub fn rotate(dir: &Path, keep: usize) -> io::Result<()> {
    let numbered = |n: usize| dir.join(format!("penflow.{n}.log"));
    if keep == 0 {
        return match fs::remove_file(dir.join(LOG_NAME)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let _ = fs::remove_file(numbered(keep));
    for n in (1..keep).rev() {
        if numbered(n).exists() {
            fs::rename(numbered(n), numbered(n + 1))?;
        }
    }
    let current = dir.join(LOG_NAME);
    if current.exists() {
        fs::rename(current, numbered(1))?;
    }
    Ok(())
}

/// Open a fresh `penflow.log` in `dir` (rotating old ones) and write a
/// header line.
pub fn open(dir: &Path, keep: usize, header: &str) -> io::Result<(File, PathBuf)> {
    fs::create_dir_all(dir)?;
    rotate(dir, keep)?;
    let path = dir.join(LOG_NAME);
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)?;
    writeln!(f, "{header}")?;
    Ok((f, path))
}

/// Send this process's stderr (and so every `eprintln!`) to a rotated log
/// file in `dir`. Returns the log path. Windows only.
#[cfg(windows)]
pub fn redirect_stderr(dir: &Path, keep: usize, header: &str) -> io::Result<PathBuf> {
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};

    let (file, path) = open(dir, keep, header)?;
    // The handle must stay open for the life of the process: give up
    // ownership instead of letting `File` close it.
    let raw = file.into_raw_handle();
    unsafe { SetStdHandle(STD_ERROR_HANDLE, HANDLE(raw)) }.map_err(io::Error::other)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("penflow-logtest-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn rotation_keeps_the_last_n_logs() {
        let d = tmpdir("rotate");
        for i in 0..7 {
            let (mut f, _) = open(&d, 3, &format!("run {i}")).unwrap();
            writeln!(f, "body {i}").unwrap();
        }
        assert!(read(&d.join(LOG_NAME)).starts_with("run 6"));
        assert!(read(&d.join("penflow.1.log")).starts_with("run 5"));
        assert!(read(&d.join("penflow.3.log")).starts_with("run 3"));
        assert!(!d.join("penflow.4.log").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_on_empty_dir_is_fine() {
        let d = tmpdir("empty");
        rotate(&d, 5).unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    /// The redirect is process-wide, so run it in a child process: the
    /// child redirects, writes with `eprintln!`, and exits; the parent
    /// reads the log.
    #[cfg(windows)]
    #[test]
    fn eprintln_lands_in_the_log_file() {
        if let Ok(dir) = std::env::var("PENFLOW_LOGTEST_CHILD") {
            let p = redirect_stderr(Path::new(&dir), 2, "header line").unwrap();
            eprintln!("hello from eprintln");
            let _ = p;
            std::process::exit(0);
        }
        let d = tmpdir("redirect");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logfile::tests::eprintln_lands_in_the_log_file",
                "--nocapture",
            ])
            .env("PENFLOW_LOGTEST_CHILD", &d)
            .status()
            .unwrap();
        assert!(status.success());
        let text = read(&d.join(LOG_NAME));
        assert!(text.starts_with("header line"), "{text:?}");
        assert!(text.contains("hello from eprintln"), "{text:?}");
        let _ = fs::remove_dir_all(&d);
    }
}

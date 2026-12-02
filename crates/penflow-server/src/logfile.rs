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
//!
//! Every line gets the local time in front (`2026-12-02 11:25:17.123`), so
//! a log can be matched with what the user saw and when: stderr goes into
//! a pipe, and a thread copies it to the file line by line.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

/// A line [`flush`] writes to stderr; the log thread counts it in
/// [`FLUSHED`] instead of writing it.
const FLUSH_MARK: &[u8] = b"\x00penflow-log-flush\n";
static FLUSHED: AtomicU64 = AtomicU64::new(0);
static FLUSH_REQUESTS: AtomicU64 = AtomicU64::new(0);
static REDIRECTED: AtomicBool = AtomicBool::new(false);

/// Copy `input` to `out` line by line, each line prefixed with `stamp()`.
/// Returns when `input` ends.
pub fn copy_stamped(
    input: impl io::Read,
    mut out: impl Write,
    stamp: impl Fn() -> String,
) -> io::Result<()> {
    use std::io::BufRead;
    let mut input = io::BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line == FLUSH_MARK {
            out.flush()?;
            FLUSHED.fetch_add(1, Ordering::AcqRel);
            continue;
        }
        out.write_all(stamp().as_bytes())?;
        out.write_all(b" ")?;
        out.write_all(&line)?;
        out.flush()?;
    }
}

/// Local time as `2026-12-02 11:25:17.123`.
#[cfg(windows)]
pub fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Wait (up to half a second) until everything written to stderr so far is
/// in the log file. Call before the process exits on purpose; a panic does
/// it through the hook [`redirect_stderr`] installs.
pub fn flush() {
    if !REDIRECTED.load(Ordering::Acquire) {
        return;
    }
    let target = FLUSH_REQUESTS.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = io::stderr().write_all(FLUSH_MARK);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while FLUSHED.load(Ordering::Acquire) < target && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Send this process's stderr (and so every `eprintln!`) to a rotated log
/// file in `dir`, each line with the local time in front. Returns the log
/// path. Windows only.
#[cfg(windows)]
pub fn redirect_stderr(dir: &Path, keep: usize, header: &str) -> io::Result<PathBuf> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
    use windows::Win32::System::Pipes::CreatePipe;

    let (file, path) = open(dir, keep, header)?;
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    unsafe { CreatePipe(&mut read, &mut write, None, 0) }.map_err(io::Error::other)?;
    // SAFETY: CreatePipe just gave us this handle; the reader owns it.
    let reader = unsafe { File::from_raw_handle(read.0 as RawHandle) };
    std::thread::Builder::new()
        .name("penflow-log".into())
        .spawn(move || {
            let _ = copy_stamped(reader, file, local_timestamp);
        })?;
    // The write end stays open for the life of the process.
    unsafe { SetStdHandle(STD_ERROR_HANDLE, write) }.map_err(io::Error::other)?;
    REDIRECTED.store(true, Ordering::Release);
    // A panic message must reach the file before the process goes away.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        flush();
    }));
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
    fn every_line_is_stamped() {
        let mut out = Vec::new();
        copy_stamped(&b"one\ntwo\npartial"[..], &mut out, || "T".into()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "T one\nT two\nT partial");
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
            flush();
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
        // "2026-12-02 11:25:17.123 hello from eprintln"
        let line = text.lines().nth(1).unwrap_or_default();
        assert_eq!(line.find(" hello"), Some(23), "{text:?}");
        let _ = fs::remove_dir_all(&d);
    }
}

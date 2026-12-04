//! ADB reverse-tunnel transport.
//!
//! The Android client opens `LocalSocket("penflow", ABSTRACT)`; ADB's reverse
//! tunnel forwards that to a TCP port on the host, which we listen on with
//! a tokio `TcpListener`. Bootstrap matches design.md §8.2:
//!
//!   1. `adb start-server` (idempotent — no-op if a daemon is already running).
//!   2. Bind a TCP listener on `127.0.0.1:0` (let the OS pick a free port).
//!   3. `adb reverse localabstract:penflow tcp:<assigned_port>`.
//!   4. `accept()` returns the first connection.
//!
//! Shutdown removes the reverse rule so subsequent runs / other tools can
//! re-bind the local-abstract name.
//!
//! HANDOFF §4.4 calls out the trap that ADB happily accepts a TCP `connect()`
//! while the Android app is still launching — the server then sits waiting
//! for `HELLO_ANDROID` that never comes. Today we punt on that (the
//! `HELLO_ANDROID` read times out and the operator restarts); design §7.3's
//! `READY_BYTE = 0xA5` probe is still TODO and lands when the Android client
//! adds support.

use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

/// `CREATE_NO_WINDOW` from `wincon.h`. We attach this flag to every
/// `adb.exe` spawn because the Tauri GUI ships with
/// `#![windows_subsystem = "windows"]` (no parent console), so any
/// console child without this flag pops a black `cmd`-like window for
/// a few hundred milliseconds. With reverse-tunnel rebinding running
/// 2× per accept-loop iteration, that produced a continuous flicker
/// — especially on machines without adb installed where every retry
/// failed and the error path looped fast.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Settings for every adb spawn: no console window on Windows, and
/// `ADB_MDNS=0`.
///
/// By default the adb server starts mDNS discovery (for wireless
/// debugging), which binds UDP on `0.0.0.0:5353`. On a fresh Windows
/// that bind makes Windows Defender Firewall ask whether to allow adb on
/// the network, the first time Penflow starts. Penflow only talks to the
/// tablet over USB through `adb reverse`, so it needs no discovery. The
/// variable is inherited by the server our `start-server` forks; a server
/// another tool already started keeps its own settings.
fn silent(cmd: &mut Command) -> &mut Command {
    cmd.env("ADB_MDNS", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Ensure any process we spawn dies when we do. Done by putting
/// ourselves in a Windows job object with `KILL_ON_JOB_CLOSE` —
/// children inherit job membership, so when our last handle to the
/// job is released on process exit, the kernel tears them down with
/// us. Targets the detached `adb fork-server` daemon, which otherwise
/// outlives Penflow and pins the USB endpoint. A pre-existing daemon
/// from Android Studio / scrcpy sits in a different job and is
/// untouched.
#[cfg(windows)]
fn mark_kill_children_on_exit() {
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    struct JobHandle(#[allow(dead_code)] HANDLE);
    // HANDLE is an opaque pointer we never dereference or mutate after
    // init; safe to share across threads.
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    static JOB: OnceLock<Option<JobHandle>> = OnceLock::new();
    JOB.get_or_init(|| unsafe {
        let job = match CreateJobObjectW(None, None) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("[adb] CreateJobObjectW failed: {e} — adb daemon will outlive Penflow");
                return None;
            }
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size,
        ) {
            eprintln!("[adb] SetInformationJobObject failed: {e}");
            return None;
        }
        if let Err(e) = AssignProcessToJobObject(job, GetCurrentProcess()) {
            // Most likely cause: parent process is already in a job that
            // doesn't allow nesting / breakaway. Windows 8+ allows nested
            // jobs, but a debugger / installer harness can still block
            // assignment. Non-fatal — we just fall back to the old
            // behavior (daemon outlives us).
            eprintln!(
                "[adb] AssignProcessToJobObject failed: {e} — adb daemon may outlive Penflow"
            );
            return None;
        }
        Some(JobHandle(job))
    });
}

#[cfg(not(windows))]
fn mark_kill_children_on_exit() {}

use async_trait::async_trait;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::{Transport, TransportStream};

/// Default `localabstract:` name. Must match
/// `PenflowClient.kt`'s `abstractName = "penflow"`.
pub const DEFAULT_ABSTRACT_NAME: &str = "penflow";

/// ADB-reverse-tunnel transport. Build with [`AdbLocalAbstractTransport::bind`].
pub struct AdbLocalAbstractTransport {
    abstract_name: String,
    /// `Mutex<Option<TcpListener>>` because `Transport::accept` takes `&self`,
    /// but `TcpListener::accept` is `&self`-callable too — so really the
    /// mutex only protects the "listener has been taken / shut down" state.
    listener: Mutex<Option<TcpListener>>,
    bound_port: u16,
    /// `adb` executable path. Lets tests / packaged installers override.
    adb_path: String,
    reverse_active: Mutex<bool>,
    /// Re-applies the rule after a device reconnects. Stopped on
    /// shutdown / drop.
    watcher: DeviceWatcher,
}

impl AdbLocalAbstractTransport {
    /// Bind a TCP listener on `127.0.0.1:0`, then run
    /// `adb reverse localabstract:<name> tcp:<port>`.
    pub async fn bind(abstract_name: impl Into<String>) -> io::Result<Self> {
        Self::bind_with_adb(abstract_name, "adb").await
    }

    /// Like [`bind`] but with a custom `adb` executable path. Used by the
    /// MSI installer to point at a bundled adb, and by tests to point at a
    /// shim.
    pub async fn bind_with_adb(
        abstract_name: impl Into<String>,
        adb_path: impl Into<String>,
    ) -> io::Result<Self> {
        let abstract_name = abstract_name.into();
        // Resolve scoop-style shims to their underlying executable. See
        // [`resolve_through_shim`] for the why; tl;dr: scoop's shimexe
        // wrapper falls back to console-mode handle inheritance when it
        // can't determine the target's subsystem, and a windows_subsystem
        // = "windows" parent (Penflow's release build) has no console
        // for it to inherit, which makes CreateProcess fail with
        // "Could not create process". Going straight to the underlying
        // adb.exe sidesteps the entire shim.
        let adb_path: String = resolve_through_shim(&adb_path.into());

        mark_kill_children_on_exit();

        // 1. Start the adb daemon (idempotent — `start-server` is a no-op
        //    if one is already running). On a fresh install the very
        //    first start-server invocation can take 10–30s while Windows
        //    Defender scans adb.exe and the daemon initializes its
        //    keyring; wrap in spawn_blocking so the tokio executor
        //    thread isn't pinned. Without this wrap, every other async
        //    task on that worker (Tauri command handlers, the event
        //    pump, etc.) stalls until daemon startup completes — and
        //    that's the most plausible explanation for the "first
        //    launch can't connect to ADB" symptom users hit immediately
        //    after MSI install.
        {
            let adb_path = adb_path.clone();
            tokio::task::spawn_blocking(move || run_adb(&adb_path, &["start-server"]))
                .await
                .map_err(|e| io::Error::other(format!("spawn_blocking join: {e}")))??;
        }

        // 2. Bind a TCP listener on a kernel-assigned port.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let bound_port = listener.local_addr()?.port();

        // 3. Set up the reverse tunnel on every ready device. A plain
        //    `adb reverse` fails with "more than one device/emulator" as
        //    soon as a phone or emulator is attached too, so each device
        //    is addressed with `-s`.
        {
            let adb_path = adb_path.clone();
            let abstract_name = abstract_name.clone();
            tokio::task::spawn_blocking(move || {
                let out = run_adb(&adb_path, &["devices"])?;
                let devices = parse_device_list(&String::from_utf8_lossy(&out.stdout));
                reverse_on_devices(&adb_path, &abstract_name, bound_port, &devices)
            })
            .await
            .map_err(|e| io::Error::other(format!("spawn_blocking join: {e}")))??;
        }

        // 4. A replugged (or reconnected) device comes back without the
        //    rule, and the tablet could never reach us again. Watch the
        //    device list and re-apply it whenever a device becomes ready.
        let watcher = DeviceWatcher::start(&adb_path, &abstract_name, bound_port);

        Ok(Self {
            abstract_name,
            listener: Mutex::new(Some(listener)),
            bound_port,
            adb_path,
            reverse_active: Mutex::new(true),
            watcher,
        })
    }

    fn stop_watcher(&self) {
        self.watcher.stop();
    }

    /// The PC-side TCP port that ADB is forwarding to.
    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    /// The `localabstract:` name on the Android side.
    pub fn abstract_name(&self) -> &str {
        &self.abstract_name
    }
}

#[async_trait]
impl Transport for AdbLocalAbstractTransport {
    async fn accept(&self) -> io::Result<TransportStream> {
        let mut g = self.listener.lock().await;
        let listener = g.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "transport already shut down")
        })?;
        let (sock, peer) = listener.accept().await?;
        // Disable Nagle so small input messages (PEN_EVENT, TIME_SYNC_REQ)
        // ship immediately. ADB's USB tunnel is already low-latency; we
        // don't want the kernel to coalesce.
        sock.set_nodelay(true).ok();

        let (read_half, write_half) = sock.into_split();
        Ok(TransportStream {
            reader: Box::new(read_half),
            writer: Box::new(write_half),
            peer_label: format!("adb:{peer}"),
        })
    }

    async fn shutdown(&self) -> io::Result<()> {
        // Drop the listener first so accept() unblocks if anything is
        // currently waiting.
        {
            let mut g = self.listener.lock().await;
            *g = None;
        }
        // Stop re-applying the rule before removing it.
        self.stop_watcher();
        // Best-effort remove the reverse rule. If adb is gone or the rule
        // isn't there any more, nothing useful to surface; log-and-ignore.
        let mut active = self.reverse_active.lock().await;
        if *active {
            // Use a short timeout so we don't hang shutdown on an unresponsive
            // adb daemon.
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking({
                    let adb_path = self.adb_path.clone();
                    let abstract_name = self.abstract_name.clone();
                    move || remove_on_all_devices(&adb_path, &abstract_name)
                }),
            )
            .await;
            *active = false;
        }
        Ok(())
    }
}

impl Drop for AdbLocalAbstractTransport {
    fn drop(&mut self) {
        self.stop_watcher();
        // Best-effort cleanup. `try_lock` because we may be in a sync drop
        // context and shouldn't deadlock if shutdown() is also racing.
        if let Ok(mut active) = self.reverse_active.try_lock() {
            if *active {
                remove_on_all_devices(&self.adb_path, &self.abstract_name);
                *active = false;
            }
        }
    }
}

/// `(serial, state)` pairs from `adb devices` output or one
/// `adb track-devices` block. States seen in practice: `device` (ready),
/// `unauthorized`, `authorizing`, `offline`, `recovery`, ...
pub(crate) fn parse_device_list(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            Some((serial.to_string(), state.to_string()))
        })
        .collect()
}

/// Read one `adb track-devices` block: four hex digits giving the length,
/// then that many bytes of `serial\tstate\n` lines. `None` at EOF.
///
/// adb on Windows writes stdout in text mode, so every `\n` arrives as
/// `\r\n` while the length counts only the `\n`. Carriage returns are
/// dropped before counting.
pub(crate) fn read_track_block(r: &mut impl Read) -> io::Result<Option<String>> {
    /// Next `n` bytes, not counting `\r`. `None` if the stream ends first.
    fn take(r: &mut impl Read, n: usize) -> io::Result<Option<Vec<u8>>> {
        let mut v = Vec::with_capacity(n);
        let mut b = [0u8; 1];
        while v.len() < n {
            if r.read(&mut b)? == 0 {
                return Ok(None);
            }
            if b[0] != b'\r' {
                v.push(b[0]);
            }
        }
        Ok(Some(v))
    }
    let Some(len) = take(r, 4)? else {
        return Ok(None);
    };
    let len = std::str::from_utf8(&len)
        .ok()
        .and_then(|s| usize::from_str_radix(s, 16).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad track-devices length"))?;
    let body = take(r, len)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "track-devices block cut short",
        )
    })?;
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}
/// Install `localabstract:<name> -> tcp:<port>` on every ready device.
/// Succeeds if at least one device got the rule; otherwise the error says
/// what state the attached devices are in.
fn reverse_on_devices(
    adb_path: &str,
    abstract_name: &str,
    port: u16,
    devices: &[(String, String)],
) -> io::Result<()> {
    let ready: Vec<&str> = devices
        .iter()
        .filter(|(_, state)| state == "device")
        .map(|(serial, _)| serial.as_str())
        .collect();
    if ready.is_empty() {
        return Err(io::Error::other(no_ready_device_message(devices)));
    }
    let mut last_err = None;
    let mut ok = 0;
    for serial in &ready {
        match reverse_on(adb_path, serial, abstract_name, port) {
            Ok(()) => ok += 1,
            Err(e) => {
                eprintln!("[adb] reverse on {serial} failed: {e}");
                last_err = Some(e);
            }
        }
    }
    match (ok, last_err) {
        (0, Some(e)) => Err(e),
        _ => Ok(()),
    }
}

fn reverse_on(adb_path: &str, serial: &str, abstract_name: &str, port: u16) -> io::Result<()> {
    let local = format!("localabstract:{abstract_name}");
    // `adb reverse` replaces an existing rule for the same name (no
    // --no-rebind), including a stale one from a Penflow that died
    // without cleaning up. No remove first: that would open a window in
    // which a connecting tablet finds no rule.
    run_adb(
        adb_path,
        &["-s", serial, "reverse", &local, &format!("tcp:{port}")],
    )?;
    Ok(())
}

fn remove_on_all_devices(adb_path: &str, abstract_name: &str) {
    let local = format!("localabstract:{abstract_name}");
    let Ok(out) = run_adb(adb_path, &["devices"]) else {
        return;
    };
    for (serial, state) in parse_device_list(&String::from_utf8_lossy(&out.stdout)) {
        if state == "device" {
            let _ = run_adb(adb_path, &["-s", &serial, "reverse", "--remove", &local]);
        }
    }
}

pub(crate) fn no_ready_device_message(devices: &[(String, String)]) -> String {
    if devices.is_empty() {
        return "no Android device found: connect the tablet by USB and enable USB debugging"
            .to_string();
    }
    let list = devices
        .iter()
        .map(|(s, st)| format!("{s} ({st})"))
        .collect::<Vec<_>>()
        .join(", ");
    if devices.iter().any(|(_, st)| st == "unauthorized") {
        format!("USB debugging not allowed yet: accept the prompt on the tablet [{list}]")
    } else {
        format!("no device ready for adb [{list}]")
    }
}

/// Run `adb track-devices` and re-apply the rule on every device that
/// becomes ready. Returns the child so the caller can stop it.
/// Watches `adb track-devices` and re-applies the reverse rule whenever a
/// device becomes ready. The adb daemon restarts (or `track-devices` dies)
/// now and then; the watcher then starts it again, so a replugged tablet can
/// always reach us for as long as the transport lives.
struct DeviceWatcher {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child: std::sync::Arc<std::sync::Mutex<Option<Child>>>,
}

/// Pause before starting `track-devices` again after it ended.
const WATCHER_RESTART: Duration = Duration::from_secs(2);

impl DeviceWatcher {
    fn start(adb_path: &str, abstract_name: &str, port: u16) -> Self {
        use std::sync::atomic::Ordering;
        let watcher = Self {
            stop: Default::default(),
            child: Default::default(),
        };
        let (stop, child) = (watcher.stop.clone(), watcher.child.clone());
        let adb_path = adb_path.to_string();
        let abstract_name = abstract_name.to_string();
        let spawned = std::thread::Builder::new()
            .name("adb-track-devices".into())
            .spawn(move || {
                let mut warned = false;
                while !stop.load(Ordering::Acquire) {
                    let mut cmd = Command::new(&adb_path);
                    cmd.arg("track-devices")
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    match silent(&mut cmd).spawn() {
                        Ok(mut c) => {
                            warned = false;
                            let stdout = c.stdout.take();
                            *child.lock().unwrap() = Some(c);
                            // Stopped while spawning: stop() found no child
                            // to kill, so end this one here.
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some(stdout) = stdout {
                                watch(&adb_path, &abstract_name, port, stdout);
                            }
                            if let Some(mut c) = child.lock().unwrap().take() {
                                let _ = c.kill();
                                let _ = c.wait();
                            }
                            if !stop.load(Ordering::Acquire) {
                                eprintln!("[adb] track-devices ended; starting it again");
                            }
                        }
                        Err(e) if !warned => {
                            eprintln!("[adb] track-devices failed to start ({e}); retrying");
                            warned = true;
                        }
                        Err(_) => {}
                    }
                    std::thread::sleep(WATCHER_RESTART);
                }
                if let Some(mut c) = child.lock().unwrap().take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            });
        if let Err(e) = spawned {
            eprintln!("[adb] no device watcher ({e}); a replugged tablet will need a restart");
        }
        watcher
    }

    fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Read device-list blocks until `track-devices` ends, re-applying the rule
/// on every device that became ready. After a restart the rule is applied
/// on every device again: a restarted adb daemon has dropped it.
fn watch(adb_path: &str, abstract_name: &str, port: u16, stdout: std::process::ChildStdout) {
    let mut ready = std::collections::HashSet::<String>::new();
    let mut stdout = io::BufReader::new(stdout);
    while let Ok(Some(block)) = read_track_block(&mut stdout) {
        let now: std::collections::HashSet<String> = parse_device_list(&block)
            .into_iter()
            .filter(|(_, state)| state == "device")
            .map(|(serial, _)| serial)
            .collect();
        // The first block lists devices bind() already set up;
        // re-applying there is harmless, and covers a device that
        // became ready in between.
        for serial in now.difference(&ready) {
            match reverse_on(adb_path, serial, abstract_name, port) {
                Ok(()) => eprintln!("[adb] {serial} ready: reverse tunnel (re)applied"),
                Err(e) => eprintln!("[adb] {serial} ready but reverse failed: {e}"),
            }
        }
        ready = now;
    }
}

/// Resolve a `Command::new(name)` style target through scoop's shim layer.
///
/// scoop installs binaries under `~/scoop/apps/<name>/current/...` and
/// puts thin trampoline `name.exe` wrappers in `~/scoop/shims/`. Each
/// trampoline reads a sibling `name.shim` text file containing the real
/// target path, then `CreateProcessW`s it. The trampoline runs a PE
/// header peek to decide GUI-vs-console handle wiring; on failure it
/// logs `"Could not determine if target is a GUI app. Assuming console."`
/// and tries to inherit the parent's console handles. A
/// `windows_subsystem = "windows"` parent (Penflow's release build)
/// has no console, the inheritance call returns invalid, and the whole
/// CreateProcess fails with `"Could not create process"`.
///
/// Workaround: when we detect a `.shim` file next to the resolved
/// path, parse the `path = "..."` line out of it and use that
/// directly. The real adb.exe doesn't need a console.
///
/// On non-Windows platforms this is a no-op pass-through.
#[cfg(windows)]
fn resolve_through_shim(cmd: &str) -> String {
    // Step 1: turn `cmd` into an absolute path on disk, by walking PATH
    // if it's a bare name. Mirrors how `Command::new(cmd).spawn()`
    // would search.
    let candidate: std::path::PathBuf = if cmd.contains('\\') || cmd.contains('/') {
        std::path::PathBuf::from(cmd)
    } else {
        let Some(path_var) = std::env::var_os("PATH") else {
            return cmd.to_string();
        };
        let mut found: Option<std::path::PathBuf> = None;
        'outer: for dir in std::env::split_paths(&path_var) {
            for ext in ["", ".exe", ".bat", ".cmd"] {
                let probe = dir.join(format!("{cmd}{ext}"));
                if probe.is_file() {
                    found = Some(probe);
                    break 'outer;
                }
            }
        }
        match found {
            Some(p) => p,
            None => return cmd.to_string(), // let Command::new error naturally
        }
    };

    // Step 2: if a sibling `.shim` exists (scoop convention), parse
    // `path = "..."` out of it and prefer that over the trampoline.
    let shim = candidate.with_extension("shim");
    if shim.is_file() {
        if let Ok(content) = std::fs::read_to_string(&shim) {
            for line in content.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("path") {
                    let after_eq = rest.trim_start().strip_prefix('=').unwrap_or("").trim();
                    let unquoted = after_eq.trim_matches('"');
                    if !unquoted.is_empty() && std::path::Path::new(unquoted).is_file() {
                        return unquoted.to_string();
                    }
                }
            }
        }
    }

    candidate.to_string_lossy().into_owned()
}

#[cfg(not(windows))]
fn resolve_through_shim(cmd: &str) -> String {
    cmd.to_string()
}

fn run_adb(adb_path: &str, args: &[&str]) -> io::Result<Output> {
    let mut cmd = Command::new(adb_path);
    cmd.args(args)
        // Penflow's GUI binary has windows_subsystem="windows" in release,
        // so the parent process has NO console — and therefore NO valid
        // stdin handle. Some shim wrappers (notably scoop's shimexe) try
        // to inherit and validate the parent's stdin and fail with
        // "Shim: Could not start the executable" when it's invalid.
        // Explicitly null stdin to give the child a well-defined handle.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = silent(&mut cmd).output().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "failed to invoke `{adb_path} {}`: {e}. Is adb on PATH?",
                args.join(" ")
            ),
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(io::Error::other(format!(
            "adb {} failed (status {:?}): stderr={stderr}; stdout={stdout}",
            args.join(" "),
            out.status.code()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod resolve_through_shim_tests {
    use super::resolve_through_shim;

    /// On non-Windows targets the function is a pass-through and the
    /// scoop-style shim parsing isn't compiled, so most of the body
    /// can't be exercised; smoke-test that the input is returned as-is.
    #[cfg(not(windows))]
    #[test]
    fn pass_through_on_unix() {
        assert_eq!(resolve_through_shim("adb"), "adb");
    }

    /// Windows: build a fake `~/scoop/shims/`-style layout in tempdir,
    /// drop a `foo.exe` trampoline + `foo.shim` config, point PATH at
    /// it, and verify resolve picks the path inside the .shim.
    #[cfg(windows)]
    #[test]
    fn parses_scoop_shim_config() {
        let tmp = std::env::temp_dir().join(format!("penflow-shim-test-{}", std::process::id()));
        let shims = tmp.join("shims");
        let real_dir = tmp.join("real");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();

        let trampoline = shims.join("foo.exe");
        let shim_cfg = shims.join("foo.shim");
        let real_target = real_dir.join("foo.exe");
        std::fs::write(&trampoline, b"trampoline-bytes").unwrap();
        std::fs::write(&real_target, b"real-bytes").unwrap();
        std::fs::write(&shim_cfg, format!("path = \"{}\"\n", real_target.display())).unwrap();

        // Save + override PATH for the duration of the test.
        let saved_path = std::env::var_os("PATH");
        std::env::set_var("PATH", shims.as_os_str());

        let resolved = resolve_through_shim("foo");
        // Restore PATH BEFORE asserting so a panic doesn't leak.
        match saved_path {
            Some(p) => std::env::set_var("PATH", p),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(resolved, real_target.to_string_lossy());
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// adb is always started without mDNS (no firewall prompt).
    #[test]
    fn adb_spawns_disable_mdns() {
        let mut cmd = Command::new("adb");
        silent(&mut cmd);
        let mdns = cmd
            .get_envs()
            .find(|(k, _)| *k == "ADB_MDNS")
            .and_then(|(_, v)| v);
        assert_eq!(mdns, Some(std::ffi::OsStr::new("0")));
    }

    #[test]
    fn parses_adb_devices_output() {
        let out = "* daemon not running; starting now at tcp:5037\n\
                   * daemon started successfully\n\
                   List of devices attached\n\
                   5il21u1003366\tdevice\n\
                   emulator-5554\toffline\n\
                   R58M\tunauthorized\n\n";
        assert_eq!(
            parse_device_list(out),
            vec![
                ("5il21u1003366".into(), "device".into()),
                ("emulator-5554".into(), "offline".into()),
                ("R58M".into(), "unauthorized".into()),
            ]
        );
    }

    #[test]
    fn reads_track_devices_blocks() {
        // Captured from a real `adb reconnect` of a MovinkPad.
        let raw = b"00165il21u1003366\toffline\n0000001a5il21u1003366\tauthorizing\n00155il21u1003366\tdevice\n";
        let mut r = &raw[..];
        let blocks: Vec<String> =
            std::iter::from_fn(|| read_track_block(&mut r).unwrap()).collect();
        assert_eq!(blocks.len(), 4);
        assert_eq!(
            parse_device_list(&blocks[0]),
            vec![("5il21u1003366".into(), "offline".into())]
        );
        assert!(
            parse_device_list(&blocks[1]).is_empty(),
            "0000 = no devices"
        );
        assert_eq!(
            parse_device_list(&blocks[3]),
            vec![("5il21u1003366".into(), "device".into())]
        );
    }

    #[test]
    fn track_blocks_survive_windows_text_mode() {
        // What adb.exe actually writes on Windows: CRLF, length counts LF.
        let raw = b"00155il21u1003366\tdevice\r\n00165il21u1003366\toffline\r\n";
        let mut r = &raw[..];
        let a = read_track_block(&mut r).unwrap().unwrap();
        let b = read_track_block(&mut r).unwrap().unwrap();
        assert_eq!(
            parse_device_list(&a),
            vec![("5il21u1003366".into(), "device".into())]
        );
        assert_eq!(
            parse_device_list(&b),
            vec![("5il21u1003366".into(), "offline".into())]
        );
        assert!(read_track_block(&mut r).unwrap().is_none());
    }

    #[test]
    fn bad_track_length_is_an_error() {
        let mut r = &b"zz12abc"[..];
        assert!(read_track_block(&mut r).is_err());
    }

    #[test]
    fn no_device_messages_say_what_to_do() {
        assert!(no_ready_device_message(&[]).contains("enable USB debugging"));
        let m = no_ready_device_message(&[("R58M".into(), "unauthorized".into())]);
        assert!(m.contains("accept the prompt"), "{m}");
        let m = no_ready_device_message(&[("x".into(), "offline".into())]);
        assert!(m.contains("x (offline)"), "{m}");
    }

    /// Ready devices and their reverse rules (plain `adb reverse --list`
    /// fails once two devices are attached).
    fn reverse_lists() -> Vec<(String, String)> {
        let out = Command::new("adb").arg("devices").output().unwrap();
        parse_device_list(&String::from_utf8_lossy(&out.stdout))
            .into_iter()
            .filter(|(_, st)| st == "device")
            .map(|(serial, _)| {
                let out = Command::new("adb")
                    .args(["-s", &serial, "reverse", "--list"])
                    .output()
                    .unwrap();
                (serial, String::from_utf8_lossy(&out.stdout).into_owned())
            })
            .collect()
    }

    fn reverse_list() -> String {
        reverse_lists().into_iter().map(|(_, l)| l).collect()
    }

    /// G4 on real devices: with two adb devices attached (e.g. the tablet
    /// over USB and over Wi-Fi via `adb tcpip` + `adb connect`), every
    /// device gets the rule.
    #[tokio::test]
    #[ignore = "needs two Android devices on adb"]
    async fn rule_is_set_on_every_device() {
        if std::env::var("PENFLOW_ADB_DEVICE_TEST").ok().as_deref() != Some("1") {
            eprintln!("skipped: set PENFLOW_ADB_DEVICE_TEST=1");
            return;
        }
        let before = reverse_lists();
        assert!(before.len() >= 2, "attach two devices first: {before:?}");
        let name = format!("penflowmulti{}", std::process::id());
        let t = AdbLocalAbstractTransport::bind(name.clone()).await.unwrap();
        for (serial, list) in reverse_lists() {
            assert!(list.contains(&name), "{serial} has no rule: {list}");
        }
        t.shutdown().await.unwrap();
        for (serial, list) in reverse_lists() {
            assert!(!list.contains(&name), "{serial} kept the rule: {list}");
        }
    }

    /// G3 on a real device: `adb reconnect` drops every reverse rule, like
    /// a replug. The transport must put its rule back on its own.
    /// Needs one tablet on USB: PENFLOW_ADB_DEVICE_TEST=1 cargo test -p
    /// penflow-transport -- --ignored --nocapture reconnect
    #[tokio::test]
    #[ignore = "needs an Android device on adb"]
    async fn rule_comes_back_after_device_reconnects() {
        if std::env::var("PENFLOW_ADB_DEVICE_TEST").ok().as_deref() != Some("1") {
            eprintln!("skipped: set PENFLOW_ADB_DEVICE_TEST=1");
            return;
        }
        let name = format!("penflowtest{}", std::process::id());
        let t = AdbLocalAbstractTransport::bind(name.clone()).await.unwrap();
        assert!(reverse_list().contains(&name), "rule missing after bind");

        // Prefer a USB device (serials without host:port).
        let lists = reverse_lists();
        let serial = lists
            .iter()
            .map(|(s, _)| s)
            .find(|s| !s.contains(':'))
            .unwrap_or(&lists[0].0);
        let serial = serial.clone();
        let list_of = |serial: &str| -> String {
            reverse_lists()
                .into_iter()
                .filter(|(s, _)| s == serial)
                .map(|(_, l)| l)
                .collect()
        };
        // A rule nobody re-applies: proves the reconnect really wiped the
        // rules (ours comes back too fast to observe the gap).
        let control = format!("{name}control");
        run_adb(
            "adb",
            &[
                "-s",
                &serial,
                "reverse",
                &format!("localabstract:{control}"),
                "tcp:9",
            ],
        )
        .unwrap();
        assert!(list_of(&serial).contains(&control));

        let out = Command::new("adb")
            .args(["-s", &serial, "reconnect"])
            .output()
            .unwrap();
        eprintln!("{}", String::from_utf8_lossy(&out.stdout).trim());
        let start = std::time::Instant::now();
        loop {
            let l = list_of(&serial);
            if !l.contains(&control) && l.contains(&name) {
                eprintln!("control rule gone, ours back after {:?}", start.elapsed());
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "30 s after reconnect: control gone = {}, ours present = {}; list: {l}",
                !l.contains(&control),
                l.contains(&name)
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        t.shutdown().await.unwrap();
        assert!(
            !reverse_list().contains(&name),
            "rule left behind after shutdown"
        );
    }
}

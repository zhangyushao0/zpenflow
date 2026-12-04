//! The media worker: capture and encode in a separate process
//! (`penflow-media.exe`) that runs on a GPU of our choosing.
//!
//! On a laptop with two GPUs a process runs on one of them, chosen when it
//! starts. Penflow's GUI asks for the dedicated GPU (the virtual display
//! and its encoder live there). Desktop duplication of the laptop panel,
//! which the integrated GPU drives, only works from a process on the
//! integrated GPU; on Windows 10 Windows.Graphics.Capture refuses it too
//! (#47). The worker is started with Windows' per-app graphics preference
//! set for its executable, so it lands on the GPU the route needs, and
//! streams encoded packets back.
//!
//! Protocol, over the worker's stdin and stdout: frames of
//! `[kind: u8][len: u32 LE][payload]`.
//! - To the worker: `START`, then `REQUEST_IDR` or `STOP` at any time.
//!   End of input means stop.
//! - From the worker: `STARTED` or `FAILED`, then `PACKET`s until it stops;
//!   `FAILED` again if the pipeline fails.
//!
//! The worker's log lines (its stderr) are copied into this process's log
//! with a `[media]` prefix.

use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::encoder::{Codec, EncodedPacket};
use crate::error::{EngineError, EngineResult};
use crate::packet_queue::PacketQueue;

/// File name of the worker executable, next to the GUI's.
pub const WORKER_EXE: &str = "penflow-media.exe";

const START: u8 = 1;
const REQUEST_IDR: u8 = 2;
const STOP: u8 = 3;

const STARTED: u8 = 1;
const PACKET: u8 = 2;
const FAILED: u8 = 3;

/// How long the worker may take to start its engine: it tries its own
/// routes, each with up to a few seconds to deliver a frame.
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// Which GPU Windows starts the worker on, as in Settings > Display >
/// Graphics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuPreference {
    /// The integrated GPU of a two-GPU laptop.
    PowerSaving,
    /// The dedicated GPU.
    HighPerformance,
}

impl GpuPreference {
    fn registry_value(self) -> &'static str {
        match self {
            Self::PowerSaving => "GpuPreference=1;",
            Self::HighPerformance => "GpuPreference=2;",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::PowerSaving => Self::HighPerformance,
            Self::HighPerformance => Self::PowerSaving,
        }
    }
}

impl std::fmt::Display for GpuPreference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PowerSaving => "power saving",
            Self::HighPerformance => "high performance",
        })
    }
}

/// What the worker should capture.
#[derive(Clone, Debug, PartialEq)]
pub struct StartRequest {
    /// GDI name of the display, e.g. `\\.\DISPLAY1`.
    pub display: String,
    pub codecs: Vec<Codec>,
    pub bitrate_bps: u32,
    pub fps: u32,
    /// Time since the session's PTS epoch when the request was sent. The
    /// worker sets its epoch that far in the past, so packet timestamps
    /// share the session's clock.
    pub since_epoch: Duration,
}

/// What the worker reports once its engine runs.
#[derive(Clone, Debug, PartialEq)]
pub struct Started {
    pub frame_size: (u32, u32),
    pub rotation_degrees: u32,
    pub codec: Codec,
    /// The route the worker uses, as `Engine::route` reports it.
    pub route: String,
}

/// The worker executable: `PENFLOW_MEDIA_EXE`, or next to this process's.
pub fn worker_exe() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PENFLOW_MEDIA_EXE") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join(WORKER_EXE);
    // Tests and examples run from target/<profile>/deps or /examples.
    let alt = exe.parent()?.parent()?.join(WORKER_EXE);
    [candidate, alt].into_iter().find(|p| p.is_file())
}

/// Set Windows' graphics preference for `exe` (per user, no elevation).
/// Windows reads it when the process starts.
fn set_gpu_preference(exe: &Path, pref: GpuPreference) -> EngineResult<()> {
    use windows::core::{w, HSTRING};
    use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    let value: Vec<u16> = pref
        .registry_value()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let name = HSTRING::from(exe.as_os_str());
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\DirectX\\UserGpuPreferences"),
            &name,
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            (value.len() * 2) as u32,
        )
    }
    .ok()
    .map_err(|source| EngineError::Api {
        op: "RegSetKeyValueW (UserGpuPreferences)",
        source,
    })
}

// ----- framing ---------------------------------------------------------

fn write_msg(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    w.write_all(&[kind])?;
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

/// `None` at a clean end of input.
fn read_msg(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut kind = [0u8; 1];
    match r.read_exact(&mut kind) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 64 << 20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too long",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((kind[0], payload)))
}

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.0.len() < n {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short message"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn codec_byte(c: Codec) -> u8 {
    match c {
        Codec::H264 => 0,
        Codec::Hevc => 1,
    }
}

fn codec_of(b: u8) -> io::Result<Codec> {
    match b {
        0 => Ok(Codec::H264),
        1 => Ok(Codec::Hevc),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unknown codec")),
    }
}

impl StartRequest {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        put_str(&mut b, &self.display);
        b.push(self.codecs.len() as u8);
        b.extend(self.codecs.iter().map(|&c| codec_byte(c)));
        b.extend_from_slice(&self.bitrate_bps.to_le_bytes());
        b.extend_from_slice(&self.fps.to_le_bytes());
        b.extend_from_slice(&(self.since_epoch.as_nanos() as u64).to_le_bytes());
        b
    }

    fn decode(p: &[u8]) -> io::Result<Self> {
        let mut c = Cursor(p);
        let display = c.str()?;
        let n = c.u8()?;
        let codecs = (0..n)
            .map(|_| c.u8().and_then(codec_of))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            display,
            codecs,
            bitrate_bps: c.u32()?,
            fps: c.u32()?,
            since_epoch: Duration::from_nanos(c.u64()?),
        })
    }
}

impl Started {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&self.frame_size.0.to_le_bytes());
        b.extend_from_slice(&self.frame_size.1.to_le_bytes());
        b.extend_from_slice(&self.rotation_degrees.to_le_bytes());
        b.push(codec_byte(self.codec));
        put_str(&mut b, &self.route);
        b
    }

    fn decode(p: &[u8]) -> io::Result<Self> {
        let mut c = Cursor(p);
        Ok(Self {
            frame_size: (c.u32()?, c.u32()?),
            rotation_degrees: c.u32()?,
            codec: codec_of(c.u8()?)?,
            route: c.str()?,
        })
    }
}

fn encode_packet(p: &EncodedPacket) -> Vec<u8> {
    let mut b = Vec::with_capacity(p.bytes.len() + 13);
    b.extend_from_slice(&p.pts_ns.to_le_bytes());
    b.push(p.is_keyframe as u8 | (p.encode_us.is_some() as u8) << 1);
    b.extend_from_slice(&p.encode_us.unwrap_or(0).to_le_bytes());
    b.extend_from_slice(&p.bytes);
    b
}

fn decode_packet(mut p: Vec<u8>) -> io::Result<EncodedPacket> {
    let mut c = Cursor(&p);
    let pts_ns = c.u64()? as i64;
    let flags = c.u8()?;
    let encode_us = c.u32()?;
    p.drain(..13);
    Ok(EncodedPacket {
        bytes: p,
        pts_ns,
        is_keyframe: flags & 1 != 0,
        encode_us: (flags & 2 != 0).then_some(encode_us),
    })
}

// ----- the GUI side ------------------------------------------------------

/// A running worker, seen from the process that started it.
pub struct WorkerEngine {
    child: Child,
    stdin: Mutex<Option<ChildStdin>>,
    queue: Arc<PacketQueue<EncodedPacket>>,
    failure: Arc<Mutex<Option<String>>>,
    reader: Option<JoinHandle<()>>,
}

impl WorkerEngine {
    /// Start the worker on the GPU `pref` asks for and wait until its
    /// engine runs.
    pub fn spawn(
        exe: &Path,
        pref: GpuPreference,
        request: &StartRequest,
        queue_capacity: usize,
    ) -> EngineResult<(Self, Started)> {
        set_gpu_preference(exe, pref)?;
        let mut cmd = Command::new(exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| EngineError::Worker(format!("starting {}: {e}", exe.display())))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        // Ends when the worker exits.
        let _ = thread::Builder::new()
            .name("penflow-media-log".into())
            .spawn(move || {
                use std::io::BufRead;
                for line in io::BufReader::new(stderr).lines().map_while(Result::ok) {
                    eprintln!("[media] {line}");
                }
            });
        let fail = |child: &mut Child, why: String| {
            let _ = child.kill();
            let _ = child.wait();
            EngineError::Worker(why)
        };
        if let Err(e) = write_msg(&mut stdin, START, &request.encode()) {
            return Err(fail(&mut child, format!("sending START: {e}")));
        }

        let queue = PacketQueue::new(queue_capacity);
        let failure = Arc::new(Mutex::new(None));
        let (started_tx, started_rx) = mpsc::channel();
        let reader = {
            let queue = Arc::clone(&queue);
            let failure = Arc::clone(&failure);
            thread::Builder::new()
                .name("penflow-media-reader".into())
                .spawn(move || read_worker(&mut stdout, started_tx, &queue, &failure))
                .map_err(|e| EngineError::Worker(format!("reader thread: {e}")))?
        };
        let started = match started_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(s)) => s,
            Ok(Err(why)) => return Err(fail(&mut child, why)),
            Err(_) => {
                return Err(fail(
                    &mut child,
                    format!("no answer within {START_TIMEOUT:?}"),
                ))
            }
        };
        Ok((
            Self {
                child,
                stdin: Mutex::new(Some(stdin)),
                queue,
                failure,
                reader: Some(reader),
            },
            started,
        ))
    }

    pub fn packet_queue(&self) -> Arc<PacketQueue<EncodedPacket>> {
        Arc::clone(&self.queue)
    }

    pub fn request_idr(&self) {
        if let Some(stdin) = self.stdin.lock().unwrap().as_mut() {
            let _ = write_msg(stdin, REQUEST_IDR, &[]);
        }
    }

    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    /// Ask the worker to stop, then wait for it (killing it after 3 s).
    pub fn stop(mut self) {
        self.shut_down();
    }

    fn shut_down(&mut self) {
        if let Some(mut stdin) = self.stdin.lock().unwrap().take() {
            let _ = write_msg(&mut stdin, STOP, &[]);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => {
                    eprintln!("[media] the worker didn't stop in time; ending it");
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        self.queue.close();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

impl Drop for WorkerEngine {
    fn drop(&mut self) {
        if self.reader.is_some() {
            self.shut_down();
        }
    }
}

fn read_worker(
    stdout: &mut impl Read,
    started: mpsc::Sender<Result<Started, String>>,
    queue: &PacketQueue<EncodedPacket>,
    failure: &Mutex<Option<String>>,
) {
    let mut started = Some(started);
    let why = loop {
        match read_msg(stdout) {
            Ok(Some((STARTED, p))) => match (Started::decode(&p), started.take()) {
                (Ok(s), Some(tx)) => {
                    let _ = tx.send(Ok(s));
                }
                (Err(e), _) => break format!("bad STARTED message: {e}"),
                (Ok(_), None) => {}
            },
            Ok(Some((PACKET, p))) => match decode_packet(p) {
                Ok(pkt) => {
                    queue.push(pkt);
                }
                Err(e) => break format!("bad PACKET message: {e}"),
            },
            Ok(Some((FAILED, p))) => break String::from_utf8_lossy(&p).into_owned(),
            Ok(Some((kind, _))) => break format!("unknown message {kind}"),
            Ok(None) => break "the media worker exited".to_string(),
            Err(e) => break format!("reading from the media worker: {e}"),
        }
    };
    match started.take() {
        Some(tx) => {
            let _ = tx.send(Err(why));
        }
        None => {
            failure.lock().unwrap().get_or_insert(why);
        }
    }
    queue.close();
}

// ----- the worker side ---------------------------------------------------

/// The worker process's main: run one engine as the parent asks, until it
/// says stop or goes away. Returns the process exit code.
pub fn run_worker() -> i32 {
    let mut out = BufWriter::new(io::stdout().lock());
    let request = match read_msg(&mut io::stdin().lock()) {
        Ok(Some((START, p))) => match StartRequest::decode(&p) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("bad START message: {e}");
                return 2;
            }
        },
        _ => return 2,
    };
    eprintln!("started for {}", request.display);
    let fail = |out: &mut BufWriter<_>, why: String| {
        eprintln!("{why}");
        let _ = write_msg(out, FAILED, why.as_bytes());
        1
    };

    let monitor = match crate::Engine::list_monitors() {
        Ok(m) => m
            .into_iter()
            .find(|m| m.device_name == request.display && m.attached_to_desktop),
        Err(e) => return fail(&mut out, format!("listing displays: {e}")),
    };
    let Some(monitor) = monitor else {
        return fail(&mut out, format!("{} is not attached", request.display));
    };
    let epoch = Instant::now()
        .checked_sub(request.since_epoch)
        .unwrap_or_else(Instant::now);
    let engine = match crate::Engine::builder(monitor)
        .codecs(request.codecs.clone())
        .bitrate_bps(request.bitrate_bps)
        .fps(request.fps)
        .pts_epoch(epoch)
        .in_process_only()
        .start()
    {
        Ok(e) => e,
        Err(e) => return fail(&mut out, e.to_string()),
    };
    let started = Started {
        frame_size: engine.frame_size(),
        rotation_degrees: engine.frame_rotation_degrees(),
        codec: engine.codec(),
        route: engine.route().to_string(),
    };
    if write_msg(&mut out, STARTED, &started.encode()).is_err() {
        return 1;
    }

    // Control messages arrive on their own thread; the main loop sends.
    let idr = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (idr, stop) = (Arc::clone(&idr), Arc::clone(&stop));
        thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                match read_msg(&mut stdin) {
                    Ok(Some((REQUEST_IDR, _))) => idr.store(true, Ordering::Release),
                    Ok(Some((STOP, _))) | Ok(None) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            stop.store(true, Ordering::Release);
        });
    }

    let queue = engine.packet_queue();
    let code = loop {
        if stop.load(Ordering::Acquire) {
            break 0;
        }
        if idr.swap(false, Ordering::AcqRel) {
            engine.request_idr();
        }
        match queue.pop_timeout(Duration::from_millis(20)) {
            Some(pkt) => {
                if write_msg(&mut out, PACKET, &encode_packet(&pkt)).is_err() {
                    // The parent is gone.
                    break 0;
                }
            }
            None => {
                if let Some(why) = engine.failure() {
                    break fail(&mut out, why);
                }
            }
        }
    };
    let _ = engine.stop();
    eprintln!("stopped");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip() {
        let req = StartRequest {
            display: "\\\\.\\DISPLAY3".into(),
            codecs: vec![Codec::Hevc, Codec::H264],
            bitrate_bps: 30_000_000,
            fps: 120,
            since_epoch: Duration::from_millis(1234),
        };
        assert_eq!(StartRequest::decode(&req.encode()).unwrap(), req);

        let st = Started {
            frame_size: (2880, 1800),
            rotation_degrees: 90,
            codec: Codec::H264,
            route: "desktop duplication on Intel(R) HD Graphics 530, H264".into(),
        };
        assert_eq!(Started::decode(&st.encode()).unwrap(), st);

        let pkt = EncodedPacket {
            bytes: vec![0, 0, 0, 1, 0x40, 1],
            pts_ns: 987_654_321,
            is_keyframe: true,
            encode_us: Some(3100),
        };
        let back = decode_packet(encode_packet(&pkt)).unwrap();
        assert_eq!(
            (back.bytes, back.pts_ns, back.is_keyframe, back.encode_us),
            (pkt.bytes, pkt.pts_ns, true, Some(3100))
        );
    }

    #[test]
    fn framing_round_trips_and_ends_cleanly() {
        let mut buf = Vec::new();
        write_msg(&mut buf, PACKET, b"abc").unwrap();
        write_msg(&mut buf, STOP, b"").unwrap();
        let mut r = &buf[..];
        assert_eq!(read_msg(&mut r).unwrap(), Some((PACKET, b"abc".to_vec())));
        assert_eq!(read_msg(&mut r).unwrap(), Some((STOP, vec![])));
        assert_eq!(read_msg(&mut r).unwrap(), None);
    }
}

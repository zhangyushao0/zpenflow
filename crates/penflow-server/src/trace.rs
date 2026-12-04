//! Input trace recording.
//!
//! When enabled, every frame the Android client sends during a session is
//! appended to a JSON-lines file, together with the geometry needed to
//! reproduce the PC-side coordinate mapping. `penflow-sim replay` feeds such
//! a file back through the exact same input pipeline, offline or against a
//! live session, so a user-reported input bug can be reproduced without the
//! user's hardware.
//!
//! Format (one JSON object per line):
//!
//! ```text
//! {"penflow_trace":1,"tablet":[1800,2880],"target":[2560,0,2880,1800,0],"vscreen":[0,0,5440,1800],"client":2}
//! {"t_us":1234,"id":130,"hex":"00..."}
//! ```
//!
//! `target` is the monitor the tablet maps onto (`x, y, w, h, rotation_deg`)
//! and `vscreen` the virtual-screen rect (`x, y, w, h`). `client` is the
//! client's `HELLO_ANDROID.protocol_version`, which decides how pen leaves
//! are handled (traces from before it was recorded have none). `id` is the wire
//! message id, `hex` the raw payload.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

/// Geometry captured at session start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceHeader {
    /// Tablet panel size from `HELLO_ANDROID`.
    pub tablet: (u16, u16),
    /// `(x, y, w, h, rotation_deg)` of the target monitor in desktop pixels.
    pub target: (i32, i32, u32, u32, u32),
    /// `(x, y, w, h)` of the virtual screen.
    pub vscreen: (i32, i32, u32, u32),
    /// The client's `HELLO_ANDROID.protocol_version`; `None` in traces
    /// recorded before it was written.
    pub client_protocol: Option<u8>,
}

fn create_unique(path: &Path) -> io::Result<File> {
    let open = |p: &Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
    };
    match open(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        other => return other,
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("trace");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("jsonl");
    for n in 2..10_000 {
        let candidate = path.with_file_name(format!("{stem}-{n}.{ext}"));
        match open(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => return other,
        }
    }
    Err(io::Error::other("too many existing trace files"))
}

/// Append-only trace writer. Each line is flushed so a crash keeps the
/// trace up to the last frame.
pub struct TraceWriter {
    out: BufWriter<File>,
    start: Instant,
}

impl TraceWriter {
    /// Create a new trace at `path`, or at `<stem>-2.<ext>`, `<stem>-3.<ext>`
    /// … if it already exists (a reconnect must not overwrite the session
    /// that reproduced the bug), and write the header line.
    pub fn create(path: &Path, header: TraceHeader) -> io::Result<Self> {
        let mut out = BufWriter::new(create_unique(path)?);
        let h = header;
        writeln!(
            out,
            "{{\"penflow_trace\":1,\"tablet\":[{},{}],\"target\":[{},{},{},{},{}],\"vscreen\":[{},{},{},{}],\"client\":{}}}",
            h.tablet.0,
            h.tablet.1,
            h.target.0,
            h.target.1,
            h.target.2,
            h.target.3,
            h.target.4,
            h.vscreen.0,
            h.vscreen.1,
            h.vscreen.2,
            h.vscreen.3,
            h.client_protocol.unwrap_or(0),
        )?;
        out.flush()?;
        Ok(Self {
            out,
            start: Instant::now(),
        })
    }

    /// Record one inbound frame. Errors are reported once by the caller and
    /// otherwise ignored; tracing must never break a session.
    pub fn record(&mut self, msg_id: u8, payload: &[u8]) -> io::Result<()> {
        let t_us = self.start.elapsed().as_micros();
        let mut hex = String::with_capacity(payload.len() * 2);
        for b in payload {
            hex.push_str(&format!("{b:02x}"));
        }
        writeln!(
            self.out,
            "{{\"t_us\":{t_us},\"id\":{msg_id},\"hex\":\"{hex}\"}}"
        )?;
        self.out.flush()
    }
}

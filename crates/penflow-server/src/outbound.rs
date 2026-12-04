//! The one task that writes to the tablet.
//!
//! Everything the PC sends goes through here, so nothing else waits on the
//! socket: the read loop queues a time-sync reply and goes straight back to
//! injecting pen input. Control messages (handshake, time sync, telemetry,
//! goodbye) are always written before video. Video waits in a slot of one
//! frame; while the socket is slow, the engine's packet queue drops frames
//! and the frame pump resyncs on a keyframe.
//!
//! Every write has a deadline, so a tablet that stops reading ends the
//! session instead of hanging it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use penflow_protocol::{encode_frame, TimeSyncResp, MSG_PC_GOODBYE, MSG_TIME_SYNC_RESP};

use crate::session::SessionError;

/// Longest one message may take to write.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

enum Control {
    Message(u8, Vec<u8>),
    /// `t3` is stamped right before the reply is written.
    TimeSync {
        android_t1_ns: i64,
        pc_t2_ns: i64,
    },
    Goodbye,
}

/// Handle to the writer task. Cheap to clone; the task ends after a
/// goodbye, after a failed write, or when every handle is gone.
#[derive(Clone)]
pub struct Outbound {
    control: mpsc::UnboundedSender<Control>,
    video: mpsc::Sender<Vec<u8>>,
    closed: watch::Receiver<bool>,
    error: Arc<Mutex<Option<SessionError>>>,
}

impl Outbound {
    /// Start the writer task on `writer`. Time-sync replies are stamped
    /// against `session_start`.
    pub fn spawn(
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        session_start: Instant,
    ) -> (Self, JoinHandle<()>) {
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (video_tx, video_rx) = mpsc::channel(1);
        let (closed_tx, closed_rx) = watch::channel(false);
        let error = Arc::new(Mutex::new(None));
        let err = Arc::clone(&error);
        let task = tokio::spawn(async move {
            if let Err(e) = write_loop(writer, control_rx, video_rx, session_start).await {
                eprintln!("[outbound] {e}");
                *err.lock().unwrap() = Some(e);
            }
            let _ = closed_tx.send(true);
        });
        let out = Self {
            control: control_tx,
            video: video_tx,
            closed: closed_rx,
            error,
        };
        (out, task)
    }

    /// Queue a control message. Dropped if the writer has ended.
    pub fn send(&self, msg_id: u8, payload: Vec<u8>) {
        let _ = self.control.send(Control::Message(msg_id, payload));
    }

    /// Queue the reply to a time-sync request received at `pc_t2_ns`.
    pub fn time_sync(&self, android_t1_ns: i64, pc_t2_ns: i64) {
        let _ = self.control.send(Control::TimeSync {
            android_t1_ns,
            pc_t2_ns,
        });
    }

    /// Write `PC_GOODBYE` after the control messages already queued, then
    /// end the writer. Later goodbyes do nothing.
    pub fn goodbye(&self) {
        let _ = self.control.send(Control::Goodbye);
    }

    /// Queue an encoded `VIDEO_FRAME` message (header included). Waits while
    /// the previous frame is still waiting. `false` once the writer ended.
    pub async fn video(&self, framed: Vec<u8>) -> bool {
        self.video.send(framed).await.is_ok()
    }

    /// [`Self::video`] for a blocking thread (the frame pump).
    pub fn video_blocking(&self, framed: Vec<u8>) -> bool {
        self.video.blocking_send(framed).is_ok()
    }

    /// Resolves when the writer has ended.
    pub async fn closed(&self) {
        let mut rx = self.closed.clone();
        let _ = rx.wait_for(|closed| *closed).await;
    }

    /// Why the writer ended, if a write failed. Taken once.
    pub fn take_error(&self) -> Option<SessionError> {
        self.error.lock().unwrap().take()
    }
}

async fn write_loop(
    mut w: Box<dyn AsyncWrite + Send + Unpin>,
    mut control: mpsc::UnboundedReceiver<Control>,
    mut video: mpsc::Receiver<Vec<u8>>,
    session_start: Instant,
) -> Result<(), SessionError> {
    loop {
        let bytes = tokio::select! {
            biased;
            c = control.recv() => match c {
                Some(Control::Message(id, payload)) => encode_frame(id, &payload),
                Some(Control::TimeSync { android_t1_ns, pc_t2_ns }) => {
                    let resp = TimeSyncResp {
                        android_t1_ns,
                        pc_t2_ns,
                        pc_t3_ns: session_start.elapsed().as_nanos() as i64,
                    };
                    encode_frame(MSG_TIME_SYNC_RESP, &resp.encode())
                }
                Some(Control::Goodbye) => {
                    return write(&mut w, &encode_frame(MSG_PC_GOODBYE, &[])).await;
                }
                None => return Ok(()),
            },
            Some(frame) = video.recv() => frame,
        };
        write(&mut w, &bytes).await?;
    }
}

async fn write(w: &mut (dyn AsyncWrite + Send + Unpin), bytes: &[u8]) -> Result<(), SessionError> {
    let attempt = async {
        w.write_all(bytes).await?;
        w.flush().await
    };
    match tokio::time::timeout(WRITE_TIMEOUT, attempt).await {
        Ok(r) => r.map_err(SessionError::Io),
        Err(_) => Err(SessionError::WriteTimeout(WRITE_TIMEOUT)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use penflow_protocol::read_frame;

    /// Everything queued before the goodbye is written, and the goodbye
    /// comes last even though control messages overtake video.
    #[tokio::test]
    async fn goodbye_comes_last_and_nothing_queued_is_lost() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (out, task) = Outbound::spawn(Box::new(client), Instant::now());
        assert!(out.video(encode_frame(0x10, b"video")).await);
        out.send(0x20, b"control".to_vec());
        out.goodbye();
        drop(out);
        task.await.unwrap();
        let mut ids = Vec::new();
        while let Ok((id, _)) = read_frame(&mut server).await {
            ids.push(id);
        }
        assert_eq!(ids.last(), Some(&MSG_PC_GOODBYE));
        assert!(ids.contains(&0x20));
    }

    /// A tablet that stops reading ends the writer within the deadline.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_socket_ends_the_writer() {
        let (client, _server) = tokio::io::duplex(16);
        let (out, task) = Outbound::spawn(Box::new(client), Instant::now());
        out.send(0x20, vec![0; 1024]);
        tokio::time::timeout(WRITE_TIMEOUT * 2, out.closed())
            .await
            .expect("writer still waiting on a full socket");
        assert!(matches!(
            out.take_error(),
            Some(SessionError::WriteTimeout(_))
        ));
        task.await.unwrap();
    }
}

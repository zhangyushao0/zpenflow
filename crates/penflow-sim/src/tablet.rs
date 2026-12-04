//! Scripted fake Android client.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use penflow_protocol::{
    read_frame, write_frame, HelloAndroid, PenEvent, TouchContact, TouchEvent, MSG_ANDROID_GOODBYE,
    MSG_HELLO_ANDROID, MSG_PEN_EVENT, MSG_TOUCH_EVENT,
};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// Wire pen phases (Android `PenInputCapture.kt`).
pub mod phase {
    use penflow_protocol::PenEvent;
    pub const HOVER: u8 = PenEvent::HOVER;
    pub const DOWN: u8 = PenEvent::DOWN;
    pub const MOVE: u8 = PenEvent::MOVE;
    pub const UP: u8 = PenEvent::UP;
    pub const LEAVE: u8 = PenEvent::LEAVE;
}

/// A MovinkPad Pro 14 handshake (landscape 2880x1800, 3 barrel buttons)
/// from a current client (`CLIENT_PROTOCOL_REAL_LEAVE`).
pub fn movink_hello() -> HelloAndroid {
    movink_hello_version(penflow_protocol::CLIENT_PROTOCOL_REAL_LEAVE)
}

/// Same, announcing an explicit client protocol version (0 = the released
/// Android client that sends `leave` before every touch-down).
pub fn movink_hello_version(protocol_version: u8) -> HelloAndroid {
    HelloAndroid {
        protocol_version,
        display_width: 2880,
        display_height: 1800,
        pen_max_pressure: 8192,
        pen_tilt_min_deg: -60,
        pen_tilt_max_deg: 60,
        pen_buttons_count: 3,
        codec_caps: 0b11,
    }
}

/// Fake tablet connected to a session.
pub struct FakeTablet {
    writer: OwnedWriteHalf,
    received: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
    t0: Instant,
}

impl FakeTablet {
    /// Connect and send `HELLO_ANDROID`. Everything the PC sends back is
    /// drained by a background task (so video never back-pressures the
    /// session); [`Self::received`] lists the message ids seen.
    pub async fn connect(addr: SocketAddr, hello: HelloAndroid) -> io::Result<Self> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        let (mut r, mut w) = stream.into_split();
        write_frame(&mut w, MSG_HELLO_ANDROID, &hello.encode())
            .await
            .map_err(io::Error::other)?;
        w.flush().await?;
        let received = Arc::new(Mutex::new(Vec::new()));
        let rx = received.clone();
        let reader = tokio::spawn(async move {
            while let Ok((id, _payload)) = read_frame(&mut r).await {
                rx.lock().unwrap().push(id);
            }
        });
        Ok(Self {
            writer: w,
            received,
            reader,
            t0: Instant::now(),
        })
    }

    /// Message ids received from the PC so far.
    pub fn received(&self) -> Vec<u8> {
        self.received.lock().unwrap().clone()
    }

    /// Wait until the PC has sent `msg_id`.
    pub async fn wait_for(&self, msg_id: u8, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.received.lock().unwrap().contains(&msg_id) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    /// Send one raw frame.
    pub async fn send(&mut self, msg_id: u8, payload: &[u8]) -> io::Result<()> {
        write_frame(&mut self.writer, msg_id, payload)
            .await
            .map_err(io::Error::other)?;
        self.writer.flush().await
    }

    /// Send a pen event (`x`/`y` normalized to the tablet panel).
    #[allow(clippy::too_many_arguments)]
    pub async fn pen(
        &mut self,
        phase: u8,
        x: f32,
        y: f32,
        pressure: f32,
        buttons: u8,
        tool: u8,
        tilt: (f32, f32),
    ) -> io::Result<()> {
        let ev = PenEvent {
            ts_ns: self.t0.elapsed().as_nanos() as i64,
            phase,
            x_norm: x,
            y_norm: y,
            pressure,
            tilt_x: tilt.0,
            tilt_y: tilt.1,
            buttons,
            tool,
        };
        self.send(MSG_PEN_EVENT, &ev.encode()).await
    }

    /// Send a touch snapshot of `(pointer_id, x, y)` contacts currently down.
    pub async fn touch(&mut self, contacts: &[(u8, f32, f32)]) -> io::Result<()> {
        let ev = TouchEvent {
            ts_ns: self.t0.elapsed().as_nanos() as i64,
            contacts: contacts
                .iter()
                .map(|&(pointer_id, x_norm, y_norm)| TouchContact {
                    pointer_id,
                    x_norm,
                    y_norm,
                    pressure: 1.0,
                })
                .collect(),
        };
        self.send(MSG_TOUCH_EVENT, &ev.encode()).await
    }

    /// Polite disconnect.
    pub async fn goodbye(mut self) -> io::Result<()> {
        self.send(MSG_ANDROID_GOODBYE, &[]).await?;
        self.writer.shutdown().await?;
        self.reader.abort();
        Ok(())
    }

    /// Abrupt disconnect (USB unplugged / tablet slept): close the socket
    /// without a goodbye.
    pub async fn drop_connection(mut self) {
        let _ = self.writer.shutdown().await;
        self.reader.abort();
    }
}

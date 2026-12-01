//! Plain loopback TCP transport.
//!
//! Same byte stream as the ADB path minus the `adb reverse` tunnel: the
//! client connects straight to `127.0.0.1:<port>`. Used by the headless
//! test harness (`penflow-sim`'s fake tablet) and for replaying recorded
//! input traces against a live session, e.g. inside the test VM.

use std::io;
use std::net::SocketAddr;

use async_trait::async_trait;
use tokio::net::TcpListener;

use crate::{Transport, TransportStream};

/// Loopback TCP listener; one client per `accept`.
pub struct TcpTransport {
    listener: TcpListener,
}

impl TcpTransport {
    /// Bind `addr` (use port 0 for an ephemeral port).
    pub async fn bind(addr: &str) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
        })
    }

    /// The address actually bound.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

#[async_trait]
impl Transport for TcpTransport {
    async fn accept(&self) -> io::Result<TransportStream> {
        let (stream, peer) = self.listener.accept().await?;
        stream.set_nodelay(true)?;
        let (r, w) = stream.into_split();
        Ok(TransportStream {
            reader: Box::new(r),
            writer: Box::new(w),
            peer_label: format!("tcp:{peer}"),
        })
    }

    async fn shutdown(&self) -> io::Result<()> {
        Ok(())
    }
}

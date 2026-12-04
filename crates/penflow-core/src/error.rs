//! Engine-wide error type.
//!
//! Most errors fan in from `windows::core::Error` (the underlying Windows /
//! D3D11 / DXGI / MF HRESULT). The variants below capture the smaller set of
//! engine-level conditions where the caller actually has a different recovery
//! action than "log the HRESULT and bail".

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    /// Pass-through for any Windows API failure that doesn't need
    /// engine-specific handling. Holds the original HRESULT + message.
    /// Prefer [`EngineError::Api`] (via [`ApiContext::api`]) where the
    /// failing call is known: bug reports then say which call failed.
    #[error("Windows API call failed: {} (HRESULT 0x{:08X})", .0.message(), .0.code().0)]
    Win32(#[from] windows::core::Error),

    /// A named Windows API call failed.
    #[error("{op} failed: {} (HRESULT 0x{:08X})", .source.message(), .source.code().0)]
    Api {
        op: &'static str,
        #[source]
        source: windows::core::Error,
    },

    /// `IDXGIFactory6::EnumAdapterByGpuPreference` (or similar) returned no
    /// adapter. Should never happen on a real Windows install — typically
    /// surfaces if the process is running headless under WACK / WinPE.
    #[error("no DXGI adapter matched the requested preference")]
    NoAdapter,

    /// The picked adapter has no display outputs of its own. Modern NVIDIA
    /// drivers expose multiple logical adapters per physical GPU; only one
    /// of them carries the desktop outputs (gate-2 finding, HANDOFF §4.4b).
    /// The engine must pick a different adapter or fail loudly.
    #[error("adapter '{name}' (LUID 0x{luid:016x}) has no display outputs")]
    AdapterHasNoOutputs { name: String, luid: i64 },

    /// User picked an output that lives on an adapter different from the one
    /// the D3D11 device was created on. `IDXGIOutputDuplication` rejects that
    /// configuration. Cross-adapter capture is out of scope for v1.0
    /// (design §6.1).
    #[error(
        "selected output (adapter LUID 0x{output_luid:016x}) is not on the engine's D3D11 device \
         (adapter LUID 0x{device_luid:016x}); cross-adapter capture is not supported"
    )]
    AdapterMismatch { output_luid: i64, device_luid: i64 },

    /// `IDXGIOutputDuplication::AcquireNextFrame` returned `DXGI_ERROR_ACCESS_LOST`
    /// or `DXGI_ERROR_ACCESS_DENIED`. The capturer should reinit transparently;
    /// this variant exists for cases where reinit also fails.
    #[error("DXGI Output Duplication access lost; reinit failed too")]
    AccessLostUnrecoverable,

    /// No route (capture method, GPU, codec) delivered an encoded frame.
    /// `tried` lists each route with why it failed.
    #[error("no way to capture and encode {display} worked: {tried}")]
    NoRoute { display: String, tried: String },

    /// The capture/encode thread stopped before its first packet.
    #[error("the capture/encode thread stopped: {0}")]
    PipelineStopped(String),

    /// The media worker process failed (`crate::worker`).
    #[error("media worker: {0}")]
    Worker(String),

    /// The capture/encode thread panicked.
    #[error("the capture/encode thread panicked: {0}")]
    Panicked(String),

    /// The capture/encode thread delivered no packet in time.
    #[error("no encoded frame within {0:?}")]
    NoFirstPacket(Duration),

    /// The captured display changed under a running capture: resolution,
    /// rotation, or it was unplugged. The encoder is sized for the old
    /// mode, so the session has to start over to pick up the new one.
    #[error("the display changed during the session ({0}); a new session picks up the change")]
    DisplayChanged(String),

    /// `MFTEnumEx` produced HEVC encoder MFTs but none of them accepted our
    /// D3D11 device under the configured media types. Either all MFTs are
    /// vendor-mismatched (gate-1 finding) or a driver bug is in play.
    #[error("no hardware HEVC encoder MFT compatible with the chosen D3D11 device")]
    NoCompatibleEncoder,

    /// The capture loop went `dur` without seeing a frame. Distinct from
    /// `Win32` because the caller handles it (typically: re-emit the keepalive
    /// texture so the encoder doesn't go cold).
    #[error("capture timed out (no frame in {0:?})")]
    CaptureTimeout(Duration),

    /// The hardware encoder produced no event for longer than the stall
    /// limit (driver hang, GPU reset); it was shut down so the capture
    /// thread and the session could end instead of hanging.
    #[error("hardware encoder stopped responding (no event for {0:?})")]
    EncoderStalled(Duration),

    /// The engine wasn't started, or has already been torn down.
    #[error("engine is not in a usable state")]
    NotInitialized,
}

pub type EngineResult<T> = Result<T, EngineError>;

/// Attach the failing API's name to a Windows error.
pub trait ApiContext<T> {
    fn api(self, op: &'static str) -> EngineResult<T>;
}

impl<T> ApiContext<T> for windows::core::Result<T> {
    fn api(self, op: &'static str) -> EngineResult<T> {
        self.map_err(|source| EngineError::Api { op, source })
    }
}

impl<T> ApiContext<T> for EngineResult<T> {
    /// Names an anonymous `Win32` error; other variants pass through.
    fn api(self, op: &'static str) -> EngineResult<T> {
        self.map_err(|e| match e {
            EngineError::Win32(source) => EngineError::Api { op, source },
            other => other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_errors_name_the_call_and_show_the_hresult() {
        let e: EngineResult<()> = Err(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8007_0057u32 as i32,
        )))
        .api("IMFTransform::SetOutputType");
        let text = e.unwrap_err().to_string();
        assert!(
            text.starts_with("IMFTransform::SetOutputType failed: "),
            "{text}"
        );
        assert!(text.ends_with("(HRESULT 0x80070057)"), "{text}");

        let anon = EngineError::Win32(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x887A_0004u32 as i32,
        )))
        .to_string();
        assert!(anon.contains("HRESULT 0x887A0004"), "{anon}");
    }

    #[test]
    fn api_context_keeps_engine_variants() {
        let e: EngineResult<()> = Err(EngineError::NoCompatibleEncoder);
        assert!(matches!(e.api("x"), Err(EngineError::NoCompatibleEncoder)));
    }
}

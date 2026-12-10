//! Windows Media Foundation HEVC encoder backend.
//!
//! Production port of `crates/penflow-core/examples/mf_idr_probe.rs` with two
//! key changes:
//!   1. Zero-copy D3D11 input via `MFCreateDXGISurfaceBuffer` (probe used
//!      `MFCreateMemoryBuffer` because it generated NV12 in CPU memory).
//!   2. Async event loop driven from `submit_frame` / `try_packet` rather
//!      than a single inline drain loop.
//!
//! All five gate-1 findings (HANDOFF §4.5) are baked in:
//!   - vendor-ID MFT match against the device's adapter,
//!   - `MF_TRANSFORM_ASYNC_UNLOCK = 1` BEFORE any other call,
//!   - `MF_MT_MPEG2_PROFILE = Main_420_8` on the OUTPUT type,
//!   - colour-space attributes on the INPUT type (encoder writes VUI),
//!   - on-demand IDR via `CODECAPI_AVEncVideoForceKeyFrame` (`VT_UI4` / 1).

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use windows::core::{Interface, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};

use crate::d3d11::D3d11Context;
use crate::error::ApiContext;
use crate::error::{EngineError, EngineResult};

use super::{Codec, EncodeSession, EncodedPacket, EncoderBackend, PixelFormat, SessionConfig};

/// One global initialiser — `MFStartup` is refcounted internally but we
/// still want to call it once and `MFShutdown` once on process exit.
static MF_INITIALIZED: AtomicBool = AtomicBool::new(false);

fn ensure_mf_started() -> EngineResult<()> {
    if MF_INITIALIZED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).api("MFStartup")? };
    Ok(())
}

/// Media Foundation HEVC encoder backend. Stateless — sessions hold their own
/// MFT and codec API.
pub struct MfBackend;

impl MfBackend {
    pub fn new() -> EngineResult<Self> {
        ensure_mf_started()?;
        Ok(Self)
    }
}

impl EncoderBackend for MfBackend {
    fn name(&self) -> &'static str {
        "mf"
    }
    fn supported_codecs(&self) -> &[Codec] {
        &[Codec::H264, Codec::Hevc]
    }
    fn supported_input_formats(&self) -> &[PixelFormat] {
        &[PixelFormat::Nv12]
    }

    fn make_session(
        &self,
        ctx: &D3d11Context,
        cfg: SessionConfig,
    ) -> EngineResult<Box<dyn EncodeSession>> {
        if cfg.input_format != PixelFormat::Nv12 {
            return Err(EngineError::NoCompatibleEncoder);
        }
        let session = MfSession::new(ctx, cfg)?;
        Ok(Box::new(session))
    }
}

pub struct MfSession {
    cfg: SessionConfig,
    transform: IMFTransform,
    codec_api: ICodecAPI,
    event_gen: IMFMediaEventGenerator,
    /// Shuts the MFT down if a blocking event wait hangs (see `stall`).
    stall: super::stall::StallWatch,
    /// Held so the device manager outlives the MFT.
    _dev_mgr: IMFDXGIDeviceManager,
    /// Filled with VPS+SPS+PPS bytes when we observe the first IDR.
    sequence_header: Vec<u8>,
    /// Cached `METransformNeedInput` credit. We pre-fetch the next credit
    /// at the END of `submit_frame` (post-`ProcessInput`) so the same
    /// blocking `GetEvent` call also drains *this* frame's HaveOutput
    /// promptly. Without this, `wait_for_need_input` only ran at the
    /// START of the next submit — meaning a frame's HaveOutput sat in
    /// the MFT event queue for a full pipeline tick (~8 ms), inflating
    /// `encode_us` and delaying the wire send by the same amount.
    /// True iff a credit is available without another GetEvent call.
    have_need_input_credit: bool,
    /// Internal output queue — packets we drained from `METransformHaveOutput`
    /// events but the caller hasn't claimed yet.
    output_queue: VecDeque<EncodedPacket>,
    /// FIFO of `(pts_ns, submit_instant)` per submitted input frame, used to
    /// stamp emitted packets in order. MF preserves order (no B-frames;
    /// zero-reorder MFT) so the i-th submit corresponds to the i-th
    /// output.
    ///
    /// Why a FIFO and not a single-slot `Option`: `submit_frame` blocks on
    /// `wait_for_need_input`, which drains *previous* frames'
    /// `HaveOutput` events into `output_queue` BEFORE we touch the meta
    /// slot. With a single slot, the sequence is:
    ///   1. submit(N).wait_for_need_input → drains N-1's output
    ///   2. submit(N).ProcessInput
    ///   3. submit(N) sets meta = (pts_N, instant_N)
    ///   4. try_packet pops N-1's packet, takes N's meta → encode_us
    ///      ≈ 0 µs (the meta was set ~1 µs ago) and the PTS is wrong.
    ///
    /// A FIFO eliminates this skew: each submit appends, each pop
    /// consumes the head, so packet ↔ meta line up correctly.
    pending_input_meta: VecDeque<(i64, Instant)>,
}

const STREAM_ID: u32 = 0;

impl MfSession {
    fn new(ctx: &D3d11Context, cfg: SessionConfig) -> EngineResult<Self> {
        ensure_mf_started()?;

        // 1. Pick the right MFT for our adapter + codec (gate-1 vendor-ID
        //    match plus subtype filter so we get NVIDIA's H.264 MFT vs the
        //    HEVC one based on `cfg.codec`).
        let transform = create_encoder_mft(ctx, cfg.codec)?;

        // 2. Async-unlock BEFORE anything else (gate-1 finding).
        let attrs = unsafe { transform.GetAttributes()? };
        let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
        let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };

        // 3. Bind the D3D11 device manager so MF can take DXGI samples.
        let dev_mgr = create_dev_mgr(ctx)?;
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dev_mgr.as_raw() as usize)
                .api("IMFTransform::ProcessMessage(SET_D3D_MANAGER)")?;
        }

        // 4. Codec API, first pass (best effort). Microsoft's encoder docs
        //    want rate control and the latency/GOP properties set *before*
        //    the output type: Intel Quick Sync configures its pipeline from
        //    what it has when SetOutputType arrives, so later changes come
        //    too late (deep buffering, #40). NVIDIA accepts them either way.
        //    An MFT that refuses them this early gets them again in step 7,
        //    after the media types (where they were always set), so nothing
        //    regresses.
        let codec_api: ICodecAPI = transform.cast()?;
        let early = apply_codec_settings(&codec_api, &cfg);
        if let Err(e) = &early {
            eprintln!(
                "[mf] codec settings before SetOutputType not accepted ({e}); setting them after"
            );
        }

        // 5. Output type — codec-specific subtype + profile.
        let out_type = unsafe { MFCreateMediaType()? };
        configure_video_output_type(&out_type, &cfg)?;
        unsafe {
            transform
                .SetOutputType(0, &out_type, 0)
                .api("IMFTransform::SetOutputType")?
        };

        // 6. Input type (NV12) — colour-space attrs on this side so the
        //    encoder writes matching VUI metadata.
        //
        //    Intel's Quick Sync MFT rejects `MF_MT_VIDEO_NOMINAL_RANGE` on
        //    the NV12 *input* type with `MF_E_INVALIDMEDIATYPE` (0xC00D36B4),
        //    even though our NV12 genuinely is full-range — NVIDIA/AMD accept
        //    the same attribute fine. That single rejection used to brick the
        //    whole Intel path: `make_session` failed → engine never produced a
        //    keyframe → the session errored → the GUI service loop re-enabled
        //    the VDD in a tight loop (issue #37's "频繁切换显示器状态 / 无法接入").
        //
        //    Fix: try the fully-tagged type first (unchanged for the
        //    daily-driver-tested NVIDIA/AMD path); if a backend refuses it,
        //    retry without the nominal-range tag. This is colour-safe: the
        //    nominal-range attribute only controls the VUI `video_full_range_
        //    flag`, not the sample values — and the Android decoder forces
        //    `KEY_COLOR_RANGE = COLOR_RANGE_FULL` explicitly (VideoDecoder.kt),
        //    so it interprets the (still full-range) samples correctly
        //    regardless of the stream VUI.
        let in_type = unsafe { MFCreateMediaType()? };
        configure_nv12_input_type(&in_type, &cfg, true)?;
        if let Err(e) = unsafe { transform.SetInputType(0, &in_type, 0) } {
            if e.code() == MF_E_INVALIDMEDIATYPE {
                eprintln!(
                    "[mf] SetInputType rejected the full NV12 type ({:?}); retrying without \
                     MF_MT_VIDEO_NOMINAL_RANGE (Intel Quick Sync quirk — issue #37)",
                    e.code()
                );
                let retry = unsafe { MFCreateMediaType()? };
                configure_nv12_input_type(&retry, &cfg, false)?;
                unsafe {
                    transform
                        .SetInputType(0, &retry, 0)
                        .api("IMFTransform::SetInputType (NV12, no nominal range)")?
                };
            } else {
                return Err(EngineError::Api {
                    op: "IMFTransform::SetInputType (NV12)",
                    source: e,
                });
            }
        }

        // 7. Codec API, second pass: the same settings once the media types
        //    are in place. Rate control and bitrate are required here.
        apply_codec_settings(&codec_api, &cfg)?;

        // 8. Begin streaming.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .api("IMFTransform::ProcessMessage(FLUSH)")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .api("IMFTransform::ProcessMessage(BEGIN_STREAMING)")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .api("IMFTransform::ProcessMessage(START_OF_STREAM)")?;
        }
        let event_gen: IMFMediaEventGenerator = transform.cast()?;
        let shutdown = transform.cast::<IMFShutdown>().ok().map(SendShutdown);
        let stall = super::stall::StallWatch::spawn(STALL_LIMIT, move || {
            if let Some(s) = shutdown {
                // Makes the blocked GetEvent return (MF_E_SHUTDOWN).
                let _ = unsafe { s.0.Shutdown() };
            }
        });
        Ok(Self {
            cfg,
            transform,
            codec_api,
            event_gen,
            _dev_mgr: dev_mgr,
            sequence_header: Vec::new(),
            output_queue: VecDeque::new(),
            pending_input_meta: VecDeque::new(),
            have_need_input_credit: false,
            stall,
        })
    }

    /// Block on `GetEvent` until we receive a `METransformNeedInput`
    /// (returning `Ok(())`), queueing any `METransformHaveOutput` events we
    /// encounter along the way. Used by `submit_frame` to obtain permission
    /// to call `ProcessInput`.
    fn wait_for_need_input(&mut self) -> EngineResult<()> {
        loop {
            self.stall.enter();
            let got = unsafe { self.event_gen.GetEvent(MF_EVENT_FLAG_NONE) };
            self.stall.exit();
            let event = match got {
                Ok(e) => e,
                Err(_) if self.stall.fired() => {
                    return Err(EngineError::EncoderStalled(STALL_LIMIT))
                }
                Err(e) => return Err(e.into()),
            };
            check_event_status(&event)?;
            let etype = unsafe { event.GetType()? };
            if etype == METransformNeedInput.0 as u32 {
                return Ok(());
            }
            if etype == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.collect_output_packet()? {
                    self.output_queue.push_back(pkt);
                }
            }
            // Other events (stream-state etc.) ignored.
        }
    }

    /// Drain whatever events are immediately available (no waiting). Used by
    /// `try_packet` to pick up any `HaveOutput` events that arrived between
    /// pipeline ticks.
    fn drain_events_nowait(&mut self) -> EngineResult<()> {
        loop {
            let event = match unsafe { self.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(EngineError::Win32(e)),
            };
            check_event_status(&event)?;
            let etype = unsafe { event.GetType()? };
            if etype == METransformHaveOutput.0 as u32 {
                if let Some(pkt) = self.collect_output_packet()? {
                    self.output_queue.push_back(pkt);
                }
            }
            // METransformNeedInput credits arriving here would just be wasted
            // (we'd need a sample to submit). Ignored — submit_frame will
            // block-wait for the next one.
        }
    }

    /// Pull one output sample. An MFT may answer `ProcessOutput` with
    /// `MF_E_TRANSFORM_STREAM_CHANGE` (Intel's hardware encoders do, e.g.
    /// on the first output): that is not an error. The client must take
    /// the MFT's new output type and ask again, and the pending output is
    /// still there. This used to end the session.
    fn collect_output_packet(&mut self) -> EngineResult<Option<EncodedPacket>> {
        let mut renegotiated = false;
        loop {
            match self.collect_output_packet_once() {
                Err(e) if !renegotiated && is_stream_change(&e) => {
                    self.renegotiate_output_type()?;
                    renegotiated = true;
                }
                r => return r,
            }
        }
    }

    fn renegotiate_output_type(&mut self) -> EngineResult<()> {
        let t = unsafe { self.transform.GetOutputAvailableType(STREAM_ID, 0) }
            .api("IMFTransform::GetOutputAvailableType (stream change)")?;
        unsafe { self.transform.SetOutputType(STREAM_ID, &t, 0) }
            .api("IMFTransform::SetOutputType (stream change)")?;
        eprintln!("[mf] encoder changed its output format; took the new output type");
        Ok(())
    }

    fn collect_output_packet_once(&mut self) -> EngineResult<Option<EncodedPacket>> {
        let info = unsafe { self.transform.GetOutputStreamInfo(STREAM_ID)? };
        let provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: STREAM_ID,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        if !provides {
            let sample = unsafe { MFCreateSample()? };
            let needed = info.cbSize.max(self.cfg.width * self.cfg.height * 2);
            let mb = unsafe { MFCreateMemoryBuffer(needed)? };
            unsafe { sample.AddBuffer(&mb)? };
            out_buf.pSample = ManuallyDrop::new(Some(sample));
        }

        let mut status: u32 = 0;
        let r = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
        };
        let opt_sample = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
        let _ = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };
        r?;
        let sample = match opt_sample {
            Some(s) => s,
            None => return Ok(None),
        };
        // Stamp the encoder-finished moment HERE — `ProcessOutput` returned
        // a sample so the MFT just emitted it. If we deferred until the
        // pipeline's next `try_packet` tick, encode_us would also include
        // however long the pipeline slept between ticks (e.g. 200 ms when
        // DDA timed out on a static desktop), turning the metric into
        // "submit → we noticed" instead of "submit → encoder done".
        let finished_at = Instant::now();

        let raw_bytes = read_sample_bytes(&sample)?;
        // Only the NAL headers before the first slice are looked at; most
        // packets carry no SPS and go out as read.
        let (is_keyframe, has_sps) = leading_nals(&raw_bytes, self.cfg.codec);
        // Patch SPS NAL(s) — see sps_patcher module docs.
        let bytes = if !has_sps {
            raw_bytes
        } else {
            match super::sps_patcher::patch_packet_for_low_latency_dpb(self.cfg.codec, &raw_bytes) {
                Ok(patched) => {
                    // One-shot diagnostic on the first SPS-containing packet:
                    // dump the SPS NAL bytes pre/post so we can verify the
                    // patch actually took effect (and didn't silently
                    // fall back via `unwrap_or` due to a parser error).
                    static FIRST_DUMP: std::sync::Once = std::sync::Once::new();
                    FIRST_DUMP.call_once(|| {
                    let raw_sps = find_sps_nal(self.cfg.codec, &raw_bytes);
                    let new_sps = find_sps_nal(self.cfg.codec, &patched);
                    if let (Some(r), Some(n)) = (raw_sps, new_sps) {
                        eprintln!(
                            "[sps_patcher] codec={:?} first SPS pre-patch ({} B): {}",
                            self.cfg.codec,
                            r.len(),
                            hex_dump(r),
                        );
                        eprintln!(
                            "[sps_patcher] codec={:?} first SPS post-patch ({} B): {}",
                            self.cfg.codec,
                            n.len(),
                            hex_dump(n),
                        );
                        if r == n {
                            eprintln!(
                                "[sps_patcher] WARNING: post-patch SPS bytes are IDENTICAL to pre-patch"
                            );
                        }
                    } else {
                        eprintln!(
                            "[sps_patcher] codec={:?} no SPS NAL found in first packet ({} B)",
                            self.cfg.codec,
                            raw_bytes.len()
                        );
                    }
                });
                    patched
                }
                Err(e) => {
                    eprintln!(
                        "[sps_patcher] codec={:?} patch FAILED: {:?} (falling back to raw bytes — \
                     decoder will see encoder's original SPS)",
                        self.cfg.codec, e
                    );
                    raw_bytes
                }
            }
        };
        // Match MF's preserved 1:1 input/output ordering: the head of the
        // meta FIFO corresponds to this output. Use the meta's pts_ns
        // (caller-supplied, exact ns) over `sample.GetSampleTime()`'s
        // 100-ns rounded value.
        let (pts_ns, encode_us) = match self.pending_input_meta.pop_front() {
            Some((pts, submit_instant)) => {
                let us = finished_at
                    .saturating_duration_since(submit_instant)
                    .as_micros();
                (pts, Some(us.min(u32::MAX as u128) as u32))
            }
            None => {
                // Fall back to the MFT's own PTS (e.g. after a hot reset
                // that drained outputs without paired meta).
                let pts = unsafe { sample.GetSampleTime() }
                    .map(|t| t * 100)
                    .unwrap_or(0);
                (pts, None)
            }
        };

        // First IDR carries the codec's parameter sets (HEVC: VPS+SPS+PPS;
        // H.264: SPS+PPS); cache the whole packet so the protocol layer
        // can extract csd-0.
        if is_keyframe && self.sequence_header.is_empty() {
            self.sequence_header = bytes.clone();
        }
        Ok(Some(EncodedPacket {
            bytes,
            pts_ns,
            is_keyframe,
            encode_us,
        }))
    }
}

// SAFETY: MfSession owns its MF objects exclusively (one thread at a time —
// the capture-encode pipeline). The D3D11 device behind the dev-manager has
// SetMultithreadProtected(true), so MF's worker threads serialise device
// access. Send (transfer of ownership across threads) is safe; we deliberately
// don't impl Sync because we never share &MfSession across threads.
unsafe impl Send for MfSession {}

impl EncodeSession for MfSession {
    fn input_format(&self) -> PixelFormat {
        PixelFormat::Nv12
    }

    fn submit_frame(
        &mut self,
        tex: &ID3D11Texture2D,
        pts_ns: i64,
        force_idr: bool,
    ) -> EngineResult<()> {
        // 1. Acquire a NeedInput credit. Usually pre-fetched by the
        //    previous submit's post-drain step, in which case we're free
        //    to ProcessInput immediately. On the very first call (or
        //    after a hot restart) we have to block.
        if !self.have_need_input_credit {
            self.wait_for_need_input()?;
        }
        self.have_need_input_credit = false;

        // 2. Force IDR before ProcessInput if requested. Failure is
        //    non-fatal — design §6.4.1 fallback handles backends that
        //    ignore the property.
        if force_idr {
            let _ = set_codec_ui4(&self.codec_api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }

        // 3. Wrap the D3D11 texture as an IMFSample (zero-copy via
        //    MFCreateDXGISurfaceBuffer). The IID is ID3D11Texture2D.
        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&<ID3D11Texture2D as Interface>::IID, tex, 0, false)?
        };
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_ns / 100)?; // ns → 100-ns units
            let dur_100ns = if self.cfg.fps > 0 {
                10_000_000 / self.cfg.fps as i64
            } else {
                166_667
            };
            sample.SetSampleDuration(dur_100ns)?;
        }

        unsafe { self.transform.ProcessInput(STREAM_ID, &sample, 0)? };
        // Anchor *after* ProcessInput returns so encode_us measures only
        // the encoder's wall-clock work, not the caller's pre-submit
        // texture wrap / SetSampleTime overhead.
        self.pending_input_meta.push_back((pts_ns, Instant::now()));

        // 4. Pre-fetch the next NeedInput credit. NVENC P1 ULL with
        //    `MF_LOW_LATENCY=1` has a shallow pipeline that emits
        //    HaveOutput for THIS frame BEFORE signalling readiness for
        //    the next input — so this blocking GetEvent loop drains the
        //    just-submitted frame's output along the way and stamps
        //    `encode_us` accurately at the actual MFT-emit moment. If
        //    we deferred this drain to the next pipeline tick (which
        //    might be 8 ms away when DDA is timing out on a static
        //    desktop), encode_us and the wire-send latency would both
        //    inflate by that gap.
        self.wait_for_need_input()?;
        self.have_need_input_credit = true;

        Ok(())
    }

    fn try_packet(&mut self) -> EngineResult<Option<EncodedPacket>> {
        // pts_ns and encode_us were stamped in `collect_output_packet` at
        // the moment `ProcessOutput` returned a sample, so no metadata
        // work to do here — just hand the next packet to the caller.
        self.drain_events_nowait()?;
        Ok(self.output_queue.pop_front())
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // Async MFTs must be shut down explicitly (MSDN, "Asynchronous
            // MFTs": the client calls IMFShutdown::Shutdown when done) so
            // the MFT releases its event queue, worker threads and its
            // reference to the D3D device manager.
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

/// Longest a single blocking encoder event wait may take before the MFT is
/// shut down and the session ends with `EncoderStalled`.
const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(8);

/// An MFT reports failures as events with a failing status (`MEError`,
/// or any event whose status is an error); they used to be ignored.
/// `MF_E_TRANSFORM_STREAM_CHANGE`, however it was wrapped.
fn is_stream_change(e: &EngineError) -> bool {
    match e {
        EngineError::Win32(w) | EngineError::Api { source: w, .. } => {
            w.code() == MF_E_TRANSFORM_STREAM_CHANGE
        }
        _ => false,
    }
}

fn check_event_status(event: &IMFMediaEvent) -> EngineResult<()> {
    let status = unsafe { event.GetStatus()? };
    if status.is_err() {
        let etype = unsafe { event.GetType() }.unwrap_or(0);
        eprintln!("[mf] encoder reported error event {etype}: {status:?}");
        return Err(windows::core::Error::from(status).into());
    }
    Ok(())
}

/// `IMFShutdown` handle moved to the watchdog thread. Async MFTs are
/// free-threaded (they must accept calls from any thread).
struct SendShutdown(IMFShutdown);
// SAFETY: see above; only `Shutdown` is called through it.
unsafe impl Send for SendShutdown {}

// ----------------- helpers (mirror the gate-1 probe) -----------------

/// Create the hardware encoder MFT for `codec` on the capture adapter.
///
/// 1. `MFTEnum2` with `MFT_ENUM_ADAPTER_LUID` = the capture adapter: only
///    MFTs bound to that GPU. Plain `MFTEnumEx` lists hardware MFTs for the
///    *default* adapter only, so on hybrid laptops (panel on the iGPU, the
///    virtual display on the dGPU) it can miss the dGPU's encoder entirely
///    and we used to fall back to an unrelated MFT (PR #46: Microsoft's
///    DX12 AVC encoder, which then fails above ~1280x720).
/// 2. `MFTEnumEx` (default adapter): the previous behaviour, kept as the
///    fallback.
/// 3. When neither list has the adapter vendor's MFT: the vendor's MFT as
///    registered, created from its CLSID. Some NVIDIA drivers on hybrid
///    laptops register MFTs that neither enumeration returns, although
///    creating them works (RTX 4060 Laptop, driver 32.0.16.1088, reported
///    on PR #51).
///
/// The adapter vendor's own MFT wins over any other (see
/// [`choose_encoder`]). Only without one anywhere is another MFT used: in a
/// Hyper-V GPU partition the NVIDIA MFTs aren't registered at all, and
/// there Microsoft's DX12 encoders are the right choice.
///
/// If activating the vendor's listed MFT fails, step 3 is tried before
/// giving up.
///
/// `PENFLOW_MF_HIDE_LISTED_VENDOR=1` ignores the vendor's MFTs in both
/// lists, to exercise step 3 on machines where enumeration works.
/// `PENFLOW_MF_FAIL_ACTIVATE=1` makes activation fail with
/// `MF_E_GRL_VERSION_TOO_LOW`, to exercise the fallback after it.
fn create_encoder_mft(ctx: &D3d11Context, codec: Codec) -> EngineResult<IMFTransform> {
    let (adapter_vendor_id, adapter_luid) = (ctx.adapter_vendor_id, ctx.adapter_luid);
    let target_tag = format!("VEN_{:04X}", adapter_vendor_id);
    let hide_listed = std::env::var("PENFLOW_MF_HIDE_LISTED_VENDOR").is_ok_and(|v| v == "1");
    let vendor_match = |a: &IMFActivate| {
        !hide_listed && read_mft_vendor_id(a).is_some_and(|v| v.eq_ignore_ascii_case(&target_tag))
    };

    let on_gpu = enum_hw_encoders(codec, Some(adapter_luid)).unwrap_or_else(|e| {
        eprintln!("[mf] MFTEnum2 by adapter LUID 0x{adapter_luid:016x} failed: {e:?}");
        Vec::new()
    });
    let default = enum_hw_encoders(codec, None).unwrap_or_else(|e| {
        eprintln!("[mf] MFTEnumEx failed: {e:?}");
        Vec::new()
    });
    let picked = choose_encoder(&on_gpu, &default, vendor_match);
    if !matches!(picked, Some((_, _, true))) {
        match create_registered_vendor_mft(codec, &target_tag) {
            Ok(Some((transform, name))) => {
                eprintln!(
                    "[mf] {codec:?} encoder: \"{name}\" ({target_tag}) created from its registration; \
                     not listed by MFTEnum2 or MFTEnumEx (listed {} on the adapter, {} by default)",
                    on_gpu.len(),
                    default.len()
                );
                return Ok(transform);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("[mf] creating a registered {target_tag} {codec:?} encoder failed: {e}")
            }
        }
    }
    let (pick, via, is_vendor) = picked.ok_or(EngineError::NoCompatibleEncoder)?;
    log_pick(pick, codec, via, on_gpu.len(), default.len());
    let activated = if std::env::var("PENFLOW_MF_FAIL_ACTIVATE").is_ok_and(|v| v == "1") {
        Err(windows::core::Error::from(MF_E_GRL_VERSION_TOO_LOW))
    } else {
        unsafe { pick.ActivateObject() }
    };
    let err = match activated {
        Ok(transform) => return Ok(transform),
        Err(e) => e,
    };
    // Activation runs Media Foundation's merit check, which validates the
    // MFT's certificate against the system GRL. On some machines that check
    // fails (MF_E_GRL_VERSION_TOO_LOW, even on a fully updated Windows 10
    // 22H2), although the MFT itself works. Creating the vendor's MFT from
    // its CLSID skips that check.
    super::mf_diag::log_activation_failure(pick, &ctx.adapter, &err);
    if is_vendor {
        eprintln!(
            "[mf] activating the {codec:?} encoder failed ({err}); creating the registered {target_tag} MFT directly"
        );
        match create_registered_vendor_mft(codec, &target_tag) {
            Ok(Some((transform, name))) => {
                eprintln!("[mf] {codec:?} encoder: \"{name}\" ({target_tag}) created from its registration");
                if let Ok(clsid) = unsafe { pick.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) } {
                    super::mf_diag::log_merit(&transform, &clsid);
                }
                return Ok(transform);
            }
            Ok(None) => eprintln!("[mf] no registered {target_tag} {codec:?} encoder found"),
            Err(e) => {
                eprintln!("[mf] creating a registered {target_tag} {codec:?} encoder failed: {e}")
            }
        }
    }
    Err(err).api("IMFActivate::ActivateObject (encoder MFT)")
}

/// Encoder preference: the adapter vendor's MFT bound to the capture
/// adapter, then the vendor's MFT from the default-adapter list, then any
/// MFT bound to the capture adapter, then anything at all. The flag says
/// whether the pick is the vendor's.
fn choose_encoder<'a, T>(
    on_gpu: &'a [T],
    default: &'a [T],
    is_vendor: impl Fn(&T) -> bool,
) -> Option<(&'a T, &'static str, bool)> {
    on_gpu
        .iter()
        .find(|a| is_vendor(a))
        .map(|a| (a, "adapter LUID, vendor match", true))
        .or_else(|| {
            default
                .iter()
                .find(|a| is_vendor(a))
                .map(|a| (a, "default adapter, vendor match", true))
        })
        .or_else(|| {
            on_gpu
                .first()
                .map(|a| (a, "adapter LUID, no vendor match", false))
        })
        .or_else(|| {
            default
                .first()
                .map(|a| (a, "default adapter, no vendor match", false))
        })
}

/// Video encoder category in the MF registry (`MFT_CATEGORY_VIDEO_ENCODER`).
const VIDEO_ENCODER_CATEGORY_KEY: &str =
    "MediaFoundation\\Transforms\\Categories\\f79eac7d-e545-4387-bdee-d647d7bde42a";

/// CLSIDs registered in the video encoder category, from the registry.
fn registered_video_encoders() -> EngineResult<Vec<GUID>> {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ,
    };
    let path: Vec<u16> = VIDEO_ENCODER_CATEGORY_KEY
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut key = HKEY::default();
    unsafe {
        RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(path.as_ptr()),
            Some(0),
            KEY_READ,
            &mut key,
        )
    }
    .ok()
    .api("RegOpenKeyExW (MF video encoder category)")?;
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let mut name = [0u16; 64];
        let mut len = name.len() as u32;
        let r = unsafe {
            RegEnumKeyExW(
                key,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if r.is_err() {
            break;
        }
        i += 1;
        let s = String::from_utf16_lossy(&name[..len as usize]);
        if let Ok(g) = GUID::try_from(s.trim_matches(['{', '}'])) {
            out.push(g);
        }
    }
    let _ = unsafe { RegCloseKey(key) };
    Ok(out)
}

/// The first registered encoder MFT from `vendor_tag` ("VEN_10DE") that
/// outputs `codec`, created from its CLSID, with its name.
fn create_registered_vendor_mft(
    codec: Codec,
    vendor_tag: &str,
) -> EngineResult<Option<(IMFTransform, String)>> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    let subtype = match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    };
    for clsid in registered_video_encoders()? {
        let mut name = PWSTR(ptr::null_mut());
        let mut outputs: *mut MFT_REGISTER_TYPE_INFO = ptr::null_mut();
        let mut n_outputs = 0u32;
        let mut attrs: Option<IMFAttributes> = None;
        let info = unsafe {
            MFTGetInfo(
                clsid,
                Some(&mut name),
                None,
                None,
                Some(&mut outputs),
                Some(&mut n_outputs),
                Some(&mut attrs),
            )
        };
        let friendly = if name.0.is_null() {
            format!("{clsid:?}")
        } else {
            let s = unsafe { name.to_string() }.unwrap_or_default();
            unsafe { CoTaskMemFree(Some(name.0 as *const _)) };
            s
        };
        let produces = !outputs.is_null()
            && unsafe { std::slice::from_raw_parts(outputs, n_outputs as usize) }
                .iter()
                .any(|t| t.guidMajorType == MFMediaType_Video && t.guidSubtype == subtype);
        if !outputs.is_null() {
            unsafe { CoTaskMemFree(Some(outputs as *const _)) };
        }
        if info.is_err() || !produces {
            continue;
        }
        let vendor = attrs
            .as_ref()
            .and_then(|a| read_mft_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute));
        if !vendor.is_some_and(|v| v.eq_ignore_ascii_case(vendor_tag)) {
            continue;
        }
        // The session thread may not have entered COM yet (activation
        // objects do that themselves). Already initialised is fine.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER) }
                .api("CoCreateInstance (registered encoder MFT)")?;
        return Ok(Some((transform, friendly)));
    }
    Ok(None)
}

/// Hardware encoder MFTs producing `codec`. With `adapter_luid`, only those
/// bound to that adapter (`MFTEnum2`); without, `MFTEnumEx`.
fn enum_hw_encoders(codec: Codec, adapter_luid: Option<i64>) -> EngineResult<Vec<IMFActivate>> {
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
        },
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activate_arr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;
    unsafe {
        match adapter_luid {
            Some(luid) => {
                let mut attrs: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut attrs, 1)?;
                let attrs = attrs.ok_or(EngineError::NotInitialized)?;
                // LUID { LowPart: u32, HighPart: i32 }, little-endian.
                attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &(luid as u64).to_le_bytes())?;
                MFTEnum2(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    None,
                    Some(&output_info),
                    &attrs,
                    &mut activate_arr,
                    &mut count,
                )?;
            }
            None => MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&output_info),
                &mut activate_arr,
                &mut count,
            )?,
        }
    }
    let mut out = Vec::with_capacity(count as usize);
    if !activate_arr.is_null() {
        let raw = unsafe { std::slice::from_raw_parts_mut(activate_arr, count as usize) };
        for slot in raw.iter_mut() {
            if let Some(a) = slot.take() {
                out.push(a);
            }
        }
        unsafe { CoTaskMemFree(Some(activate_arr as *const _)) };
    }
    Ok(out)
}

fn log_pick(a: &IMFActivate, codec: Codec, via: &str, on_gpu: usize, default: usize) {
    eprintln!(
        "[mf] {codec:?} encoder: \"{}\" ({}) via {via}; listed {on_gpu} on the adapter, {default} by default",
        read_mft_string(a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "?".into()),
        read_mft_vendor_id(a).unwrap_or_else(|| "no vendor id".into()),
    );
}

fn read_mft_vendor_id(activate: &IMFActivate) -> Option<String> {
    read_mft_string(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
}

fn read_mft_string(activate: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p: PWSTR = PWSTR(ptr::null_mut());
    let mut len: u32 = 0;
    unsafe {
        activate.GetAllocatedString(key, &mut p, &mut len).ok()?;
    }
    if p.0.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(p.0, len as usize) };
    let s = String::from_utf16_lossy(slice);
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    Some(s)
}

fn create_dev_mgr(ctx: &D3d11Context) -> EngineResult<IMFDXGIDeviceManager> {
    let mut token: u32 = 0;
    let mut mgr: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut mgr).api("MFCreateDXGIDeviceManager")? };
    let mgr = mgr.ok_or(EngineError::NotInitialized)?;
    unsafe {
        mgr.ResetDevice(&ctx.device, token)
            .api("IMFDXGIDeviceManager::ResetDevice")?
    };
    Ok(mgr)
}

fn configure_video_output_type(t: &IMFMediaType, cfg: &SessionConfig) -> EngineResult<()> {
    let (subtype, profile) = match cfg.codec {
        // H.264 **ConstrainedBaseline** profile. The standard claim that
        // "Main is fine if you set B-pictures = 0" turns out to be wrong
        // on Adreno: NVENC's Main-profile SPS still writes
        // `max_num_ref_frames = N` (typically 4) and the c2.qti.avc.
        // decoder.low_latency component honours that — bumping its
        // output delay to 24-31 frames after seeing the first coded
        // bytes (~400 ms of decoder-internal buffering at 60 fps,
        // which the user observed as 100 ms+ spikes during heavy
        // motion). Baseline forces `max_num_ref_frames = 1`, no
        // B-frames, no CABAC, no reordering — exactly the
        // videoconference profile, exactly what we want.
        // ConstrainedBaseline (Baseline + the constraint flags Adreno
        // checks for its hot path) is the same syntax + an extra bit
        // in the SPS that lets the decoder skip the legacy Baseline-
        // only modes (FMO/ASO) it doesn't actually need.
        Codec::H264 => (
            MFVideoFormat_H264,
            eAVEncH264VProfile_ConstrainedBase.0 as u32,
        ),
        // HEVC Main 4:2:0 8-bit — required attribute on NVIDIA's HEVC
        // MFT (gate-1 finding).
        Codec::Hevc => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
    };
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_2u32(cfg.width, cfg.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_2u32(cfg.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_2u32(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        // H.264: state the level the stream needs. Without it NVIDIA's MFT
        // assumes a level that tops out at 5.1 and rejects SetOutputType
        // (E_INVALIDARG) for anything heavier: 2880×1800 at 60 fps needs
        // 5.2, at 120 fps 6.0; 2560×1600 at 120 fps needs 5.2. With the
        // level set, it accepts all of them (eAVEncH264VLevel values are
        // level × 10, the same as level_idc).
        //
        // HEVC is left to the encoder: NVIDIA declares 5.0 even where the
        // stream needs 5.2, and tablets decode it today; declaring the true
        // level could make a stricter decoder refuse the stream.
        if matches!(cfg.codec, Codec::H264) {
            if let Some(level) =
                super::level::required_level(cfg.codec, cfg.width, cfg.height, cfg.fps)
            {
                t.SetUINT32(&MF_MT_MPEG2_LEVEL, level as u32)?;
            }
        }
    }
    Ok(())
}

/// Build the NV12 input media type. `set_nominal_range` controls whether the
/// `MF_MT_VIDEO_NOMINAL_RANGE = 0_255` (full-range) tag is included — Intel's
/// Quick Sync MFT rejects it on the input type (issue #37), so the caller
/// retries with `false` when `SetInputType` fails. The other colour-space
/// attributes are accepted by every tested vendor and stay unconditionally.
fn configure_nv12_input_type(
    t: &IMFMediaType,
    cfg: &SessionConfig,
    set_nominal_range: bool,
) -> EngineResult<()> {
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_2u32(cfg.width, cfg.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_2u32(cfg.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_2u32(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if set_nominal_range {
            let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32);
        }
        let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    }
    Ok(())
}

/// Rate control, bitrate, and the latency / reference-frame / GOP
/// properties. Called before SetOutputType (best effort) and after the
/// media types are set (rate control and bitrate required). Setting a
/// property twice to the same value is harmless.
fn apply_codec_settings(codec_api: &ICodecAPI, cfg: &SessionConfig) -> EngineResult<()> {
    set_codec_ui4(
        codec_api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_CBR.0 as u32,
    )
    .api("ICodecAPI::SetValue(RateControlMode = CBR)")?;
    set_codec_ui4(codec_api, &CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate_bps)
        .api("ICodecAPI::SetValue(MeanBitRate)")?;
    let _ = set_codec_bool(codec_api, &CODECAPI_AVLowLatencyMode, true);
    // `AVEncCommonRealTime` is independent of `AVLowLatencyMode` — it
    // tells the MFT "this is a real-time stream, prefer latency over
    // quality on every internal trade-off". On NVIDIA's HEVC MFT (and
    // confirmed by multiple NVIDIA dev-forum reports) it shaves 1-3 ms
    // off the encode tail by disabling rate-control look-ahead and any
    // remaining buffer-headroom scheduling. Best-effort: failure on
    // backends that don't expose the property is fine.
    let _ = set_codec_bool(codec_api, &CODECAPI_AVEncCommonRealTime, true);
    let _ = set_codec_ui4(codec_api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    // **Constrain the SPS DPB requirement to 1**. NVIDIA's MFT
    // defaults to `max_num_ref_frames = 4` (H.264) /
    // `sps_max_dec_pic_buffering_minus1 = 3` (HEVC) in the bitstream
    // it emits, EVEN under MF_LOW_LATENCY=1. Adreno's
    // `c2.qti.{avc,hevc}.decoder.low_latency` components honour the
    // SPS: they parse `max_num_ref_frames` / `max_dec_pic_buffering`
    // and bump their internal output_delay to match (24 frames /
    // ~400 ms at 60 fps), nuking the whole point of selecting the
    // .low_latency variant. Forcing `MaxNumRefFrame = 1` makes
    // NVENC write a 1-deep DPB, which the decoder reflects with
    // output_delay = 1.
    let _ = set_codec_ui4(codec_api, &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
    // Long GOP — we drive IDR on demand (gate-1 PASS). If a backend
    // ignores ForceKeyFrame, the design §6.4.1 fallback is to set this to
    // a small value (fps × 2) for periodic IDR; that lives outside the
    // session for now since the dev rig confirmed on-demand works.
    let _ = set_codec_ui4(codec_api, &CODECAPI_AVEncMPVGOPSize, 600);
    Ok(())
}

fn set_codec_ui4(codec: &ICodecAPI, key: &GUID, value: u32) -> EngineResult<()> {
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut var.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
        codec.SetValue(key, &var)?;
    }
    Ok(())
}

fn set_codec_bool(codec: &ICodecAPI, key: &GUID, value: bool) -> EngineResult<()> {
    let mut var = VARIANT::default();
    unsafe {
        let inner = &mut var.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value {
            VARIANT_TRUE
        } else {
            windows::Win32::Foundation::VARIANT_FALSE
        };
        codec.SetValue(key, &var)?;
    }
    Ok(())
}

fn pack_2u32(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// One-shot diagnostic: locate the FIRST SPS NAL in an Annex-B stream
/// and return the start-code + NAL header + RBSP slice. Used only by
/// the FIRST_DUMP debug print in `collect_output_packet`.
fn find_sps_nal(codec: Codec, bytes: &[u8]) -> Option<&[u8]> {
    let target_type: u8 = match codec {
        Codec::H264 => 7,
        Codec::Hevc => 33,
    };
    let header_len: usize = match codec {
        Codec::H264 => 1,
        Codec::Hevc => 2,
    };
    let mut i = 0;
    while i + 3 < bytes.len() {
        let (sc_len, payload_off) = if bytes[i..].starts_with(&[0, 0, 0, 1]) {
            (4, i + 4)
        } else if bytes[i..].starts_with(&[0, 0, 1]) {
            (3, i + 3)
        } else {
            i += 1;
            continue;
        };
        if payload_off + header_len > bytes.len() {
            return None;
        }
        let nal_type = match codec {
            Codec::H264 => bytes[payload_off] & 0x1F,
            Codec::Hevc => (bytes[payload_off] >> 1) & 0x3F,
        };
        if nal_type == target_type {
            // Find end = next start code or EOF.
            let mut j = payload_off;
            let end = loop {
                if j + 3 > bytes.len() {
                    break bytes.len();
                }
                if bytes[j..].starts_with(&[0, 0, 0, 1]) || bytes[j..].starts_with(&[0, 0, 1]) {
                    break j;
                }
                j += 1;
            };
            return Some(&bytes[i..end]);
        }
        i = payload_off;
        let _ = sc_len;
    }
    None
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && i % 16 == 0 {
            s.push('\n');
            s.push_str("                ");
        } else if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn read_sample_bytes(sample: &IMFSample) -> EngineResult<Vec<u8>> {
    let buf = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut p: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    let mut cur_len: u32 = 0;
    let bytes = unsafe {
        buf.Lock(&mut p, Some(&mut max_len), Some(&mut cur_len))?;
        let v = std::slice::from_raw_parts(p, cur_len as usize).to_vec();
        buf.Unlock()?;
        v
    };
    Ok(bytes)
}

/// What the NAL units up to the first slice say: whether that slice is a
/// keyframe (IDR, or CRA for HEVC), and whether a sequence parameter set
/// came before it. Stops at the first slice, so it reads a few bytes of a
/// packet, not all of it.
fn leading_nals(bytes: &[u8], codec: Codec) -> (bool, bool) {
    //   HEVC: header is 2 bytes, nal_unit_type = (byte0 >> 1) & 0x3F.
    //         VCL types are 0..=31; IDR_W_RADL=19 / IDR_N_LP=20 / CRA=21;
    //         SPS = 33.
    //   H.264: header is 1 byte, nal_unit_type = byte0 & 0x1F.
    //         VCL types are 1..=5; IDR slice = 5; SPS = 7.
    let mut sps = false;
    let mut i = 0;
    while i + 3 < bytes.len() {
        let off = if bytes[i..].starts_with(&[0, 0, 0, 1]) {
            i + 4
        } else if bytes[i..].starts_with(&[0, 0, 1]) {
            i + 3
        } else {
            i += 1;
            continue;
        };
        if off >= bytes.len() {
            break;
        }
        match codec {
            Codec::H264 => {
                let nal_type = bytes[off] & 0x1F;
                if (1..=5).contains(&nal_type) {
                    return (nal_type == 5, sps);
                }
                sps |= nal_type == 7;
                i = off + 1;
            }
            Codec::Hevc => {
                let nal_type = (bytes[off] >> 1) & 0x3F;
                if nal_type < 32 {
                    return (matches!(nal_type, 19..=21), sps);
                }
                sps |= nal_type == 33;
                i = off + 2;
            }
        }
    }
    (false, sps)
}

#[cfg(test)]
mod nal_tests {
    use super::*;

    #[test]
    fn leading_nals_finds_keyframes_and_parameter_sets() {
        // HEVC: VPS(32) SPS(33) PPS(34) IDR_W_RADL(19).
        let hevc_idr = [
            0,
            0,
            0,
            1,
            32 << 1,
            1,
            0xAA,
            0,
            0,
            0,
            1,
            33 << 1,
            1,
            0xBB,
            0,
            0,
            1,
            34 << 1,
            1,
            0,
            0,
            1,
            19 << 1,
            1,
            0xCC,
        ];
        assert_eq!(leading_nals(&hevc_idr, Codec::Hevc), (true, true));
        // HEVC trailing picture (TRAIL_R = 1).
        assert_eq!(
            leading_nals(&[0, 0, 0, 1, 1 << 1, 1, 0xDD], Codec::Hevc),
            (false, false)
        );
        // H.264: SPS(7) PPS(8) IDR(5), then a P slice (1) after an SEI (6).
        assert_eq!(
            leading_nals(
                &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3],
                Codec::H264
            ),
            (true, true)
        );
        assert_eq!(
            leading_nals(&[0, 0, 1, 0x06, 9, 0, 0, 1, 0x41, 4], Codec::H264),
            (false, false)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{create_bgra_keepalive_texture, ColorConverter};

    #[test]
    fn encoder_choice_prefers_the_adapter_vendor() {
        let nv = |s: &&str| s.starts_with("nv");
        // Vendor MFT bound to the adapter beats everything.
        let got = choose_encoder(&["ms-dx12", "nv-bound"], &["nv-default"], nv);
        assert_eq!(got.map(|(a, _, v)| (*a, v)), Some(("nv-bound", true)));
        // Only Microsoft's encoder bound to the adapter, vendor's listed by
        // default: take the vendor's (the old code's choice).
        let got = choose_encoder(&["ms-dx12"], &["ms-dx12", "nv-default"], nv);
        assert_eq!(got.map(|(a, _, v)| (*a, v)), Some(("nv-default", true)));
        // No vendor MFT anywhere (Hyper-V GPU partition): the bound one.
        let got = choose_encoder(&["ms-dx12-bound"], &["ms-dx12-default"], nv);
        assert_eq!(got.map(|(a, _, v)| (*a, v)), Some(("ms-dx12-bound", false)));
        // Nothing bound: anything listed by default.
        let got = choose_encoder(&[], &["ms-dx12-default"], nv);
        assert_eq!(
            got.map(|(a, _, v)| (*a, v)),
            Some(("ms-dx12-default", false))
        );
        assert!(choose_encoder::<&str>(&[], &[], nv).is_none());
    }

    #[test]
    fn stream_change_is_recognised_however_wrapped() {
        let raw = windows::core::Error::from(MF_E_TRANSFORM_STREAM_CHANGE);
        assert!(is_stream_change(&EngineError::Win32(raw.clone())));
        assert!(is_stream_change(&EngineError::Api {
            op: "IMFTransform::ProcessOutput",
            source: raw,
        }));
        let other = windows::core::Error::from(MF_E_TRANSFORM_NEED_MORE_INPUT);
        assert!(!is_stream_change(&EngineError::Win32(other)));
    }

    fn run_codec_smoke(codec: Codec) {
        let backend = MfBackend::new().expect("MfBackend");
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let cfg = SessionConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 5_000_000,
            codec,
            input_format: PixelFormat::Nv12,
        };
        let mut session = backend.make_session(&ctx, cfg).expect("session");
        let conv = ColorConverter::new(&ctx, cfg.width, cfg.height, cfg.fps).expect("conv");
        let bgra = create_bgra_keepalive_texture(&ctx.device, cfg.width, cfg.height).expect("bgra");

        let mut got_idr = false;
        let mut packets = 0usize;
        for i in 0..30 {
            conv.convert(&bgra).expect("convert");
            let force_idr = i == 5;
            session
                .submit_frame(conv.output_texture(), i as i64 * 16_666_667, force_idr)
                .expect("submit");
            while let Some(pkt) = session.try_packet().expect("try_packet") {
                packets += 1;
                if pkt.is_keyframe {
                    got_idr = true;
                }
            }
        }
        for _ in 0..30 {
            while let Some(pkt) = session.try_packet().expect("try_packet drain") {
                packets += 1;
                if pkt.is_keyframe {
                    got_idr = true;
                }
            }
        }
        assert!(packets >= 1, "{codec:?}: encoder produced zero packets");
        assert!(got_idr, "{codec:?}: no keyframe seen across 30 inputs");
    }

    /// The stall watchdog relies on `IMFShutdown::Shutdown`, called from
    /// another thread, making a blocked `GetEvent` return. Check that on the
    /// real hardware MFT: drain every pending event, block in `GetEvent`
    /// (nothing will arrive: no input is submitted), shut down from another
    /// thread, expect the wait to end promptly with an error.
    #[test]
    #[ignore = "requires real D3D11 + Media Foundation hardware encoder; GitHub windows-latest VM has no GPU"]
    fn shutdown_from_another_thread_unblocks_get_event() {
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let cfg = SessionConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 5_000_000,
            codec: Codec::Hevc,
            input_format: PixelFormat::Nv12,
        };
        let session = MfSession::new(&ctx, cfg).expect("session");
        // Consume what is already queued (NeedInput credits etc.).
        while let Ok(_e) = unsafe { session.event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {}
        let shutdown = SendShutdown(
            session
                .transform
                .cast::<IMFShutdown>()
                .expect("IMFShutdown"),
        );
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            let s = shutdown;
            let _ = unsafe { s.0.Shutdown() };
        });
        let start = std::time::Instant::now();
        let r = unsafe { session.event_gen.GetEvent(MF_EVENT_FLAG_NONE) };
        let waited = start.elapsed();
        t.join().unwrap();
        assert!(r.is_err(), "GetEvent returned an event instead of failing");
        assert!(
            waited >= std::time::Duration::from_millis(250)
                && waited < std::time::Duration::from_secs(3),
            "GetEvent returned after {waited:?}"
        );
    }

    /// Sessions must release their hardware encoder when dropped. Consumer
    /// NVIDIA GPUs allow only a handful of concurrent NVENC sessions, so a
    /// leak shows up as `make_session` / the first `submit_frame` failing
    /// after a few iterations (one Penflow session = one encoder session;
    /// a leak breaks long-running users after enough reconnects).
    #[test]
    #[ignore = "requires real D3D11 + Media Foundation hardware encoder; GitHub windows-latest VM has no GPU"]
    fn dropped_sessions_release_the_encoder() {
        let backend = MfBackend::new().expect("MfBackend");
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let cfg = SessionConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 5_000_000,
            codec: Codec::Hevc,
            input_format: PixelFormat::Nv12,
        };
        let conv = ColorConverter::new(&ctx, cfg.width, cfg.height, cfg.fps).expect("conv");
        let bgra = create_bgra_keepalive_texture(&ctx.device, cfg.width, cfg.height).expect("bgra");
        for i in 0..40 {
            let mut session = backend
                .make_session(&ctx, cfg)
                .unwrap_or_else(|e| panic!("session #{i}: make_session failed: {e:?}"));
            conv.convert(&bgra).expect("convert");
            session
                .submit_frame(conv.output_texture(), 0, true)
                .unwrap_or_else(|e| panic!("session #{i}: submit failed: {e:?}"));
            drop(session);
        }
    }

    /// On the GPU that owns the desktop, enumerating by its LUID must find a
    /// hardware encoder (the path a hybrid laptop needs, PR #46), and the
    /// software "Microsoft Basic Render Driver" adapter must have none,
    /// proving the LUID filter is actually applied. On a physical GPU the
    /// vendor's own MFTs are listed; in a Hyper-V GPU partition only
    /// Microsoft's DX12 encoders are, so the vendor isn't asserted.
    #[test]
    #[ignore = "requires a GPU with hardware encoders; GitHub windows-latest VM has no GPU"]
    fn enumerates_encoders_by_adapter_luid() {
        ensure_mf_started().expect("mf");
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let mut bound = 0;
        for codec in [Codec::H264, Codec::Hevc] {
            let on_gpu = enum_hw_encoders(codec, Some(ctx.adapter_luid)).expect("MFTEnum2");
            let names: Vec<_> = on_gpu
                .iter()
                .map(|a| read_mft_string(a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default())
                .collect();
            println!("{codec:?} on the high-perf adapter: {names:?}");
            bound += on_gpu.len();
        }
        assert!(
            bound > 0,
            "no hardware encoder bound to the high-perf adapter"
        );
        let factory = crate::d3d11::create_dxgi_factory().expect("factory");
        let warp = (0..)
            .map_while(|i| unsafe { factory.EnumAdapters1(i) }.ok())
            .filter_map(|a| unsafe { a.GetDesc1() }.ok())
            .find(|d| d.VendorId == 0x1414);
        if let Some(d) = warp {
            let luid = ((d.AdapterLuid.HighPart as i64) << 32) | (d.AdapterLuid.LowPart as i64);
            let none = enum_hw_encoders(Codec::Hevc, Some(luid)).unwrap_or_default();
            assert!(
                none.is_empty(),
                "software adapter reported {} hardware encoders",
                none.len()
            );
        }
    }

    /// End-to-end smoke: build an MfBackend session and submit a few black
    /// frames, expect at least one IDR packet back. Mirrors the gate-1 probe
    /// but goes through the production trait so we catch trait-shape bugs.
    #[test]
    #[ignore = "requires real D3D11 + Media Foundation hardware encoder; GitHub windows-latest VM has no GPU"]
    fn session_emits_keyframe() {
        run_codec_smoke(Codec::Hevc);
    }

    /// The level each encoder declares for the modes tablets actually run,
    /// against what the stream needs (see `encoder::level`). Prints a table.
    /// Fails if a session can't be created, or if H.264 declares less than
    /// it needs (we set the H.264 level ourselves). HEVC's level is the
    /// encoder's choice: NVIDIA declares 5.0 where 5.2 is needed, which is
    /// printed but not failed (see `configure_video_output_type`).
    #[test]
    #[ignore = "requires real D3D11 + Media Foundation hardware encoder; GitHub windows-latest VM has no GPU"]
    fn declared_level_covers_tablet_modes() {
        use super::super::level::{declared_level, level_name, required_level};
        let backend = MfBackend::new().expect("MfBackend");
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let modes = [
            (2880, 1800, 120),
            (2880, 1800, 60),
            (2560, 1600, 120),
            (1920, 1200, 60),
        ];
        let mut short = Vec::new();
        for codec in [Codec::Hevc, Codec::H264] {
            for (width, height, fps) in modes {
                let cfg = SessionConfig {
                    width,
                    height,
                    fps,
                    bitrate_bps: 80_000_000,
                    codec,
                    input_format: PixelFormat::Nv12,
                };
                let mut session = match backend.make_session(&ctx, cfg) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("{codec:?} {width}x{height}@{fps}: make_session failed: {e}");
                        short.push(format!("{codec:?} {width}x{height}@{fps}: no session"));
                        continue;
                    }
                };
                let conv = ColorConverter::new(&ctx, width, height, fps).expect("conv");
                let bgra = create_bgra_keepalive_texture(&ctx.device, width, height).expect("bgra");
                let mut stream = Vec::new();
                for i in 0..10 {
                    conv.convert(&bgra).expect("convert");
                    session
                        .submit_frame(conv.output_texture(), i * 8_333_333, i == 0)
                        .expect("submit");
                    while let Some(p) = session.try_packet().expect("try_packet") {
                        stream.extend_from_slice(&p.bytes);
                    }
                }
                let need = required_level(codec, width, height, fps);
                let got = declared_level(codec, &stream);
                let show = |l: Option<u8>| l.map_or("?".to_string(), |l| level_name(codec, l));
                eprintln!(
                    "{codec:?} {width}x{height}@{fps}: declared {} needs {}",
                    show(got),
                    show(need)
                );
                if let (Some(got), Some(need), Codec::H264) = (got, need, codec) {
                    if got < need {
                        short.push(format!(
                            "{codec:?} {width}x{height}@{fps}: declared {} < needed {}",
                            show(Some(got)),
                            show(Some(need))
                        ));
                    }
                }
            }
        }
        assert!(short.is_empty(), "{short:#?}");
    }

    /// Diagnostic: which H.264 profile / level combinations the hardware
    /// MFT accepts for high-rate tablet modes.
    #[test]
    #[ignore = "diagnostic probe; not a regression test"]
    fn probe_h264_output_types() {
        ensure_mf_started().expect("MFStartup");
        let ctx = D3d11Context::create_high_perf().expect("d3d11 ctx");
        let profiles = [
            (
                "ConstrainedBase",
                eAVEncH264VProfile_ConstrainedBase.0 as u32,
            ),
            ("Base", eAVEncH264VProfile_Base.0 as u32),
            ("Main", eAVEncH264VProfile_Main.0 as u32),
            ("High", eAVEncH264VProfile_High.0 as u32),
        ];
        for (w, h, fps) in [
            (2880u32, 1800u32, 120u32),
            (2880, 1800, 60),
            (2560, 1600, 120),
        ] {
            for (pname, profile) in profiles {
                for level in [None, Some(51u32), Some(52), Some(60), Some(62)] {
                    let transform = create_encoder_mft(&ctx, Codec::H264).unwrap();
                    let attrs = unsafe { transform.GetAttributes().unwrap() };
                    let _ = unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
                    let dev_mgr = create_dev_mgr(&ctx).unwrap();
                    unsafe {
                        transform
                            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dev_mgr.as_raw() as usize)
                            .unwrap()
                    };
                    let cfg = SessionConfig {
                        width: w,
                        height: h,
                        fps,
                        bitrate_bps: 80_000_000,
                        codec: Codec::H264,
                        input_format: PixelFormat::Nv12,
                    };
                    let t = unsafe { MFCreateMediaType().unwrap() };
                    configure_video_output_type(&t, &cfg).unwrap();
                    unsafe { t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).unwrap() };
                    if let Some(l) = level {
                        unsafe { t.SetUINT32(&MF_MT_MPEG2_LEVEL, l).unwrap() };
                    }
                    let r = unsafe { transform.SetOutputType(0, &t, 0) };
                    eprintln!(
                        "H264 {w}x{h}@{fps} {pname:<15} level {:<4} -> {}",
                        level.map_or("auto".into(), |l| l.to_string()),
                        match r {
                            Ok(()) => "OK".to_string(),
                            Err(e) => format!("0x{:08X}", e.code().0),
                        }
                    );
                    if let Ok(s) = transform.cast::<IMFShutdown>() {
                        let _ = unsafe { s.Shutdown() };
                    }
                }
            }
        }
    }

    /// Same as `session_emits_keyframe` but for H.264 — verifies the new
    /// codec dispatch in `pick_mft_for_adapter` / `configure_video_output_type`
    /// / `leading_nals` actually works on the dev rig's NVIDIA H.264 MFT.
    #[test]
    #[ignore = "requires real D3D11 + Media Foundation hardware encoder; GitHub windows-latest VM has no GPU"]
    fn session_emits_keyframe_h264() {
        run_codec_smoke(Codec::H264);
    }
}

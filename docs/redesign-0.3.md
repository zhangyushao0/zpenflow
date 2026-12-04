# Penflow 0.3 redesign: media routes, session reliability, latency

**Status:** proposed; implemented in phases (see §9).
**Date:** 2026-12-04.
**Scope:** the PC engine (`penflow-core`), the session (`penflow-server`),
the transport, the Android client's hot paths, the GUI shell, and the docs.

## 1. Why

Since v0.1 the video path has grown by fixing one report at a time. Each fix
was right on the machine it was made for and wrong somewhere else:

- #81 added a Windows.Graphics.Capture (WGC) fallback for laptops whose
  desktop duplication is refused.
- #83 made the whole process run on the dedicated GPU, so that extend mode
  can use NVIDIA's encoder on a virtual display that lives on the NVIDIA
  adapter.
- #47 (Windows 10, HD 530 + GTX 960M, duplicate mode) then had no working
  path at all. Duplication of the laptop panel is refused for a process on
  the dedicated GPU, and on Windows 10 WGC refuses it too
  (`CreateForMonitor` → `E_FAIL`, with a valid `HMONITOR`; ruled out by the
  v0.2.2 log). On Windows 11 the same WGC call works, which is why our own
  hybrid laptop never showed it.
- #88 retried WGC with GDI's monitor handle. The v0.2.2 log shows both
  handles are identical: the guess was wrong.

The underlying problem is not any single bug. Decisions that depend on each
other are made in nine places that don't know about each other
(`capture/mod.rs`, `capture/dxgi.rs`, `capture/wgc.rs`, `encoder/mf.rs`
twice, `vdd.rs`, `service.rs`, `session.rs`, the GPU exports in
`build.rs`), with process-wide caches that never expire and are not keyed
by what they describe. One of those decisions — which GPU the process runs
on — is fixed at compile time, so a whole class of working paths is
unreachable on some machines.

A repository-wide review (December 2026) found the same pattern outside the
video path: unbounded waits in the session, pen injection waiting behind
video writes, queues sized for throughput rather than latency, pen mapping
that goes stale when displays are rearranged, and documentation that still
describes the v0.1 design.

## 2. Goals and principles

Goals, in order: **reliable** (a supported machine always gets a picture or
a clear reason), **low latency**, **clear** (one place per decision, logs
that explain themselves), **clean** (no dead code, docs that match).

Principles that the rest of this document applies:

1. **Decide once, in one place, from facts.** Gather the facts (display
   topology, adapters, OS build, encoders, client capabilities), build an
   ordered list of candidates, pick the first that works.
2. **Verify with real work.** A candidate counts as working when it has
   delivered what the session needs: a frame (or a clean timeout on an idle
   display) and an encoded IDR with parameter sets. Object creation alone
   proves little (#47: duplication object creation fails; #40: an encoder
   that activates but never produces output).
3. **Remember per situation, not per process.** Anything cached is keyed by
   the situation it describes (display setup fingerprint) and is dropped
   when it stops working.
4. **One line per decision.** Every candidate tried logs one structured line
   with the result; the winning route is logged once.
5. **Typed failures, smallest recovery scope.** A capture or encoder failure
   restarts the engine, not the connection or the virtual display. Only a
   transport failure ends the session.
6. **No unbounded waits.** Every read, write and blocking call has a timeout
   or a cancellation path.
7. **Latency is a budget.** Every queue between capture and glass has a
   documented depth; the newest frame wins.

## 3. Media routes

### 3.1 Facts

Gathered at session start (cheap; under 50 ms together):

| Fact | Source | Replaces |
|---|---|---|
| Target display: device name, desktop rect, rotation, HDR | DXGI output desc + `QueryDisplayConfig` | — |
| **GPU that drives the target** | `QueryDisplayConfig` path `targetInfo.adapterId` | VRAM heuristic in `capture/mod.rs::integrated_gpu` |
| GPU the process renders on | first DXGI adapter | — |
| Hardware adapters (vendor, device, LUID, software flag) | DXGI | `sysinfo::gpus` duplicate walk |
| OS build | registry (`sysinfo`) | — |
| Encoders per adapter | `MFTEnum2` by LUID, `MFTEnumEx`, registered vendor CLSIDs | inline fallbacks in `mf.rs` |
| Codecs the tablet decodes | `HELLO_ANDROID.codec_caps` | currently only logged |

DXGI cannot answer "which GPU drives this display" on a hybrid laptop: in a
process on the dedicated GPU, DXGI lists the laptop panel under the
dedicated adapter (the #47 log shows `\\.\DISPLAY1` on the GTX 960M).
`QueryDisplayConfig` reports the adapter the path actually runs on.

### 3.2 Candidates

A route is `placement × capture method × device adapter × encoder × codec`:

- **placement:** `InProcess` or `Worker { gpu: Integrated | Dedicated }`
  (§4).
- **capture:** desktop duplication (DDA) or WGC.
- **device adapter:** where the D3D11 device for capture, colour conversion
  and encode is created.
- **encoder:** an MFT from the list for that adapter, vendor first.
- **codec:** HEVC or H.264, restricted to what the tablet decodes.

Ordering (first that works wins):

1. DDA on the owning GPU, in the place where that GPU is reachable:
   in-process if the process runs on the owning GPU (or on a single-GPU
   machine), otherwise in a worker placed on the owning GPU.
2. WGC on the owning GPU, in-process.
3. WGC on the process GPU (cross-GPU copy inside DWM; slower: 19 vs 13 ms
   measured on Iris Xe + RTX 2050).
4. The same list with the other codec, if the tablet decodes it.

Within a candidate, the encoder list is walked in its existing preference
order. Impossible combinations are dropped before trying (LUID mismatch for
DDA, no MFT for the codec on that adapter).

Today's hybrid cases under this ordering:

| Machine | Route chosen |
|---|---|
| Single GPU | 1: DDA in-process |
| Hybrid, extend, VDD on dGPU | 1: DDA in-process (process on dGPU) |
| Hybrid Win11, duplicate, panel on iGPU | 1: DDA in a worker on the iGPU (was: WGC on iGPU, +1 ms) |
| Hybrid Win10, duplicate (#47) | 1: DDA in a worker on the iGPU (was: no route) |
| Hyper-V GPU-P VM | 1 fails during verification (access-loss storm) → 2: WGC |

### 3.3 Verification

`Route::verify` runs the real pipeline objects at the real size:

- capture: a frame within 200 ms, or a clean timeout with no access loss
  (an idle virtual display delivers no frame until something draws);
- encode: the black keepalive frame encodes to an IDR with parameter sets
  within 500 ms.

The objects that passed verification are the ones the pipeline uses; nothing
is built twice.

### 3.4 Memory

`%APPDATA%\Penflow\routes.json` maps a **setup fingerprint** to the last
route that worked. The fingerprint is: mode (extend/duplicate), target
monitor device path, the owning and process adapters' vendor/device IDs and
driver versions, OS build, HDR on/off. LUIDs are not used (they change
across reboots).

- A hit verifies that route first, then falls through to the normal order.
- A route that fails at runtime (access-loss storm, encoder stall, no
  keyframe) is demoted: the next start skips it for this fingerprint.
- Process-wide statics (`PREFER_WGC`, `DUPLICATION_UNSUPPORTED`,
  `WGC_FAILED`, `EXTEND_FLAG_SET`) are removed or keyed by fingerprint.
  This also fixes a current bug: on a hybrid laptop, duplicate mode followed
  by extend mode in the same process captures the virtual display with WGC
  on the integrated GPU and encodes with Quick Sync, copying every frame
  across GPUs.

### 3.5 Logging

One line per candidate, one for the result:

```
[route] facts: Windows 10 22H2 (19045.3570); target \\.\DISPLAY1 on Intel(R) HD Graphics 530 (owner); process on NVIDIA GeForce GTX 960M; tablet decodes hevc,h264
[route] try 1 worker(igpu) dda dev=Intel(R) HD Graphics 530 enc="Intel Quick Sync Video H.264 Encoder MFT" codec=h264 -> ok (capture 9 ms, first IDR 38 ms)
[route] using worker(igpu) dda Intel HD 530 / Quick Sync H.264 (remembered for this setup)
```

## 4. Process placement: the media worker

### 4.1 Problem

On a hybrid laptop the GPU a process runs on is chosen when it starts:
by the `NvOptimusEnablement` / `AmdPowerXpressRequestHighPerformance`
exports, by Windows' per-app graphics preference, or by the driver profile.
Desktop duplication only works from a process on the GPU that drives the
display. Extend mode needs the dedicated GPU (the virtual display lives
there, and NVIDIA's encoder can't be activated from an iGPU process — #83).
Duplicate mode of the laptop panel needs the integrated GPU. One process
can't be both.

### 4.2 Decision

Capture + colour conversion + encode can run in a **media worker process**,
`penflow-media.exe`, a small binary in the same install folder:

- It has **no** GPU exports. Before starting it, the GUI writes Windows'
  per-app graphics preference for that path
  (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`,
  `"GpuPreference=1;"` for power saving / integrated or `"=2;"` for high
  performance / dedicated). The value is per user, needs no elevation, and
  is read when the process starts. Both preferences are candidates, the
  one matching the driving GPU first, in case Windows places the worker
  elsewhere.
- It speaks a tiny binary protocol over its stdin and stdout:
  `START{display, codecs, bitrate, fps, time since the session epoch}` →
  `STARTED{frame size, rotation, codec, route}` or `FAILED{reason}`; then
  a stream of `PACKET{pts, keyframe, encode_us, bytes}`; control messages
  `REQUEST_IDR`, `STOP` (end of input also means stop). The worker runs
  its own in-process route list and logs it; its stderr is copied into the
  GUI's log with a `[media]` prefix, so the log shows which GPU it landed
  on.
- `Engine` keeps its surface (packet queue, `request_idr`, `failure`,
  `monitor`, `frame_size`, `frame_rotation_degrees`, `stop`) and runs
  either a local pipeline or a `WorkerEngine`, so the session doesn't
  change.
- The GUI process keeps everything else: virtual display, transport, input
  injection, settings.

Cost: one pipe write per frame (~50 KB at 50 Mb/s, 120 fps; tens of µs),
~100–300 ms more at session start. Side benefit: a driver hang or crash in
capture/encode kills the worker, not the GUI.

### 4.3 Alternatives considered

- **Same exe with a `--media-worker` flag.** Inherits the exports, so on
  NVIDIA systems it would still be placed on the dGPU. Rejected.
- **Device on the iGPU inside a dGPU process.** Already used for WGC; DDA
  refuses it (DXGI lists the panel under the dGPU in that process).
- **Patching the driver's hybrid query at runtime** (as Sunshine does).
  Undocumented and fragile; rejected in v0.1 already.
- **Always use the worker.** Simpler (one path), but adds IPC and a second
  process for every user, while only hybrid laptops need it. The route list
  uses the worker only where in-process can't work.

### 4.4 Unknowns, and how the log settles them

We have no Windows 10 hybrid laptop. Assumptions the worker relies on:

- a process placed on the iGPU gets desktop duplication of the laptop panel
  on Windows 10 (Microsoft KB3019314 describes duplication failing only
  for a process on the other GPU);
- `UserGpuPreferences` places a process without exports where we ask.

Both are checked at runtime (worker reports its adapter; verification
captures a frame) and logged, so one log from #47 confirms or refutes them.

## 5. Session and transport

### 5.1 One writer, timeouts everywhere

- A single **outbound task** owns the socket's write half. Two inputs: a
  control channel (time-sync replies, telemetry, goodbye) that is always
  served first, and a video slot of depth 1–2 that keeps the newest frame
  (a dropped frame triggers a keyframe request to the engine).
- Every write has a timeout (2 s); a read-idle timeout (10 s; the tablet
  pings at 1 Hz) ends dead sessions. The tablet has 5 s to send
  `HELLO_ANDROID`; the PC's `HELLO_PC` waits for the engine, so the
  tablet side has no such timeout.
- `read_loop` never waits on a write. Today pen injection waits behind a
  video frame being written to a congested socket because time-sync replies
  take the shared writer lock (`session.rs:1423`).
- Time-sync `t3` is stamped by the outbound task right before the write.

### 5.2 Engine recovery inside the session

- When the engine fails mid-session (display changed, capture lost,
  encoder or media worker died, a panic), the session starts a new engine
  on the same display, sends `HELLO_PC` and `VIDEO_CONFIG` again, and the
  Android client replaces its decoder. The connection, the input and the
  virtual display survive, so Windows doesn't rearrange windows on every
  recovery.
- Only clients that send `HELLO_ANDROID.protocol_version` 2 or later
  (`CLIENT_PROTOCOL_STREAM_RESTART`) get this; older clients ignore a
  second `VIDEO_CONFIG`, so their session ends and they reconnect as
  before.
- At most 3 restarts a minute; the next failure ends the session with the
  engine's reason.
- Failures stay text: every kind gets the same treatment (restart within
  the budget), so a typed failure would only be branched on by the log.
- The encode thread runs under a guard that closes the packet queue and
  records the panic as the failure (a panic used to leave the queue open
  and the stream frozen with no error). `PENFLOW_FAULT_PANIC_AFTER=N`
  panics it once per process after N packets, to test recovery.

### 5.3 Transport and service lifetime

- The ADB transport lives as long as the service, not one session, and is
  opened again only when accepting fails; the device watcher is restarted
  when it exits.
- `accept` and every blocking engine/VDD call respond to Pause; blocking
  calls run on `spawn_blocking`.
- `Service::start` recovers from a task that ended by panic.

## 6. Latency

| Stage | Before | Now |
|---|---|---|
| Packet queue (engine → sender) | 8, drop oldest | 2, drop oldest; the frame pump skips to the next keyframe and asks for one |
| Per-frame hand-off | `spawn_blocking` per frame | one blocking frame-pump thread per stream |
| Packet copies on the PC | 4, plus an SPS scan and copy of every packet | 2 (encoder sample → `Vec`, `Vec` → message); only packets with an SPS are patched; the keyframe check reads the NAL headers before the first slice |
| Android decoder input queue | 8 | 3 |
| Keyframe requests (Android) | max 1 per 500 ms, later ones dropped (could wait a full GOP) | max 1 per 500 ms, a later one is sent when the window ends |
| Pen dispatch (Android) | vsync-batched | unbuffered for the pointer source class (Android 11+) |
| Pen message write (Android) | 3 writes + flush per sample | one write per message; queued pen samples go out in one write (up to 32) |
| Pen leave | held 50 ms on the tablet **and** on the PC | PC filter only for clients older than `CLIENT_PROTOCOL_REAL_LEAVE`; traces record the client's protocol so replay matches |

Not changed, with the reason:

- **Encoder VBV.** Setting `CODECAPI_AVEncCommonBufferSize` to two frames
  barely changes NVENC's keyframes (135 KB → 126 KB at 10 Mbps, 120 fps,
  against a two-frame budget of 21 KB), so it isn't set.
- **Virtual display start.** The topology is already applied until the
  monitor attaches; the 500 ms settle after it stays until it is measured
  on real hardware (a capture that fails on an unsettled output would
  move the session to a slower route). It costs time once per connect,
  not per frame.

## 7. Input

- **Mapping follows the arrangement**: one value holds the captured
  display's desktop rect and the virtual screen, sent to the read loop
  through a watch channel. A task checks the display's desktop corner and
  the virtual screen every 500 ms and updates the mapping when either
  moved. Before, an arrangement change that kept the resolution (moving a
  display, changing the primary) left the pen on the wrong spot until
  reconnect. Polling, not `WM_DISPLAYCHANGE`: the session has no window,
  and two cheap calls twice a second cost less than a hidden window and
  its message thread. A mode or rotation change already restarts the
  stream, which sends a new mapping.
- **Injector backend is visible and recoverable.** `Connected` reports
  VMulti or synthetic pen; injection errors are counted and rate-limited in
  the log; a VMulti write failure reopens the device or falls back to the
  synthetic pen. The synthetic pen device is only created when used.
- **Touch**: cap a batch at 10 contacts; keep `PRIMARY` on the first
  contact for the whole gesture.

## 8. Shell, installer, repository

- Settings commands that touch the OS (`save_settings`, `is_*_installed`)
  run off the UI thread; OS side effects are applied before the settings
  file is written.
- The GUI's "install VMulti" checks for an existing device node like the
  MSI does.
- One log file with levels; `debug.log` merges into `penflow.log`.
- Shared helpers: one key-name parser (core, used by GUI and sim), one
  Win32 module (`runas`, wide strings, `CREATE_NO_WINDOW`), protocol enums
  for pen phase and tool, `compile_hlsl` in `d3d11.rs`.
- Dead code removed (list in the review notes of each PR).
- `ARCHITECTURE.md` rewritten to match the code; `design.md` and
  `HANDOFF.md` move to `docs/history/` with a note; comments that narrate
  fixed issues are rewritten as statements of current behaviour.

Done in phase 7, with these changes of plan:

- `debug.log` is gone; everything goes to `penflow.log`. Levels were not
  added: each line names its component (`[session]`, `[route]`, …), and
  that has been enough to read a user's log.
- The shared Win32 module (`penflow_core::win`) has `hidden` and `wide_z`.
  The two elevation paths (the GUI's `run_elevated_wait`, the VDD helper)
  stay apart: they report different errors and wait differently, and
  neither can be tested without a UAC prompt.
- The GUI's "reinstall pen driver" runs `devcon update` when a VMulti
  device node already exists, so it no longer adds a second virtual pen.

## 9. Phases

Each phase is one PR, merged on green CI, verified as noted.

| # | PR | Verified by |
|---|---|---|
| 1 | This document | review |
| 2 | **Route selector, in-process**: facts (`QueryDisplayConfig` owner), candidates, verification, `routes.json`, structured log, codec fallback from `codec_caps`, removal of the process-wide capture statics | unit tests; host (single NVIDIA); Win11 GPU-P VM (DDA → WGC path); duplicate→extend regression test |
| 3 | **Media worker** (`penflow-media.exe`, `VideoSource`, placement, MSI) | host and VM with the worker forced; the #47 reporter's log |
| 4 | **Session reliability**: outbound task, timeouts, panic guard, in-session engine restart, persistent transport | headless simulator scenarios (stalled writer, dead peer, engine panic); VM |
| 5 | **Latency**: queue depths, copies, keyframe request coalescing, Android input dispatch and batching, leave-filter gating, VDD start waits | `capture_latency` example, HUD numbers before/after on the MovinkPad |
| 6 | **Input mapping and injector visibility** | unit tests (mapping update, touch primary and cap, VMulti fallback); MovinkPad. Moving a display mid-session is not yet checked end to end |
| 7 | **Cleanup and docs** | CI; read-through |

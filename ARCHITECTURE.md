# Architecture

How Penflow is put together today. The reasons behind the 0.3 shape
(routes, the media worker, session reliability, latency, input) are in
[`docs/redesign-0.3.md`](docs/redesign-0.3.md). The original design and
the bring-up notes are kept in [`docs/history/`](docs/history/); code
comments that cite `design.md §N` or `HANDOFF §N` refer to those.

## Layout

```
zpenflow/
├── crates/
│   ├── penflow-protocol/    # wire format: framing, message ids, payloads
│   ├── penflow-transport/   # Transport trait; ADB reverse tunnel
│   ├── penflow-core/        # capture, encode, routes, media worker, input injection
│   ├── penflow-server/      # one tablet session; VDD control; log file
│   └── penflow-sim/         # fake tablet, scenarios, trace replay (tests and triage)
├── apps/
│   ├── penflow-gui/         # Tauri 2 app: tray, settings, the accept loop
│   └── penflow-media/       # media worker exe (penflow_core::worker)
├── android/                 # tablet client (Kotlin)
├── installer/               # fetch scripts for bundled adb, VDD, VMulti
├── tools/                   # VDD settings, VM test rig, release, icons
└── docs/
```

| Crate | Does | Uses |
|---|---|---|
| `penflow-protocol` | Encode and decode every message; `CLIENT_PROTOCOL_*` versions. | — |
| `penflow-transport` | `Transport` trait; `AdbLocalAbstractTransport`, `DeviceWatcher`. | — |
| `penflow-core` | `Engine` (capture → convert → encode → packet queue), routes, the worker protocol, `InputModel` and the injectors. | `protocol` |
| `penflow-server` | `Session`: handshake, video, input, time sync, telemetry, restart, teardown. `VddController`. | `core`, `protocol`, `transport` |
| `penflow-sim` | Headless sessions and replays against the real session code. | `server`, `core`, `protocol` |
| `penflow-gui` | Settings, tray, and `Service`: the loop that keeps a transport and runs one session after another. | `server`, `core`, `transport` |

## Video: the engine and its routes

```
display ─► capture (DDA or WGC) ─► GPU convert / tone map ─► MF encoder ─► packet queue (2)
                                                                   │
                         session frame pump (blocking thread) ◄────┘
```

- **Route** = capture method × GPU. `route::candidates` lists the routes
  that can work for a display from a few facts: the adapter DXGI lists
  the display under in this process, the adapter that really drives it
  (`display_config`), and the GPU this process renders on.
  `EngineBuilder::start` tries them in order and keeps the first that
  delivers an encoded keyframe. A route that fails while streaming is
  demoted for that display setup.
- **Placement.** A route on another GPU runs in `penflow-media.exe`,
  pinned to that GPU through `UserGpuPreferences`; its packets come back
  over a pipe (`worker.rs`). The session sees the same `Engine` either way.
- **Encoder.** `EncoderBackend` / `EncodeSession` (`encoder/mod.rs`);
  Windows uses Media Foundation (`encoder/mf.rs`), HEVC first, H.264 when
  the tablet or the GPU can't. Packets carry `is_keyframe`; parameter sets
  are patched only when the packet has an SPS.
- **Packet queue** holds two packets and drops the oldest. The frame pump
  waits for the next keyframe after a drop.
- **Failure.** The encode thread runs under `catch_unwind`; a panic or a
  capture error becomes `Engine::failure()`, and the session decides what
  to do (below).

## A session

One TCP stream (the ADB reverse tunnel) per tablet connection.

```
            ┌──────────── read loop ───────────────┐
tablet ───► │ pen / touch → LeaveFilter → InputModel → InputSink (VMulti or synthetic pen, touch)
            │ time sync, keyframe requests, pings  │
            └──────────────────────────────────────┘
            ┌──────────── Outbound (one writer task) ┐
tablet ◄─── │ control first (handshake, time sync,   │ ◄── telemetry pump
            │ telemetry, goodbye), then one video    │ ◄── frame pump
            │ frame slot; 2 s deadline per write     │
            └────────────────────────────────────────┘
```

1. **Hello.** The tablet sends `HELLO_ANDROID` within 5 s or the session
   ends. Its `protocol_version` decides what the PC may send (stream
   restart, real leave events).
2. **Display.** In Extend mode the session enables the virtual display
   (VDD) at the tablet's size and captures it; in Duplicate mode it
   captures the chosen monitor.
3. **Stream.** Start the engine, wait for a keyframe, send `HELLO_PC`,
   `VIDEO_CONFIG` and the first frame, then run the pumps.
4. **Restart.** If the engine fails and the tablet speaks protocol 2 or
   later, the session starts a new engine and sends `HELLO_PC` and
   `VIDEO_CONFIG` again; the tablet replaces its decoder. At most three
   restarts a minute.
5. **End.** Read idle for 10 s, a failed or stuck write, EOF, an engine
   failure that can't restart, or `Finish` from the GUI. Every exit sends
   `PC_GOODBYE` (an `adb reverse` connection doesn't pass the FIN on),
   waits for the writer, stops the engine and disables the VDD.

### Input

- `InputModel` turns pen and touch events into `OsAction`s: buttons and
  their bindings, eraser, hover and contact, touch contacts with a stable
  primary. It has no OS calls, so it is unit tested.
- `InputSink` applies them. The pen goes to VMulti (a HID digitizer,
  sub-pixel) when its driver is there, else to a synthetic pointer device
  created on first use; a VMulti write that fails reopens the device once,
  then falls back. The `Connected` event names the backend in use.
- The mapping from tablet coordinates to the desktop lives in a watch
  channel; a task checks the display's position every 500 ms, so moving a
  display or changing the primary moves the pen with it.
- `LeaveFilter` holds a `leave` for 50 ms for old clients (protocol 0)
  that send one right before every touch-down.

## The GUI service

`Service` keeps one ADB transport and accepts sessions on it one at a
time. `DeviceWatcher` follows `adb track-devices`, restarts it if it dies,
and reapplies the reverse rule when a tablet appears. The transport is
rebuilt only when accept itself fails. Stopping the service tells the
session to finish and waits up to 7 s for it.

Logs: `%APPDATA%\Penflow\logs\penflow.log` (stderr; the previous five
are kept as `penflow.1.log` …). `PENFLOW_INPUT_TRACE=<file>` also records
the session's input to a trace that `penflow-sim replay` plays back.

## Transport

```rust
#[async_trait]
pub trait Transport: Send + Sync {
    async fn accept(&self) -> io::Result<TransportStream>;
    async fn shutdown(&self) -> io::Result<()>;
}
```

`TransportStream` carries the read and write halves and a peer label.
Another link (raw USB, Wi-Fi) is a new file in `penflow-transport` plus
the Android side; nothing else changes.

## Testing

- Unit tests in every crate (`cargo test --workspace`), including the
  input model and the protocol.
- `penflow-sim`: headless sessions against a fake tablet, scripted
  scenarios, and replay of recorded traces. The tests marked `#[ignore]`
  need a GPU or the media worker.
- `tools/vm`: a Hyper-V VM for real injection, GPU partitioning and
  display layouts, without touching the host desktop.

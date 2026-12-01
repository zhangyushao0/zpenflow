# penflow-sim

Test harness for Penflow's input path. Nothing here injects into the live
desktop unless you explicitly ask for `--live` (and set
`PENFLOW_LIVE_INJECT=1`), which is meant for the test VM only.

## Layers

| Layer | Where | What it covers |
|---|---|---|
| State machine | `penflow-core/src/inject/model.rs` + `model_tests.rs` | Pen buttons, proximity, eraser, touch: sample sequence in, exact OS action list out |
| Headless session | `tests/headless_session.rs` | Fake tablet → loopback TCP → real `Session` (screen-off) → recording sink |
| Trace replay | `penflow-sim replay` | A trace recorded on a real machine, pushed through the same pipeline offline |
| Live (VM) | `penflow-sim serve --live` + `drive` | Real `SendInput` / synthetic pointer / VMulti, observed by Windows and apps |

## Recording a trace (for bug reports)

Set `PENFLOW_INPUT_TRACE` as a user environment variable (so it also reaches
the elevated copy Penflow relaunches through its scheduled task), restart
Penflow, reproduce the bug, then remove the variable:

```powershell
setx PENFLOW_INPUT_TRACE "$env:USERPROFILE\Desktop\penflow-trace.jsonl"
# quit Penflow fully (tray icon → Quit), start it again, reproduce the bug
reg delete HKCU\Environment /v PENFLOW_INPUT_TRACE /f
```

The file holds every frame the tablet sent plus the monitor geometry.

## CLI

```text
penflow-sim replay <trace.jsonl> [--synthetic] [--no-touch] [--bind SLOT=SPEC]...
penflow-sim serve [--port N] [--live] [--synthetic] [--trace out.jsonl] [--bind SLOT=SPEC]...
penflow-sim drive <host:port> <script.json | trace.jsonl> [--realtime]
```

`--bind` uses the user's button settings: `1=mouse:middle`, `2=hold:ctrl+shift`,
`3=tap:e`, `1=none`, `1=eraser`. Unset slots keep the defaults (hold Ctrl,
hold Shift, tap E). `--synthetic` models a machine without VMulti.

Example, all in the background:

```powershell
cargo run -p penflow-sim -- serve --port 47811 --bind 1=mouse:middle
cargo run -p penflow-sim -- drive 127.0.0.1:47811 crates/penflow-sim/scenarios/issue49-middle-button-leave.json
```

## Scenario scripts

JSON arrays of steps; see `src/script.rs` for the format and `scenarios/`
for the issue reproductions.

# Contributing

Thanks for helping. Bug reports with enough detail to reproduce them are as valuable as code: the [bug report form](../../issues/new?template=bug_report.yml) asks for what we need.

## Reporting a bug

Open an issue with the bug report form. What helps most:

- **Versions and hardware**: Penflow on the PC and on the tablet, Windows, the GPU(s) (both, on laptops with integrated + dedicated graphics), the tablet model and Android version.
- **The log file** (Penflow 0.1.5 and later): `%APPDATA%\Penflow\logs\penflow.log`. The previous five runs are kept as `penflow.1.log` … `penflow.5.log`.
- **For pen or touch problems, an input trace.** It records exactly what the tablet sent, so we can replay the session:

  ```powershell
  $env:PENFLOW_INPUT_TRACE = "$env:USERPROFILE\Desktop\penflow-trace.jsonl"
  & "C:\Program Files\Penflow\penflow-gui.exe"
  ```

  Reproduce the problem, quit Penflow, and attach the file. It contains only pen/touch coordinates and button states. Maintainers replay it with `penflow-sim replay <trace>` (see `crates/penflow-sim`).
- **For drawing apps**: which app, and its tablet API setting. Penflow's pen is a Windows Ink device. In Krita, for example, *Settings → Configure Krita → Tablet settings → Tablet Input API* should be *Windows 8+ Pointer Input*; on WinTab Krita gets mouse emulation without pressure.

## Building

### PC side (Windows)

- Rust stable (`rustup`), Node.js 20, Microsoft Edge WebView2 (preinstalled on Windows 10 1809+ and Windows 11).
- For installers: Tauri CLI, `cargo install tauri-cli --version "^2.0" --locked`.

`penflow-gui` embeds the web UI and declares the drivers and adb as bundle resources. Tauri checks those at compile time, so stage them once before the first build:

```powershell
./installer/fetch-vdd.ps1
./installer/fetch-adb.ps1
./installer/fetch-vmulti.ps1
cd apps/penflow-gui/ui; npm ci; npm run build; cd ../../..
cargo build --workspace
```

Run the GUI with `cargo tauri dev` from `apps/penflow-gui/src-tauri`. A release build writes its diagnostics to the log file above, because it has no console.

### Android app

JDK 17 and the Android SDK (platform 34). Point `android/local.properties` at the SDK (`sdk.dir=…`) or set `ANDROID_HOME`.

```powershell
cd android
./gradlew testDebugUnitTest assembleDev
adb install -r app/build/outputs/apk/dev/app-dev.apk
```

The `dev` build type installs as `dev.penflow.dev`, next to an installed release app, so you can compare the two on one tablet.

## Tests

Different kinds of bugs need different kinds of tests:

| Layer | What | How |
|---|---|---|
| Unit / model | Protocol, input state machine (`inject::model`), leave filter, retry policy, adb parsing… Pure code; no GPU, no desktop. | `cargo test --workspace` |
| Headless session | A fake tablet (`penflow-sim`) talks to a real session over loopback TCP; the injector records instead of injecting. | part of `cargo test --workspace` |
| Android JVM | Pen capture decoding, protocol, codec selection | `./gradlew testDebugUnitTest` |
| Hardware | D3D11, desktop duplication, hardware encoders | `cargo test -p penflow-core -- --ignored` |
| Live Windows + apps | Real input through VMulti, button bindings, Krita stroke loss (#48), on a GPU-backed Hyper-V VM | `tools/vm/` (see its README) |
| Device | adb reconnect / multiple devices (`PENFLOW_ADB_DEVICE_TEST=1`, `#[ignore]` tests in `penflow-transport`), the Android app on a tablet | a tablet on USB |

Fix a bug by first writing a test that fails because of it, at the lowest layer that can show it.

## Pull requests

- Branch from `main`; name it after what it does (`fix/adb-replug`, `feat/…`, `test/…`, `docs/…`).
- Commit messages: `type(scope): summary` (`fix(adb): …`, `test(vm): …`), and a body that explains why.
- Each commit should build and pass on its own.
- `cargo fmt`, `cargo clippy -D warnings` and the tests must pass; CI runs them for the PC side and the Android app, and `main` only accepts PRs with a green CI.
- In the PR description, say how you verified the change, and what you could not verify (e.g. "not tried on a hybrid-GPU laptop").
- Keep compatibility in mind: users update the PC app and the Android app separately. A newer PC side must keep working with an older app and the other way round. `HELLO_ANDROID.protocol_version` is how one side learns what the other supports.

## Conventions

- `cargo fmt --all` is the formatter; `cargo clippy -- -D warnings` is the lint bar.
- Code, comments, docs and commit messages are in English. Issues can be in English or Chinese.
- Design: [`ARCHITECTURE.md`](ARCHITECTURE.md), [`docs/redesign-0.3.md`](docs/redesign-0.3.md); older notes in [`docs/history/`](docs/history/).

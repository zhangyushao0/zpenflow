# Test VM

Live tests run in one Hyper-V VM with a partition of the host GPU. It covers
what unit tests can't: real Windows input through VMulti, the hardware
encoder, display changes (rotation, unplugging), and drawing apps (Krita)
rendering on the GPU. Everything runs in the VM's own desktop, so the host's
screen, mouse and pen stay free. Nothing here needs elevation once you're in
Hyper-V Administrators.

**Capture in the VM uses Windows.Graphics.Capture.** Desktop duplication
(DDA) doesn't work under the GPU partition: every duplication loses access
within milliseconds (about 1000 `DXGI_ERROR_ACCESS_LOST` a second, on every
output) and no frame arrives. Penflow notices that and switches to its
Windows.Graphics.Capture fallback after about 50 ms (`[capture] ... switching
to Windows.Graphics.Capture` in the log), so streams from the VM show the
real picture. To check the DDA path itself, use a real machine.
`crates/penflow-core/examples/dda_probe.rs` shows what duplication does on
each output.

## One-time setup

1. `Grant-HyperVAccess.ps1` (one UAC prompt): adds you to Hyper-V
   Administrators. Sign out and in once.
2. `New-PenflowTestVM.ps1`: unattended Windows 11 install. It also installs
   VMulti and Krita and registers the job runner. This leaves the
   checkpoints `installed` and `provisioned`. It needs the Windows 11 ISO
   and Krita installer under `<root>\iso` and `<root>\downloads` (root
   defaults to `%USERPROFILE%\penflow-vm`).
3. `Enable-PenflowVMGpu.ps1`: copies the host GPU driver into the guest and
   attaches a GPU partition. Run it again after a host GPU driver update.
   With the partition attached the VM can't apply checkpoints;
   `Enable-PenflowVMGpu.ps1 -Remove` detaches it.

## Running tests

| Script | What it checks |
|---|---|
| `Invoke-PenflowVMTest.ps1` | `crates/penflow-sim/scenarios/vm-suite.json`: pen/button scenarios through VMulti and the synthetic pointer, observed by `penflow-probe` (held keys, stray clicks, pointer downs). A case fails if no pen input reached Windows at all. |
| `Invoke-PenflowKritaTest.ps1` | Plays a scenario or recorded trace into Krita and counts the strokes on the exported canvas (#48). `-TabletApi windowsink\|wintab`, `-NoLeaveFilter` (behave like the released PC side), `-Repeat N`. Images and results land in `<root>\results`. |
| `Measure-StrokeWidth.ps1` | Stroke thickness along a stroke. With `scenarios/pressure-ramp.json` this shows whether the app really gets pen pressure. |
| `guest/Show-TestPattern.ps1` | Covers a display (`-Device \\.\DISPLAYn`) with coloured corners and a running counter, to see orientation and liveness in a capture. With the pattern showing, `capture_check.exe \\.\DISPLAYn` (`crates/penflow-core/examples/capture_check.rs`) captures that display the way the engine does and checks the four corner colours. `PENFLOW_CAPTURE=dda\|wgc` forces a backend. |
| `route_check.exe` | `crates/penflow-core/examples/route_check.rs`. Starts the engine on a display (`route_check [\\.\DISPLAYn] [seconds]`) twice in one process and prints the route it chose; the `[route]` lines list every route tried and why it failed. |
| `guest/Set-MonitorLayout.ps1` | Run in the guest (through `Invoke-GuestInteractive`) to move the second display `-Side Left\|Right\|Above` the primary, rotate it (`-Rotation 0\|90\|180\|270`) or change its resolution (`-Width`/`-Height`; the virtual display only offers the modes in its `vdd_settings.xml`). Needs a second display, e.g. the virtual display driver. With the second display left of or above the primary, `Invoke-PenflowVMTest.ps1 -Backend vmulti` checks that the pen lands on the target monitor; before the fix for #64 it landed one monitor to the left and no pen input reached the probe. |

Hardware tests (`cargo test -p penflow-core -- --include-ignored`, and
`video_session_streams_frames` in `penflow-sim`) can run in the guest too: build them with `+crt-static` (see `Build-PenflowSimForVM` in
`PenflowVM.Common.ps1`), copy the test binary over, and run it through
`Invoke-GuestInteractive`.

## Things that cost time before

- Krita reads its tablet API from **kritadisplayrc** (`useWin8PointerInput`
  under `[General]`), not kritarc. On WinTab, the VMulti pen reaches Krita
  only through Windows' mouse emulation: no pressure, different bugs.
- Don't trust an event counter alone; check pressure with the ramp.
- Without a GPU the #48 stroke loss doesn't reproduce. With the GPU
  partition it does, reliably.
- The job runner's console window and Krita's "Recover Files" dialog can
  sit on top of the canvas. The Krita runner handles both; a run that
  can't put Krita in front fails instead of reporting 0 strokes.
- To test the lock screen: lock with `rundll32.exe user32.dll,LockWorkStation`
  inside `Invoke-GuestInteractive`. Unlocking needs SYSTEM: a scheduled task
  running `cmd /c tsdiscon 1 & timeout /t 2 & tscon 1 /dest:console` as
  SYSTEM (registered over PowerShell Direct, then `Start-ScheduledTask`).
  `tscon` with `/password:` is rejected. The disconnect/reconnect also stops
  Windows.Graphics.Capture sessions; Penflow restarts WGC when the desktop
  comes back.

## Windows 10 VM

Some bugs only show on Windows 10 (#47: `SetDisplayConfig` rejects flags
that Windows 11 accepts). A second VM runs Windows 10 22H2:

```powershell
.\New-PenflowTestVM.ps1 -VmName penflow-win10 -IsoPath <Windows 10 Enterprise evaluation ISO> -Width 1920 -Height 1080
```

Install the release MSI in it over PowerShell Direct (`msiexec /i ... /qn`).

- To reproduce "the virtual display never joins the desktop", make Windows
  remember "PC screen only" first: with the virtual display enabled, call
  `SetDisplayConfig(0, NULL, 0, NULL, SDC_APPLY | SDC_TOPOLOGY_INTERNAL)`,
  then disable it. The next enable leaves the new monitor detached until
  something extends the desktop.
- `pnputil /enable-device` can fail there with "device is not connected";
  use Penflow's `vdd\devcon.exe enable @ROOT\DISPLAY\0000`.
- A GPU partition from a Windows 11 host shows the GPU in the guest, but
  `D3D11CreateDevice` fails on it (E_FAIL), so capture and encoding can't
  be tested in the Windows 10 VM. Display topology and the virtual display
  driver can. Without the partition the virtual display runs on the
  Microsoft Basic Render Driver, which Penflow skips as a software adapter.
- Two VMs with GPU partitions need more memory than the host may have free
  (static memory); shut the other one down first.

# Test VM

Live tests run in one Hyper-V VM with a partition of the host GPU. It covers
what unit tests can't: real Windows input through VMulti, the hardware
encoder, display changes (rotation, unplugging), and drawing apps (Krita)
rendering on the GPU. Everything runs in the VM's own desktop, so the host's
screen, mouse and pen stay free. Nothing here needs elevation once you're in
Hyper-V Administrators.

**Limitation: desktop duplication delivers no frames in the VM.**
`DuplicateOutput` succeeds on every output (the Hyper-V display and the
virtual display driver), but `AcquireNextFrame` only ever times out, even
with a changing window on screen. A stream from the VM is the black keepalive
frame, so check picture content on a real machine. The VM still exercises
the capture code paths: mode-change and unplug detection, reinit, and the
encoder.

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
| `guest/Show-TestPattern.ps1` | Covers a display (`-Device \\.\DISPLAYn`) with coloured corners and a running counter, to see orientation and liveness in a capture. |
| `guest/Set-MonitorLayout.ps1` | Run in the guest (through `Invoke-GuestInteractive`) to move the second display `-Side Left\|Right\|Above` the primary, rotate it (`-Rotation 0\|90\|180\|270`) or change its resolution (`-Width`/`-Height`; the virtual display only offers the modes in its `vdd_settings.xml`). Needs a second display, e.g. the virtual display driver. With the second display left of or above the primary, `Invoke-PenflowVMTest.ps1 -Backend vmulti` checks that the pen lands on the target monitor; before the fix for #64 it landed one monitor to the left and no pen input reached the probe. |

Hardware tests (`cargo test -p penflow-core -- --include-ignored`) can run in
the guest too: build them with `+crt-static` (see `Build-PenflowSimForVM` in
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

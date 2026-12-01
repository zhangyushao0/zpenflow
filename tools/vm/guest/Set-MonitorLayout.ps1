<#
.SYNOPSIS
    In the test VM: change the secondary display for multi-monitor and
    display-change tests, then print the resulting layout.

.PARAMETER Side
    Place the secondary display Left, Right or Above the primary.
.PARAMETER Rotation
    Rotate the secondary display: 0, 90, 180 or 270 degrees.
.PARAMETER Width
    New resolution (with -Height) for the secondary display, in its
    unrotated orientation.
#>
param(
    [ValidateSet('Left', 'Right', 'Above')][string]$Side,
    [ValidateSet(0, 90, 180, 270)][int]$Rotation = -1,
    [int]$Width,
    [int]$Height
)
$ErrorActionPreference = 'Stop'
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class PenflowDisp {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct DEVMODE { [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName; public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra; public int dmFields; public int dmPositionX, dmPositionY; public int dmDisplayOrientation, dmDisplayFixedOutput; public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName; public short dmLogPixels; public int dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency, dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2, dmPanningWidth, dmPanningHeight; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern bool EnumDisplaySettings(string dev, int mode, ref DEVMODE dm);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int ChangeDisplaySettingsEx(string dev, ref DEVMODE dm, IntPtr hwnd, int flags, IntPtr param);
}
'@
$DM_POSITION = 0x20; $DM_ORIENTATION = 0x80; $DM_PELSWIDTH = 0x80000; $DM_PELSHEIGHT = 0x100000
$CDS_UPDATEREGISTRY = 0x1
Add-Type -AssemblyName System.Windows.Forms
$all = foreach ($scr in [System.Windows.Forms.Screen]::AllScreens) {
    $dm = New-Object PenflowDisp+DEVMODE; $dm.dmSize = [Runtime.InteropServices.Marshal]::SizeOf($dm)
    if (-not [PenflowDisp]::EnumDisplaySettings($scr.DeviceName, -1, [ref]$dm)) { throw "EnumDisplaySettings failed for $($scr.DeviceName)" }
    [pscustomobject]@{ Name = $scr.DeviceName; Primary = $scr.Primary; Mode = $dm }
}
$primary = $all | Where-Object Primary | Select-Object -First 1
$other = $all | Where-Object { -not $_.Primary } | Select-Object -First 1
if (-not $other) { throw 'only one attached display' }
$m = $other.Mode
$m.dmFields = 0
# Current size in the unrotated orientation (DEVMODE reports it rotated).
$rotatedNow = $m.dmDisplayOrientation % 2 -eq 1
$nativeW = if ($rotatedNow) { $m.dmPelsHeight } else { $m.dmPelsWidth }
$nativeH = if ($rotatedNow) { $m.dmPelsWidth } else { $m.dmPelsHeight }
if ($Width -and $Height) { $nativeW = $Width; $nativeH = $Height }
$orient = if ($Rotation -ge 0) { $Rotation / 90 } else { $m.dmDisplayOrientation }
if ($Rotation -ge 0 -or ($Width -and $Height)) {
    $m.dmDisplayOrientation = $orient
    $m.dmPelsWidth = if ($orient % 2 -eq 1) { $nativeH } else { $nativeW }
    $m.dmPelsHeight = if ($orient % 2 -eq 1) { $nativeW } else { $nativeH }
    $m.dmFields = $m.dmFields -bor $DM_ORIENTATION -bor $DM_PELSWIDTH -bor $DM_PELSHEIGHT
}
if ($Side) {
    $m.dmFields = $m.dmFields -bor $DM_POSITION
    switch ($Side) {
        'Left' { $m.dmPositionX = -$m.dmPelsWidth; $m.dmPositionY = 0 }
        'Right' { $m.dmPositionX = $primary.Mode.dmPelsWidth; $m.dmPositionY = 0 }
        'Above' { $m.dmPositionX = 0; $m.dmPositionY = -$m.dmPelsHeight }
    }
}
if ($m.dmFields -ne 0) {
    $r = [PenflowDisp]::ChangeDisplaySettingsEx($other.Name, [ref]$m, [IntPtr]::Zero, $CDS_UPDATEREGISTRY, [IntPtr]::Zero)
    if ($r -ne 0) { throw "ChangeDisplaySettingsEx failed: $r" }
}
foreach ($d in $all) {
    $dm = New-Object PenflowDisp+DEVMODE; $dm.dmSize = [Runtime.InteropServices.Marshal]::SizeOf($dm)
    $null = [PenflowDisp]::EnumDisplaySettings($d.Name, -1, [ref]$dm)
    "{0} primary={1} {2}x{3} at ({4},{5}) rotation={6}" -f $d.Name, $d.Primary, $dm.dmPelsWidth, $dm.dmPelsHeight, $dm.dmPositionX, $dm.dmPositionY, ($dm.dmDisplayOrientation * 90)
}

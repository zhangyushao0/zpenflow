<#
.SYNOPSIS
    In the test VM: put the secondary display at a given position relative to
    the primary (e.g. -Left to place it left of the primary), for
    multi-monitor input tests. Prints the resulting layout.
#>
param([ValidateSet('Left', 'Right', 'Above')][string]$Side = 'Left')
$ErrorActionPreference = 'Stop'
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class PenflowDisp {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct DISPLAY_DEVICE { public int cb; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string DeviceName; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceString; public int StateFlags; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceID; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceKey; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct DEVMODE { [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName; public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra; public int dmFields; public int dmPositionX, dmPositionY; public int dmDisplayOrientation, dmDisplayFixedOutput; public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate; [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName; public short dmLogPixels; public int dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency, dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2, dmPanningWidth, dmPanningHeight; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern bool EnumDisplayDevices(string dev, int i, ref DISPLAY_DEVICE dd, int flags);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern bool EnumDisplaySettings(string dev, int mode, ref DEVMODE dm);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int ChangeDisplaySettingsEx(string dev, ref DEVMODE dm, IntPtr hwnd, int flags, IntPtr param);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int ChangeDisplaySettingsEx(string dev, IntPtr dm, IntPtr hwnd, int flags, IntPtr param);
}
'@
$DM_POSITION = 0x20; $CDS_UPDATEREGISTRY = 0x1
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
$m.dmFields = $DM_POSITION
switch ($Side) {
    'Left' { $m.dmPositionX = -$m.dmPelsWidth; $m.dmPositionY = 0 }
    'Right' { $m.dmPositionX = $primary.Mode.dmPelsWidth; $m.dmPositionY = 0 }
    'Above' { $m.dmPositionX = 0; $m.dmPositionY = -$m.dmPelsHeight }
}
$r = [PenflowDisp]::ChangeDisplaySettingsEx($other.Name, [ref]$m, [IntPtr]::Zero, $CDS_UPDATEREGISTRY, [IntPtr]::Zero)
if ($r -ne 0) { throw "ChangeDisplaySettingsEx failed: $r" }
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Screen]::AllScreens | ForEach-Object { "{0} primary={1} bounds={2}" -f $_.DeviceName, $_.Primary, $_.Bounds }

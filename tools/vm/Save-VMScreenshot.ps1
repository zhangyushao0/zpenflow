<#
.SYNOPSIS
    Save the test VM's current console screen to a PNG (no vmconnect needed).
    Needs Hyper-V Administrators (or an elevated shell).
#>
param(
    [string]$VmName = 'penflow-test',
    [string]$Path = (Join-Path $env:USERPROFILE 'penflow-vm\screen.png'),
    [int]$Width = 1280,
    [int]$Height = 720
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$vm = Get-CimInstance -Namespace root\virtualization\v2 -ClassName Msvm_ComputerSystem -Filter "ElementName='$VmName'"
$svc = Get-CimInstance -Namespace root\virtualization\v2 -ClassName Msvm_VirtualSystemManagementService
$vssd = Get-CimAssociatedInstance -InputObject $vm -ResultClassName Msvm_VirtualSystemSettingData |
    Where-Object { $_.VirtualSystemType -eq 'Microsoft:Hyper-V:System:Realized' }
$r = Invoke-CimMethod -InputObject $svc -MethodName GetVirtualSystemThumbnailImage -Arguments @{
    TargetSystem = $vssd; WidthPixels = [uint16]$Width; HeightPixels = [uint16]$Height
}
$raw = [byte[]]$r.ImageData   # RGB565
$bmp = [System.Drawing.Bitmap]::new($Width, $Height, [System.Drawing.Imaging.PixelFormat]::Format16bppRgb565)
$data = $bmp.LockBits([System.Drawing.Rectangle]::new(0, 0, $Width, $Height),
    [System.Drawing.Imaging.ImageLockMode]::WriteOnly, $bmp.PixelFormat)
for ($y = 0; $y -lt $Height; $y++) {
    [System.Runtime.InteropServices.Marshal]::Copy($raw, $y * $Width * 2, [IntPtr]($data.Scan0.ToInt64() + $y * $data.Stride), $Width * 2)
}
$bmp.UnlockBits($data)
$bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
"saved $Path ($((Get-VM -Name $VmName).State), uptime $((Get-VM -Name $VmName).Uptime))"

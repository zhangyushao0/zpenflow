<#
.SYNOPSIS
    Give the Penflow test VM a partition of the host GPU (GPU-P), so capture,
    the hardware encoder and GPU-rendered apps (Krita) can be tested in the
    VM instead of on the desktop.

.DESCRIPTION
    No elevation needed (Hyper-V Administrators is enough). Steps:
    1. copy the host's display driver package (the DriverStore folder the
       GPU is using, plus System32\nv*) into the guest's HostDriverStore
       over PowerShell Direct; the guest picks it up for the paravirtual
       GPU on the next boot;
    2. shut the VM down, switch to static memory (GPU-P needs it), turn off
       checkpoints and saved state (not supported with GPU-P), set the MMIO
       space, add the GPU partition adapter, start it again.

    Run it again after updating the host GPU driver: the guest must use the
    same driver version as the host.

    A VM with a GPU partition cannot apply checkpoints. -Remove detaches the
    adapter (and restores dynamic memory) so checkpoints can be applied
    again; run without it afterwards to re-attach.

    Verified on an RTX 5070 host (driver 32.0.16.2101): in the guest the
    penflow-core hardware tests pass 79/79 (D3D11, desktop duplication,
    NVENC HEVC/H.264, the full pipeline), and Krita renders through ANGLE on
    the RTX 5070 with Windows Ink pen pressure.
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [string]$VmName = 'penflow-test',
    [long]$MemoryBytes = 6GB,
    [switch]$SkipDriverCopy,
    [switch]$Remove
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'PenflowVM.Common.ps1')

if ($Remove) {
    Stop-VM -Name $VmName -Force
    Get-VMGpuPartitionAdapter -VMName $VmName | Remove-VMGpuPartitionAdapter
    Set-VM -Name $VmName -DynamicMemory -CheckpointType Standard -AutomaticStopAction Save
    Write-Host "[gpu] adapter removed; checkpoints usable again"
    return
}

if (-not (Get-VMHostPartitionableGpu)) { throw 'This host has no partitionable GPU (GPU-P).' }
$cred = Get-PenflowGuestCredential -Root $Root

if (-not $SkipDriverCopy) {
    # The driver package the host GPU actually uses.
    $gpu = Get-CimInstance Win32_VideoController |
        Where-Object { $_.InstalledDisplayDrivers -like '*DriverStore*' -and $_.Name -notmatch 'Virtual|Remote|Basic' } |
        Select-Object -First 1
    if (-not $gpu) { throw 'Could not find the host GPU driver in the DriverStore.' }
    $pkg = Split-Path (($gpu.InstalledDisplayDrivers -split ',')[0])
    Write-Host "[gpu] $($gpu.Name): copying $pkg into the guest"
    if ((Get-VM $VmName).State -ne 'Running') { Start-VM $VmName }
    Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 10 -Script { $true }
    $s = New-PSSession -VMName $VmName -Credential $cred
    try {
        $name = Split-Path $pkg -Leaf
        Invoke-Command -Session $s -ArgumentList $name {
            param($n)
            $dir = 'C:\Windows\System32\HostDriverStore\FileRepository'
            New-Item -ItemType Directory -Force $dir | Out-Null
            # Older copies would make the guest pick a mismatched driver.
            Get-ChildItem $dir -Directory -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
        }
        Copy-Item -ToSession $s -Path $pkg -Destination 'C:\Windows\System32\HostDriverStore\FileRepository\' -Recurse -Force
        $vendorPrefix = if ($gpu.Name -match 'NVIDIA') { 'nv*' } elseif ($gpu.Name -match 'AMD|Radeon') { 'amd*' } else { 'ig*' }
        Get-ChildItem C:\Windows\System32 -Filter $vendorPrefix -File | ForEach-Object {
            Copy-Item -ToSession $s -Path $_.FullName -Destination "C:\Windows\System32\$($_.Name)" -Force
        }
    } finally { Remove-PSSession $s }
}

Stop-VM -Name $VmName -Force
Set-VM -Name $VmName -StaticMemory -MemoryStartupBytes $MemoryBytes -AutomaticStopAction TurnOff `
    -CheckpointType Disabled -GuestControlledCacheTypes $true -LowMemoryMappedIoSpace 1GB -HighMemoryMappedIoSpace 32GB
if (-not (Get-VMGpuPartitionAdapter -VMName $VmName)) { Add-VMGpuPartitionAdapter -VMName $VmName }
# Partition shares are relative to 1e9; these are the commonly used values.
$max = 100000000; $min = 80000000
Set-VMGpuPartitionAdapter -VMName $VmName `
    -MinPartitionVRAM $min -MaxPartitionVRAM $max -OptimalPartitionVRAM $max `
    -MinPartitionEncode $min -MaxPartitionEncode $max -OptimalPartitionEncode $max `
    -MinPartitionDecode $min -MaxPartitionDecode $max -OptimalPartitionDecode $max `
    -MinPartitionCompute $min -MaxPartitionCompute $max -OptimalPartitionCompute $max
Start-VM -Name $VmName
Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 10 -Script {
    [bool](Get-CimInstance Win32_VideoController | Where-Object { $_.Name -notmatch 'Hyper-V|Basic' -and $_.Status -eq 'OK' })
}
Invoke-Command -VMName $VmName -Credential $cred { Get-CimInstance Win32_VideoController | Select-Object Name, Status } |
    Format-Table Name, Status -AutoSize
Write-Host '[gpu] done'

<#
.SYNOPSIS
    Build the Penflow test VM: unattended Windows 11 install, VMulti driver,
    Krita, and a hook for running jobs in the guest's interactive desktop.

.DESCRIPTION
    Needs membership in "Hyper-V Administrators" (see Grant-HyperVAccess.ps1),
    not an elevated shell. Everything lives under -Root (default
    %USERPROFILE%\penflow-vm). Idempotent per stage: re-running skips what is
    already done, keyed off VM checkpoints.

    Stages:
      1. unattend ISO + Gen2 VM, unattended install, auto-logon   -> checkpoint 'installed'
      2. VMulti driver, Krita, interactive job runner             -> checkpoint 'provisioned'

    Guest credentials are generated here and stored DPAPI-encrypted in
    <Root>\guest-credential.xml (readable only by this Windows user).
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [string]$IsoPath = (Join-Path $env:USERPROFILE 'penflow-vm\iso\Win11_Enterprise_Eval_x64_en-US.iso'),
    [string]$VmName = 'penflow-test',
    [int]$Cpus = 4,
    [long]$MemoryStartupBytes = 2GB,
    [long]$MemoryMaxBytes = 8GB,
    [long]$DiskBytes = 80GB,
    [int]$Width = 2560,
    [int]$Height = 1440,
    [string]$KritaUrl = 'https://download.kde.org/stable/krita/5.1.4/krita-x64-5.1.4-setup.exe',
    [string]$VMultiDir = 'C:\Program Files\Penflow\vmulti'
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'PenflowVM.Common.ps1')

New-Item -ItemType Directory -Force -Path $Root | Out-Null
$cred = Get-PenflowGuestCredential -Root $Root -CreateIfMissing

# ---------------------------------------------------------------- stage 1
$vm = Get-VM -Name $VmName -ErrorAction SilentlyContinue
if ($vm -and -not (Get-VMSnapshot -VMName $VmName -Name 'installed' -ErrorAction SilentlyContinue)) {
    # A previous attempt never finished installing: start over.
    Write-Host "[vm] removing unfinished $VmName"
    Stop-VM -VM $vm -TurnOff -Force -ErrorAction SilentlyContinue
    $disks = Get-VMHardDiskDrive -VM $vm | Select-Object -ExpandProperty Path
    Remove-VM -VM $vm -Force
    $disks | ForEach-Object { Remove-Item $_ -Force -ErrorAction SilentlyContinue }
    $vm = $null
}
if (-not $vm) {
    if (-not (Test-Path $IsoPath)) { throw "Windows ISO not found: $IsoPath" }

    # Unattend ISO
    $unattendDir = Join-Path $Root 'unattend'
    Remove-Item -Recurse -Force $unattendDir -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $unattendDir | Out-Null
    $xml = Get-Content -Raw (Join-Path $PSScriptRoot 'autounattend.template.xml')
    $plain = $cred.GetNetworkCredential().Password
    $xml = $xml.Replace('{{PASSWORD}}', [System.Security.SecurityElement]::Escape($plain))
    Set-Content -Path (Join-Path $unattendDir 'autounattend.xml') -Value $xml -Encoding UTF8
    $unattendIso = Join-Path $Root 'unattend.iso'
    New-IsoFromFolder -Source $unattendDir -Destination $unattendIso -VolumeName 'UNATTEND'
    Remove-Item -Recurse -Force $unattendDir

    # VM
    $vmDir = Join-Path $Root 'vm'
    New-Item -ItemType Directory -Force -Path $vmDir | Out-Null
    $vhd = Join-Path $vmDir "$VmName.vhdx"
    Write-Host "[vm] creating $VmName"
    $vm = New-VM -Name $VmName -Generation 2 -MemoryStartupBytes $MemoryStartupBytes `
        -NewVHDPath $vhd -NewVHDSizeBytes $DiskBytes -Path $vmDir -SwitchName 'Default Switch'
    # Dynamic memory: the host may have little free RAM (e.g. WSL holding a
    # large share); the VM grows into whatever is available.
    Set-VM -VM $vm -ProcessorCount $Cpus -DynamicMemory -MemoryMinimumBytes 1GB `
        -MemoryMaximumBytes $MemoryMaxBytes -AutomaticCheckpointsEnabled $false `
        -CheckpointType Standard
    Set-VMFirmware -VM $vm -EnableSecureBoot On -SecureBootTemplate 'MicrosoftWindows'
    Set-VMVideo -VM $vm -ResolutionType Single -HorizontalResolution $Width -VerticalResolution $Height
    Enable-VMIntegrationService -VM $vm -Name 'Guest Service Interface'
    $dvd = Add-VMDvdDrive -VM $vm -Path $IsoPath -Passthru
    Add-VMDvdDrive -VM $vm -Path $unattendIso
    Set-VMFirmware -VM $vm -FirstBootDevice $dvd

    Write-Host '[vm] starting; pressing a key for the "boot from CD" prompt'
    Start-VM -VM $vm
    Send-VMKeyPresses -VmName $VmName -Seconds 40

    Write-Host '[vm] unattended install running (typically 15-30 min)'
    Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 90 `
        -Script { Test-Path 'C:\penflow\first-logon.done' }

    Get-VMDvdDrive -VMName $VmName | Remove-VMDvdDrive
    Remove-Item $unattendIso -ErrorAction SilentlyContinue
    Checkpoint-VM -Name $VmName -SnapshotName 'installed'
    Write-Host '[vm] install finished; checkpoint "installed"'
}

# ---------------------------------------------------------------- stage 2
if (-not (Get-VMSnapshot -VMName $VmName -Name 'provisioned' -ErrorAction SilentlyContinue)) {
    if ((Get-VM -Name $VmName).State -ne 'Running') { Start-VM -Name $VmName }
    Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 10 -Script { $true }

    $dl = Join-Path $Root 'downloads'
    New-Item -ItemType Directory -Force -Path $dl | Out-Null
    $kritaSetup = Join-Path $dl (Split-Path $KritaUrl -Leaf)
    if (-not (Test-Path $kritaSetup)) {
        Write-Host "[vm] downloading $KritaUrl"
        Invoke-WebRequest -Uri $KritaUrl -OutFile $kritaSetup -UseBasicParsing
    }
    if (-not (Test-Path (Join-Path $VMultiDir 'vmulti.inf'))) {
        throw "VMulti driver files not found in $VMultiDir (install Penflow, or run installer\fetch-vmulti.ps1 and pass -VMultiDir installer\vmulti-driver)"
    }

    Write-Host '[vm] copying provisioning payload'
    foreach ($f in Get-ChildItem $VMultiDir -File) {
        Copy-VMFile -Name $VmName -SourcePath $f.FullName -DestinationPath "C:\penflow\vmulti\$($f.Name)" `
            -CreateFullPath -FileSource Host -Force
    }
    Copy-VMFile -Name $VmName -SourcePath $kritaSetup -DestinationPath "C:\penflow\downloads\$(Split-Path $kritaSetup -Leaf)" `
        -CreateFullPath -FileSource Host -Force
    foreach ($f in Get-ChildItem (Join-Path $PSScriptRoot 'guest') -File) {
        Copy-VMFile -Name $VmName -SourcePath $f.FullName -DestinationPath "C:\penflow\$($f.Name)" `
            -CreateFullPath -FileSource Host -Force
    }

    Write-Host '[vm] provisioning guest'
    Invoke-Command -VMName $VmName -Credential $cred -ScriptBlock {
        & powershell -NoProfile -ExecutionPolicy Bypass -File C:\penflow\Provision.ps1
        if ($LASTEXITCODE -ne 0) { throw "Provision.ps1 exited $LASTEXITCODE" }
    }
    Checkpoint-VM -Name $VmName -SnapshotName 'provisioned'
    Write-Host '[vm] provisioned; checkpoint "provisioned"'
}
Write-Host "[vm] $VmName ready"

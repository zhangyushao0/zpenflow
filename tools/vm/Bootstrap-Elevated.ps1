#Requires -RunAsAdministrator
<#
.SYNOPSIS
    One elevated run that grants Hyper-V access to the current user and builds
    the test VM. Launch with:
        Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile -ExecutionPolicy Bypass -File tools\vm\Bootstrap-Elevated.ps1'
    Progress goes to %USERPROFILE%\penflow-vm\bootstrap.log.
#>
param([string]$Log = (Join-Path $env:USERPROFILE 'penflow-vm\bootstrap.log'))
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force -Path (Split-Path $Log) | Out-Null
Start-Transcript -Path $Log -Append | Out-Null
try {
    & (Join-Path $PSScriptRoot 'Grant-HyperVAccess.ps1')
    & (Join-Path $PSScriptRoot 'New-PenflowTestVM.ps1')
    Write-Host 'BOOTSTRAP OK'
} catch {
    Write-Host "BOOTSTRAP FAILED: $_"
    Write-Host $_.ScriptStackTrace
} finally {
    Stop-Transcript | Out-Null
}

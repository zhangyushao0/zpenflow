<#
.SYNOPSIS
    Pull diagnostics out of the test VM: the latest exported Krita canvases,
    the Krita harness log, Krita / probe outputs, and a console screenshot.
    Output: <Root>\diag\<timestamp>\
#>
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [string]$VmName = 'penflow-test',
    [int]$Latest = 6
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'PenflowVM.Common.ps1')
$cred = Get-PenflowGuestCredential -Root $Root
$out = Join-Path $Root ("diag\" + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Force -Path $out | Out-Null

& (Join-Path $PSScriptRoot 'Save-VMScreenshot.ps1') -VmName $VmName -Path (Join-Path $out 'screen.png') -Width 1280 -Height 720

$s = New-PSSession -VMName $VmName -Credential $cred
try {
    $files = Invoke-Command -Session $s -ArgumentList $Latest -ScriptBlock {
        param($n)
        $pngs = Get-ChildItem C:\penflow\out\*.png -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First $n
        $logs = Get-ChildItem C:\penflow\krita-harness.log, C:\penflow\job.log -ErrorAction SilentlyContinue
        @($pngs) + @($logs) | ForEach-Object { $_.FullName }
    }
    foreach ($f in $files) {
        Copy-Item -FromSession $s -Path $f -Destination (Join-Path $out (Split-Path $f -Leaf))
    }
    Invoke-Command -Session $s -ScriptBlock {
        'krita processes: ' + ((Get-Process krita -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Id) started $($_.StartTime)" }) -join '; ')
        'pykrita: ' + ((Get-ChildItem C:\Users\penflow\AppData\Roaming\krita\pykrita -Recurse -File | ForEach-Object { "$($_.FullName) $($_.LastWriteTime)" }) -join '; ')
        'kritarc python section: ' + ((Get-Content C:\Users\penflow\AppData\Local\kritarc -ErrorAction SilentlyContinue | Select-String -Pattern 'python|penflow|Win8Pointer') -join ' | ')
    } | Set-Content (Join-Path $out 'guest-state.txt')
} finally {
    Remove-PSSession $s
}
"diagnostics in $out"

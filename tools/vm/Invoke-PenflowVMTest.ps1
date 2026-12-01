<#
.SYNOPSIS
    Run the live input suite inside the Penflow test VM and check what
    Windows actually delivered.

.DESCRIPTION
    For each scenario in crates/penflow-sim/scenarios/vm-suite.json, and for
    each pen backend (VMulti, synthetic pointer):
      - start penflow-probe (records WM_POINTER / mouse / keyboard / held keys)
        in the guest's interactive desktop,
      - start `penflow-sim serve --live` with the scenario's bindings,
      - play the scenario with the fake tablet,
      - collect the probe log and check the expectations.

    Restores the 'provisioned' checkpoint first unless -NoRestore.
    Results: <Root>\results\<timestamp>\*.jsonl and summary.txt.
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [string]$VmName = 'penflow-test',
    [string[]]$Only,
    [ValidateSet('vmulti', 'synthetic', 'both')][string]$Backend = 'both',
    [switch]$NoRestore,
    [switch]$NoBuild
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'PenflowVM.Common.ps1')
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$cred = Get-PenflowGuestCredential -Root $Root

if (-not $NoBuild) {
    Write-Host '[test] building penflow-sim (release)'
    $null = Build-PenflowSimForVM -Repo $repo
}

# A VM with a GPU partition (Enable-PenflowVMGpu.ps1) can't apply checkpoints.
if (-not $NoRestore -and (Get-VMGpuPartitionAdapter -VMName $VmName)) {
    Write-Host '[test] VM has a GPU partition: not restoring the checkpoint'
    $NoRestore = $true
}
if (-not $NoRestore) {
    Write-Host '[test] restoring checkpoint "provisioned"'
    Restore-VMSnapshot -VMName $VmName -Name 'provisioned' -Confirm:$false
}
if ((Get-VM -Name $VmName).State -ne 'Running') { Start-VM -Name $VmName }
Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 10 -Script {
    # Desktop session up: the auto-logon user's explorer is running.
    [bool](Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue |
        Where-Object UserName -like '*penflow')
}

$bin = Join-Path $repo 'target\vm\release'
foreach ($exe in 'penflow-sim.exe', 'penflow-probe.exe') {
    Copy-VMFile -Name $VmName -SourcePath (Join-Path $bin $exe) -DestinationPath "C:\penflow\bin\$exe" `
        -CreateFullPath -FileSource Host -Force
}
$scenDir = Join-Path $repo 'crates\penflow-sim\scenarios'
foreach ($f in Get-ChildItem $scenDir -Filter *.json) {
    Copy-VMFile -Name $VmName -SourcePath $f.FullName -DestinationPath "C:\penflow\scenarios\$($f.Name)" `
        -CreateFullPath -FileSource Host -Force
}

$suite = Get-Content -Raw (Join-Path $scenDir 'vm-suite.json') | ConvertFrom-Json
if ($Only) { $suite = $suite | Where-Object { $Only -contains $_.name } }
$backends = if ($Backend -eq 'both') { 'vmulti', 'synthetic' } else { , $Backend }

$outDir = Join-Path $Root ("results\" + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$summary = @()

foreach ($case in $suite) {
    foreach ($be in $backends) {
        $id = "$($case.name)-$be"
        $binds = ($case.binds | ForEach-Object { "--bind $_" }) -join ' '
        $disable = if ($be -eq 'synthetic') { '1' } else { '0' }
        $cv = if ($null -ne $case.client_version) { $case.client_version } else { 1 }
        $job = @"
`$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force C:\penflow\out | Out-Null
`$probeOut = 'C:\penflow\out\$id.probe.jsonl'
`$env:PENFLOW_LIVE_INJECT = '1'
`$env:PENFLOW_DISABLE_VMULTI = '$disable'
`$probe = Start-Process C:\penflow\bin\penflow-probe.exe -ArgumentList "`$probeOut --seconds 8" -PassThru
Start-Sleep -Milliseconds 1500
`$serve = Start-Process C:\penflow\bin\penflow-sim.exe -ArgumentList 'serve --live --port 47811 $binds' -PassThru -WindowStyle Hidden ``
    -RedirectStandardOutput C:\penflow\out\$id.serve.out -RedirectStandardError C:\penflow\out\$id.serve.err
Start-Sleep -Milliseconds 1500
& C:\penflow\bin\penflow-sim.exe drive 127.0.0.1:47811 C:\penflow\scenarios\$($case.script) --client-version $cv
Start-Sleep -Milliseconds 1000
Stop-Process -Id `$serve.Id -Force -ErrorAction SilentlyContinue
`$probe.WaitForExit(20000) | Out-Null
'=== PROBE'; Get-Content `$probeOut
'=== SERVE'; Get-Content C:\penflow\out\$id.serve.err -ErrorAction SilentlyContinue
"@
        Write-Host "[test] $id"
        $text = Invoke-GuestInteractive -VmName $VmName -Credential $cred -JobScript $job -TimeoutSeconds 120
        $text | Set-Content -Path (Join-Path $outDir "$id.txt") -Encoding UTF8

        $problems = @(Test-PenflowProbeCase -Text $text -Case $case)
        $status = if ($problems) { 'FAIL' } else { 'ok' }
        $line = "{0,-4} {1,-34} {2}" -f $status, $id, ($problems -join '; ')
        Write-Host $line
        $summary += $line
    }
}
$summary | Set-Content -Path (Join-Path $outDir 'summary.txt') -Encoding UTF8
Write-Host "[test] results in $outDir"

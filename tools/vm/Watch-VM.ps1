<#
.SYNOPSIS
    Diagnostics: every -Interval seconds, save the VM screen to
    <Root>\watch\screen-<n>.png (rolling, last 20) and append state/uptime to
    <Root>\watch\watch.log. Runs for -Minutes. Needs Hyper-V Administrators
    (or elevation).
#>
param(
    [string]$VmName = 'penflow-test',
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [int]$Interval = 30,
    [int]$Minutes = 60
)
$dir = Join-Path $Root 'watch'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$log = Join-Path $dir 'watch.log'
$end = (Get-Date).AddMinutes($Minutes)
$i = 0
while ((Get-Date) -lt $end) {
    $vm = Get-VM -Name $VmName -ErrorAction SilentlyContinue
    $line = "{0:HH:mm:ss} state={1} uptime={2} heartbeat={3}" -f (Get-Date), $vm.State, $vm.Uptime,
        (Get-VMIntegrationService -VMName $VmName -Name Heartbeat -ErrorAction SilentlyContinue).PrimaryStatusDescription
    try {
        & (Join-Path $PSScriptRoot 'Save-VMScreenshot.ps1') -VmName $VmName -Path (Join-Path $dir ("screen-{0:D2}.png" -f ($i % 20))) | Out-Null
        $line += " screen=screen-{0:D2}.png" -f ($i % 20)
    } catch { $line += " screenshot-error=$($_.Exception.Message)" }
    Add-Content -Path $log -Value $line
    $i++
    Start-Sleep -Seconds $Interval
}

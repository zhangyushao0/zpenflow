<#
.SYNOPSIS
    Run the whole VM suite (live input cases + Krita A/B) with one transcript.
    Ends the transcript with a line "ALLTESTS DONE" or "ALLTESTS FAILED: ...".

.PARAMETER KritaAB
    Run the Krita scenarios twice: first with the server's leave filter off
    (reproduces the pre-fix behaviour), then with it on.
#>
param(
    [string]$Log = (Join-Path $env:USERPROFILE 'penflow-vm\tests.log'),
    [string[]]$KritaScenario = @(
        'issue48-krita-old-client', 'issue48-krita-fixed-client',
        'movink-real-old-client', 'movink-real-fixed-client'),
    [int]$KritaRepeat = 2,
    [ValidateSet('vmulti', 'synthetic', 'both')][string]$KritaBackend = 'both',
    [switch]$Build,
    [switch]$KritaOnly,
    [switch]$KritaAB
)
Start-Transcript -Path $Log | Out-Null
# `-File ... -KritaScenario a,b` arrives as one string "a,b".
$KritaScenario = @($KritaScenario | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
try {
    $nb = -not $Build
    if (-not $KritaOnly) {
        & (Join-Path $PSScriptRoot 'Invoke-PenflowVMTest.ps1') -NoBuild:$nb
    }
    $kargs = @{
        NoBuild   = $true
        Scenario  = $KritaScenario
        Repeat    = $KritaRepeat
        Backend   = $KritaBackend
        NoRestore = [bool]$KritaOnly
    }
    $krita = Join-Path $PSScriptRoot 'Invoke-PenflowKritaTest.ps1'
    if ($KritaAB) {
        Write-Output '=== KRITA A: server leave filter OFF (pre-fix behaviour)'
        & $krita @kargs -NoLeaveFilter
        Write-Output '=== KRITA B: server leave filter ON'
        $kargs.NoRestore = $true
    }
    & $krita @kargs
    Write-Output 'ALLTESTS DONE'
} catch {
    Write-Output "ALLTESTS FAILED: $_"
    Write-Output $_.ScriptStackTrace
} finally {
    Stop-Transcript | Out-Null
}

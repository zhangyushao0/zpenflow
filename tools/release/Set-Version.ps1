<#
.SYNOPSIS
    Set the release version everywhere it lives, or check that all copies
    agree.

.DESCRIPTION
    The version is written in five places, and the Android versionCode has
    to go up with every release or Android refuses the update:
        Cargo.toml                                  [workspace.package] version
        apps/penflow-gui/src-tauri/tauri.conf.json  "version"  (MSI version)
        apps/penflow-gui/ui/package.json            "version"
        apps/penflow-gui/ui/package-lock.json       root + packages[""] "version"
        android/app/build.gradle                    versionName, versionCode (+1)
    Cargo.lock is refreshed with `cargo update --workspace`.

.EXAMPLE
    tools/release/Set-Version.ps1 0.1.5
    tools/release/Set-Version.ps1 -Check        # CI: fail if they disagree
#>
[CmdletBinding(DefaultParameterSetName = 'Set')]
param(
    [Parameter(ParameterSetName = 'Set', Mandatory, Position = 0)]
    [ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
    [Parameter(ParameterSetName = 'Check')][switch]$Check
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
function P([string]$rel) { Join-Path $repo $rel }

# Each entry: file, regex whose group 2 is the version (group 1 / 3 are kept).
$sites = @(
    @{ File = 'Cargo.toml'; Pattern = '(?ms)(\[workspace\.package\].*?^version\s*=\s*")([^"]+)(")'; Count = 1 }
    @{ File = 'apps/penflow-gui/src-tauri/tauri.conf.json'; Pattern = '(?m)(^\s*"version"\s*:\s*")([^"]+)(")'; Count = 1 }
    @{ File = 'apps/penflow-gui/ui/package.json'; Pattern = '(?m)(^\s*"version"\s*:\s*")([^"]+)(")'; Count = 1 }
    # The root entry and packages[""], the first two "version" keys.
    @{ File = 'apps/penflow-gui/ui/package-lock.json'; Pattern = '(?m)(^\s*"version"\s*:\s*")([^"]+)(")'; Count = 2 }
    @{ File = 'android/app/build.gradle'; Pattern = "(?m)(^\s*versionName\s+')([^']+)(')"; Count = 1 }
)

function Get-Versions {
    foreach ($s in $sites) {
        $text = [IO.File]::ReadAllText((P $s.File))
        $m = [regex]::Matches($text, $s.Pattern) | Select-Object -First $s.Count
        if (@($m).Count -lt $s.Count) { throw "$($s.File): version not found" }
        foreach ($x in $m) { [pscustomobject]@{ File = $s.File; Version = $x.Groups[2].Value } }
    }
}

if ($Check) {
    $found = @(Get-Versions)
    $distinct = @($found.Version | Sort-Object -Unique)
    $found | Format-Table -AutoSize | Out-String | Write-Host
    if ($distinct.Count -ne 1) { throw "Versions disagree: $($distinct -join ', ')" }
    Write-Host "All versions are $($distinct[0])"
    return
}

foreach ($s in $sites) {
    $path = P $s.File
    $text = [IO.File]::ReadAllText($path)
    $n = 0
    $text = [regex]::Replace($text, $s.Pattern, {
            param($m)
            if ($script:n -ge $s.Count) { return $m.Value }
            $script:n++
            $m.Groups[1].Value + $Version + $m.Groups[3].Value
        }.GetNewClosure())
    $script:n = 0
    [IO.File]::WriteAllText($path, $text)
}

# versionCode: must increase with every release.
$gradle = P 'android/app/build.gradle'
$text = [IO.File]::ReadAllText($gradle)
$m = [regex]::Match($text, '(?m)^(\s*versionCode\s+)(\d+)')
if (-not $m.Success) { throw 'versionCode not found' }
$code = [int]$m.Groups[2].Value + 1
$text = $text.Substring(0, $m.Groups[2].Index) + $code + $text.Substring($m.Groups[2].Index + $m.Groups[2].Length)
[IO.File]::WriteAllText($gradle, $text)

& cargo update --workspace --manifest-path (P 'Cargo.toml') --quiet
if ($LASTEXITCODE -ne 0) { throw 'cargo update --workspace failed' }

Get-Versions | Format-Table -AutoSize | Out-String | Write-Host
Write-Host "Set version $Version, Android versionCode $code"

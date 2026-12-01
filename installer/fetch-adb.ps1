# Pre-build helper: download Google's Android platform-tools and
# extract just the three files Penflow needs into `installer/adb/`.
# The Tauri MSI bundle includes that folder as a resource so the
# installed Penflow has its own private adb.exe and never has to
# rely on whatever the user has on PATH (scoop shims, partial Android
# Studio installs, etc — see crates/penflow-transport/src/adb.rs's
# `resolve_through_shim` for why touching the user's PATH adb is a
# minefield in `windows_subsystem="windows"` parents).
#
# Pinned to one platform-tools release and checked against its SHA-256:
# adb.exe runs elevated when Penflow does, so "whatever latest is today"
# is not something to ship unreviewed. Google keeps versioned archives
# hosted. To update: find the new revision in
# https://dl.google.com/android/repository/repository2-1.xml (it lists
# the archive's SHA-1), download it, check the SHA-1, and put the new
# version and SHA-256 here.
#
# Run from the repo root:
#   pwsh -File installer\fetch-adb.ps1
# Or:
#   powershell -ExecutionPolicy Bypass -File installer\fetch-adb.ps1

$ErrorActionPreference = "Stop"

$Version = "37.0.3"
$Sha256  = "89D108360A3BF2924D3BEA837239EDACCC22FD6FF5BEFD3787C4348A9FE4F09D"
$Asset   = "platform-tools_r$Version-win.zip"
$Url     = "https://dl.google.com/android/repository/$Asset"
# Refuse anything but the exact archive we reviewed. These files end up
# in the installer and run elevated (drivers, adb), so a swapped or
# corrupted download must fail the build, not ship.
function Get-VerifiedDownload([string]$Url, [string]$Path, [string]$Sha256, [string]$Tag) {
    if (Test-Path $Path) {
        if ((Get-FileHash $Path -Algorithm SHA256).Hash -eq $Sha256) {
            Write-Host "[$Tag] $Path already cached"
            return
        }
        Write-Host "[$Tag] cached $Path has the wrong SHA-256; downloading again"
        Remove-Item $Path -Force
    }
    Write-Host "[$Tag] downloading $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Path -UseBasicParsing
    $got = (Get-FileHash $Path -Algorithm SHA256).Hash
    if ($got -ne $Sha256) {
        Remove-Item $Path -Force
        throw "[$Tag] SHA-256 mismatch for $Url`n  expected $Sha256`n  got      $got"
    }
}

$RepoRoot = Resolve-Path "$PSScriptRoot\.."
$Cache    = Join-Path $RepoRoot "installer\.cache"
$Out      = Join-Path $RepoRoot "installer\adb"
$ZipPath  = Join-Path $Cache    $Asset

New-Item -ItemType Directory -Force -Path $Cache | Out-Null
New-Item -ItemType Directory -Force -Path $Out   | Out-Null

Get-VerifiedDownload $Url $ZipPath $Sha256 "fetch-adb"


Write-Host "[fetch-adb] extracting to $Out"
Remove-Item -Recurse -Force "$Out\*" -ErrorAction SilentlyContinue

# Extract to a temp dir then cherry-pick. The full platform-tools zip
# is ~16 MB and ships fastboot, mke2fs, etc that we don't need; we
# only want adb.exe + the two adb DLLs (~9 MB total).
$Temp = Join-Path $Cache "adb-extract"
Remove-Item -Recurse -Force $Temp -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $Temp | Out-Null

Expand-Archive -Path $ZipPath -DestinationPath $Temp -Force

# Layout in the platform-tools zip:
#   platform-tools/adb.exe
#   platform-tools/AdbWinApi.dll
#   platform-tools/AdbWinUsbApi.dll
#   platform-tools/<misc tools>
$Src = Join-Path $Temp "platform-tools"
if (-not (Test-Path $Src)) {
    throw "[fetch-adb] platform-tools dir missing in extracted zip — Google changed layout?"
}

$want = @("adb.exe", "AdbWinApi.dll", "AdbWinUsbApi.dll")
foreach ($name in $want) {
    $file = Join-Path $Src $name
    if (-not (Test-Path $file)) {
        throw "[fetch-adb] required file '$name' missing in platform-tools — Google changed layout?"
    }
    Copy-Item $file -Destination $Out -Force
}

Write-Host "[fetch-adb] staged:"
Get-ChildItem $Out | Format-Table Name, Length -AutoSize

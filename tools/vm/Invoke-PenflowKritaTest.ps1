<#
.SYNOPSIS
    Issue #48 experiment: does Krita drop strokes for a given pen event
    sequence? Plays a scenario into Krita in the test VM, exports the canvas
    and counts the separate ink blobs (one per stroke).

.EXAMPLE
    tools\vm\Invoke-PenflowKritaTest.ps1                      # both scenarios, both backends
    tools\vm\Invoke-PenflowKritaTest.ps1 -Scenario issue48-krita-old-client -Backend vmulti -Repeat 5
#>
[CmdletBinding()]
param(
    [string]$Root = (Join-Path $env:USERPROFILE 'penflow-vm'),
    [string]$VmName = 'penflow-test',
    [string[]]$Scenario = @('issue48-krita-old-client', 'issue48-krita-fixed-client'),
    [ValidateSet('vmulti', 'synthetic', 'both')][string]$Backend = 'both',
    [int]$Repeat = 3,
    [int]$ExpectedStrokes = 8,
    [int]$TraceStrokes = 37,
    # Turn the server's leave filter off (reproduces the pre-fix behaviour).
    [switch]$NoLeaveFilter,
    # Krita's tablet API. Windows Ink is what Penflow is built for; WinTab is
    # Krita's default on Windows and what users with a Wacom driver get.
    [ValidateSet('windowsink', 'wintab')][string]$TabletApi = 'windowsink',
    [switch]$NoRestore,
    [switch]$NoBuild
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'PenflowVM.Common.ps1')
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$cred = Get-PenflowGuestCredential -Root $Root

if (-not $NoBuild) {
    $null = Build-PenflowSimForVM -Repo $repo
}
# A VM with a GPU partition (Enable-PenflowVMGpu.ps1) can't apply checkpoints.
if (-not $NoRestore -and (Get-VMGpuPartitionAdapter -VMName $VmName)) {
    Write-Host '[test] VM has a GPU partition: not restoring the checkpoint'
    $NoRestore = $true
}
if (-not $NoRestore) { Restore-VMSnapshot -VMName $VmName -Name 'provisioned' -Confirm:$false }
if ((Get-VM -Name $VmName).State -ne 'Running') { Start-VM -Name $VmName }
Wait-GuestCondition -VmName $VmName -Credential $cred -TimeoutMinutes 10 -Script {
    [bool](Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue | Where-Object UserName -like '*penflow')
}

# Binaries, scenarios, Krita plugin.
$copy = @{}
foreach ($exe in 'penflow-sim.exe', 'penflow-probe.exe') { $copy[(Join-Path $repo "target\vm\release\$exe")] = "C:\penflow\bin\$exe" }
foreach ($f in Get-ChildItem (Join-Path $repo 'crates\penflow-sim\scenarios') -Filter *.json) { $copy[$f.FullName] = "C:\penflow\scenarios\$($f.Name)" }
# Recorded real-tablet traces (played with --realtime to keep their timing).
foreach ($f in Get-ChildItem (Join-Path $repo 'crates\penflow-sim\traces') -Filter *.jsonl -ErrorAction SilentlyContinue) { $copy[$f.FullName] = "C:\penflow\scenarios\$($f.Name)" }
$kp = Join-Path $PSScriptRoot 'guest\krita'
$copy[(Join-Path $kp 'penflow_harness.desktop')] = 'C:\Users\penflow\AppData\Roaming\krita\pykrita\penflow_harness.desktop'
$copy[(Join-Path $kp 'penflow_harness\__init__.py')] = 'C:\Users\penflow\AppData\Roaming\krita\pykrita\penflow_harness\__init__.py'
foreach ($src in $copy.Keys) {
    Copy-VMFile -Name $VmName -SourcePath $src -DestinationPath $copy[$src] -CreateFullPath -FileSource Host -Force
}
Invoke-Command -VMName $VmName -Credential $cred -ArgumentList ($TabletApi -eq 'windowsink') -ScriptBlock {
    param([bool]$ink)
    # Start each invocation from a fresh Krita so the just-copied plugin is
    # loaded and no tool state carries over from earlier runs.
    Get-Process krita -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Seconds 1
    # A killed Krita leaves autosaves behind, and the next start opens a
    # modal "Recover Files" dialog over the canvas that swallows every
    # stroke. Delete them, and turn autosave off.
    Get-ChildItem C:\Users\penflow -Recurse -Force -Filter '*-autosave.kra*' -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
    $rc = 'C:\Users\penflow\AppData\Local\kritarc'
    $text = if (Test-Path $rc) { Get-Content -Raw $rc } else { '' }
    if ($text -notmatch 'enable_penflow_harness') { $text += "`r`n[python]`r`nenable_penflow_harness=true`r`n" }
    # KisConfig reads these from the top-level group (before any [section]);
    # under [General] they are silently ignored, which left every earlier
    # run on WinTab. Drop them wherever they are and put them on top.
    $inkValue = if ($ink) { 'true' } else { 'false' }
    $text = $text -replace '(?m)^(HideSplashAfterStartup|useWin8PointerInput|AutoSaveInterval)=.*\r?\n?', ''
    $text = "HideSplashAfterStartup=true`r`nAutoSaveInterval=0`r`nuseWin8PointerInput=$inkValue`r`n`r`n" + $text.TrimStart()
    Set-Content -Path $rc -Value $text -Encoding UTF8
    # The tablet API itself is read from kritadisplayrc ([General]), before
    # Krita's config system starts; kritarc's copy has no effect.
    $drc = 'C:\Users\penflow\AppData\Local\kritadisplayrc'
    $dtext = if (Test-Path $drc) { Get-Content -Raw $drc } else { "[General]`r`n" }
    $dtext = $dtext -replace '(?m)^useWin8PointerInput=.*\r?\n?', ''
    if ($dtext -notmatch '\[General\]') { $dtext = "[General]`r`n" + $dtext }
    $dtext = $dtext -replace '\[General\]\r?\n', "[General]`r`nuseWin8PointerInput=$inkValue`r`n"
    Set-Content -Path $drc -Value $dtext -Encoding UTF8
}

$nolf = if ($NoLeaveFilter) { '1' } else { '0' }
$tag = $(if ($NoLeaveFilter) { 'krita-nofilter-' } else { 'krita-' }) + $(if ($TabletApi -eq 'wintab') { 'wintab-' } else { '' })
$outDir = Join-Path $Root ("results\" + $tag + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$backends = if ($Backend -eq 'both') { 'vmulti', 'synthetic' } else { , $Backend }
$rows = @()

foreach ($sc in $Scenario) {
    foreach ($be in $backends) {
        for ($i = 1; $i -le $Repeat; $i++) {
            # Unique per invocation: the guest's out folder is shared by
            # every batch, and a later batch must not overwrite the images
            # of an earlier one.
            $id = "$(Split-Path $outDir -Leaf)-$sc-$be-$i"
            $disable = if ($be -eq 'synthetic') { '1' } else { '0' }
            # The old-client scenario imitates the released Android app,
            # which announces protocol version 0.
            $cv = if ($sc -like '*old-client*') { 0 } else { 1 }
            # A recorded trace (.jsonl) is replayed in real time; its expected
            # blob count is its number of strokes (grid_trace.py prints it).
            $isTrace = Test-Path (Join-Path $repo "crates\penflow-sim\traces\$sc.jsonl")
            $file = if ($isTrace) { "$sc.jsonl" } else { "$sc.json" }
            $extra = if ($isTrace) { '--realtime' } else { '' }
            $expected = if ($isTrace) { $TraceStrokes } else { $ExpectedStrokes }
            $job = @"
`$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force C:\penflow\out | Out-Null
# Reuse a running Krita (fresh canvas via the harness 'clear' command), or
# start it; either way wait until the harness logs a new "document ready".
`$hlog = 'C:\penflow\krita-harness.log'
`$readyBefore = @(Select-String -Path `$hlog -Pattern 'document ready' -ErrorAction SilentlyContinue).Count
if (Get-Process krita -ErrorAction SilentlyContinue) {
    Set-Content -Path C:\penflow\krita-cmd.txt -Value 'clear'
} else {
    Start-Process 'C:\Program Files\Krita (x64)\bin\krita.exe'
}
`$deadline = (Get-Date).AddSeconds(120)
`$ready = `$false
while ((Get-Date) -lt `$deadline) {
    if (@(Select-String -Path `$hlog -Pattern 'document ready' -ErrorAction SilentlyContinue).Count -gt `$readyBefore) { `$ready = `$true; break }
    Start-Sleep -Milliseconds 300
}
if (-not `$ready) {
    'KRITA NOT READY'
    '=== HARNESS LOG'; Get-Content `$hlog -Tail 20 -ErrorAction SilentlyContinue
    return
}
# Canvas-only + zoom-to-fit fire 1.5 s after the document appears.
Start-Sleep -Seconds 2
# This job runs in a visible console that the scheduled task brings to the
# front, on top of Krita: injected pen input would land on the console.
# Hand the foreground to Krita (allowed: we are the foreground process),
# then minimize the console without activating it.
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class PenflowFg {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    public static string Describe() {
        IntPtr h = GetForegroundWindow(); uint pid; GetWindowThreadProcessId(h, out pid);
        var sb = new StringBuilder(256); GetWindowText(h, sb, 256);
        return "pid=" + pid + " '" + sb + "'";
    }
    public static uint ForegroundPid() { uint pid; GetWindowThreadProcessId(GetForegroundWindow(), out pid); return pid; }
}
'@
`$krita = Get-Process krita | Where-Object MainWindowHandle -ne 0 | Select-Object -First 1
[void][PenflowFg]::SetForegroundWindow(`$krita.MainWindowHandle)
[void][PenflowFg]::ShowWindow([PenflowFg]::GetConsoleWindow(), 7)   # SW_SHOWMINNOACTIVE
Start-Sleep -Milliseconds 500
'FOREGROUND ' + [PenflowFg]::Describe()
if ([PenflowFg]::ForegroundPid() -ne `$krita.Id) {
    'KRITA NOT IN FOREGROUND'
    return
}
`$env:PENFLOW_LIVE_INJECT = '1'
`$env:PENFLOW_DISABLE_VMULTI = '$disable'
`$env:PENFLOW_DISABLE_LEAVE_FILTER = '$nolf'
`$serve = Start-Process C:\penflow\bin\penflow-sim.exe -ArgumentList 'serve --live --port 47811 --bind 1=none --bind 2=none --bind 3=none' -PassThru -WindowStyle Hidden ``
    -RedirectStandardOutput C:\penflow\out\$id.serve.out -RedirectStandardError C:\penflow\out\$id.serve.err
Start-Sleep -Seconds 1
& C:\penflow\bin\penflow-sim.exe drive 127.0.0.1:47811 C:\penflow\scenarios\$file --client-version $cv $extra
Start-Sleep -Seconds 1
Stop-Process -Id `$serve.Id -Force -ErrorAction SilentlyContinue
`$png = 'C:\penflow\out\$id.png'
Remove-Item "`$png.done" -ErrorAction SilentlyContinue
Set-Content -Path C:\penflow\krita-cmd.txt -Value "export `$png"
`$deadline = (Get-Date).AddSeconds(30)
while (-not (Test-Path "`$png.done") -and (Get-Date) -lt `$deadline) { Start-Sleep -Milliseconds 300 }
if (-not (Test-Path `$png)) {
    'NO EXPORT'
    '=== HARNESS LOG'; Get-Content C:\penflow\krita-harness.log -Tail 20 -ErrorAction SilentlyContinue
    '=== SERVE'; Get-Content C:\penflow\out\$id.serve.err -Tail 20 -ErrorAction SilentlyContinue
    return
}
Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System; using System.Collections.Generic; using System.Drawing;
public static class Blobs {
    // Connected ink regions on a 4x-downsampled grid.
    public static int Count(string path) {
        using (var bmp = new Bitmap(path)) {
            int s = 4, w = bmp.Width / s, h = bmp.Height / s;
            var ink = new bool[w, h];
            for (int y = 0; y < h; y++) for (int x = 0; x < w; x++) {
                bool any = false;
                for (int dy = 0; dy < s && !any; dy++) for (int dx = 0; dx < s && !any; dx++) {
                    var c = bmp.GetPixel(x * s + dx, y * s + dy);
                    any = c.A > 40 && (c.R + c.G + c.B) < 600;
                }
                ink[x, y] = any;
            }
            var seen = new bool[w, h]; int n = 0; var q = new Queue<int>();
            for (int y = 0; y < h; y++) for (int x = 0; x < w; x++) {
                if (!ink[x, y] || seen[x, y]) continue;
                n++; seen[x, y] = true; q.Enqueue(y * w + x);
                while (q.Count > 0) {
                    int p = q.Dequeue(), px = p % w, py = p / w;
                    for (int oy = -2; oy <= 2; oy++) for (int ox = -2; ox <= 2; ox++) {
                        int nx = px + ox, ny = py + oy;
                        if (nx < 0 || ny < 0 || nx >= w || ny >= h || seen[nx, ny] || !ink[nx, ny]) continue;
                        seen[nx, ny] = true; q.Enqueue(ny * w + nx);
                    }
                }
            }
            return n;
        }
    }
}
'@
"STROKES=" + [Blobs]::Count(`$png)
'=== KRITA INPUT'; (Select-String -Path `$hlog -Pattern 'input since last clear' | Select-Object -Last 1).Line
'=== SERVE'; Get-Content C:\penflow\out\$id.serve.err -Tail 8 -ErrorAction SilentlyContinue
"@
            $text = Invoke-GuestInteractive -VmName $VmName -Credential $cred -JobScript $job -TimeoutSeconds 180
            $text | Set-Content -Path (Join-Path $outDir "$id.txt") -Encoding UTF8
            # Bring the exported canvas back, so a short count can be checked
            # by eye without digging in the guest.
            try {
                $b64 = Invoke-Command -VMName $VmName -Credential $cred -ArgumentList "C:\penflow\out\$id.png" {
                    param($f) if (Test-Path $f) { [Convert]::ToBase64String([IO.File]::ReadAllBytes($f)) }
                }
                if ($b64) { [IO.File]::WriteAllBytes((Join-Path $outDir "$id.png"), [Convert]::FromBase64String($b64)) }
            } catch { Write-Warning "could not copy $id.png back: $_" }
            $m = [regex]::Match($text, 'STROKES=(\d+)')
            $n = if ($m.Success) { [int]$m.Groups[1].Value } else { -1 }
            $row = [pscustomobject]@{ Scenario = $sc; Backend = $be; Run = $i; Strokes = $n; Expected = $expected }
            Write-Host ("{0,-28} {1,-9} run {2}: {3}/{4} strokes" -f $sc, $be, $i, $n, $expected)
            $rows += $row
        }
    }
}
$rows | Export-Csv -NoTypeInformation -Path (Join-Path $outDir 'summary.csv')
$rows | Group-Object Scenario, Backend | ForEach-Object {
    $ok = @($_.Group | Where-Object { $_.Strokes -eq $_.Expected }).Count
    "{0,-40} {1}/{2} runs drew all strokes" -f $_.Name, $ok, $_.Count
} | Tee-Object -FilePath (Join-Path $outDir 'summary.txt')
Write-Host "[krita] results in $outDir"

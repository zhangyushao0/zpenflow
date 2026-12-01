# Shared helpers for the Penflow test VM scripts. Dot-source, don't run.

function Get-PenflowGuestCredential {
    param([string]$Root, [switch]$CreateIfMissing)
    $path = Join-Path $Root 'guest-credential.xml'
    if (Test-Path $path) { return Import-Clixml $path }
    if (-not $CreateIfMissing) { throw "No guest credential at $path; run New-PenflowTestVM.ps1 first." }
    # Test-VM-only password. Alphanumeric plus a few XML-safe symbols.
    $chars = [char[]]'abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789-_.!'
    $bytes = [byte[]]::new(24)
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $plain = -join ($bytes | ForEach-Object { $chars[$_ % $chars.Length] })
    $cred = [pscredential]::new('penflow', (ConvertTo-SecureString $plain -AsPlainText -Force))
    $cred | Export-Clixml $path   # DPAPI: only this user on this machine can read it
    return $cred
}

function New-IsoFromFolder {
    # Data-only ISO (Joliet + UDF) via the built-in IMAPI2 COM API; no ADK,
    # no elevation.
    param([string]$Source, [string]$Destination, [string]$VolumeName = 'DATA')
    if (-not ('PenflowIsoWriter' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
public static class PenflowIsoWriter {
    public static void Save(object comStream, string path) {
        var s = (IStream)comStream;
        using (var fs = File.Create(path)) {
            var buf = new byte[1 << 16];
            IntPtr read = Marshal.AllocHGlobal(sizeof(int));
            try {
                while (true) {
                    s.Read(buf, buf.Length, read);
                    int n = Marshal.ReadInt32(read);
                    if (n <= 0) break;
                    fs.Write(buf, 0, n);
                }
            } finally { Marshal.FreeHGlobal(read); }
        }
    }
}
'@
    }
    $fsi = New-Object -ComObject IMAPI2FS.MsftFileSystemImage
    $fsi.FileSystemsToCreate = 7   # ISO9660 | Joliet | UDF
    $fsi.VolumeName = $VolumeName
    $fsi.Root.AddTree($Source, $false)
    $result = $fsi.CreateResultImage()
    [PenflowIsoWriter]::Save($result.ImageStream, $Destination)
}

function Send-VMKeyPresses {
    # Gen2 firmware asks "Press any key to boot from CD or DVD"; tap Enter
    # through the console keyboard for a while.
    param([string]$VmName, [int]$Seconds = 30)
    $vm = Get-CimInstance -Namespace root\virtualization\v2 -ClassName Msvm_ComputerSystem `
        -Filter "ElementName='$VmName'"
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        $kb = Get-CimAssociatedInstance -InputObject $vm -ResultClassName Msvm_Keyboard -ErrorAction SilentlyContinue
        if ($kb) { Invoke-CimMethod -InputObject $kb -MethodName TypeKey -Arguments @{ keyCode = 13 } | Out-Null }
        Start-Sleep -Milliseconds 700
    }
}

function Wait-GuestCondition {
    # Poll over PowerShell Direct until $Script returns $true in the guest.
    param([string]$VmName, [pscredential]$Credential, [scriptblock]$Script, [int]$TimeoutMinutes = 30)
    $deadline = (Get-Date).AddMinutes($TimeoutMinutes)
    while ((Get-Date) -lt $deadline) {
        try {
            $ok = Invoke-Command -VMName $VmName -Credential $Credential -ScriptBlock $Script -ErrorAction Stop
            if ($ok) { return }
        } catch { }
        Start-Sleep -Seconds 15
    }
    throw "guest condition not met within $TimeoutMinutes min"
}

function Invoke-GuestInteractive {
    # Run a script block in the guest's logged-on desktop session (where
    # SendInput / pointer injection / Krita work), via the scheduled task
    # Provision.ps1 registered. Returns the job's output text.
    param([string]$VmName, [pscredential]$Credential, [string]$JobScript, [int]$TimeoutSeconds = 300)
    Invoke-Command -VMName $VmName -Credential $Credential -ArgumentList $JobScript, $TimeoutSeconds -ScriptBlock {
        param($job, $timeout)
        Remove-Item C:\penflow\job.done, C:\penflow\job.log -ErrorAction SilentlyContinue
        Set-Content -Path C:\penflow\job.ps1 -Value $job -Encoding UTF8
        Start-ScheduledTask -TaskName 'PenflowInteractive'
        $deadline = (Get-Date).AddSeconds($timeout)
        while (-not (Test-Path C:\penflow\job.done)) {
            if ((Get-Date) -gt $deadline) { throw "interactive job timed out after $timeout s" }
            Start-Sleep -Milliseconds 500
        }
        Get-Content -Raw C:\penflow\job.log
    }
}

function Test-PenflowProbeCase {
    # Check a probe log (JSON lines anywhere in $Text) against a vm-suite.json
    # case's "expect" block. Returns the list of problems (empty = pass).
    param([string]$Text, $Case)
    $events = ($Text -split "`r?`n") | Where-Object { $_ -like '{*' } |
        ForEach-Object { try { $_ | ConvertFrom-Json } catch { } }
    $held = ($events | Where-Object { $_.msg -eq 'held' } | Select-Object -Last 1).keys
    $problems = @()
    if ($null -ne $Case.expect.held -and @($held | Where-Object { $_ }).Count -gt 0) { $problems += "held at end: $($held -join ',')" }
    foreach ($bad in @($Case.expect.no)) {
        if (-not $bad) { continue }
        $n = @($events | Where-Object { $_.msg -eq $bad }).Count
        if ($n -gt 0) { $problems += "$n x $bad" }
    }
    if ($Case.expect.pointer_downs) {
        $n = @($events | Where-Object { $_.src -eq 'pointer' -and $_.msg -eq 'down' }).Count
        if ($n -ne $Case.expect.pointer_downs) { $problems += "pointer downs: $n (expected $($Case.expect.pointer_downs))" }
    }
    if (-not $events) { $problems += 'probe recorded nothing' }
    # Every case plays pen input. Without this check a backend whose input
    # never reaches the desktop "passes" every expect-nothing-bad case
    # (VMulti in Windows Sandbox did exactly that).
    elseif (-not @($events | Where-Object { $_.src -eq 'pointer' }).Count) {
        $problems += 'no pen input reached Windows'
    }
    return $problems
}

function Get-InkBlobCount {
    # Connected ink regions in an exported canvas (one per stroke when the
    # strokes don't touch), on a 4x-downsampled grid. Same algorithm as the
    # in-guest counter in Invoke-PenflowKritaTest.ps1. The C# part only sees
    # a byte array, so it compiles the same on PowerShell 5.1 and 7.
    # Threshold: a pixel is ink when R+G+B is below it (white = 765).
    # 600 suits uniform strokes; pressure makes light ends fainter.
    param([string]$Path, [int]$Threshold = 600)
    if (-not ('PenflowBlobs2' -as [type])) {
        Add-Type -TypeDefinition @'
using System.Collections.Generic;
public static class PenflowBlobs2 {
    // data: 32 bpp BGRA rows, `stride` bytes apart.
    public static int Count(byte[] data, int width, int height, int stride, int threshold) {
        int s = 4, w = width / s, h = height / s;
        var ink = new bool[w, h];
        for (int y = 0; y < h; y++) for (int x = 0; x < w; x++) {
            bool any = false;
            for (int dy = 0; dy < s && !any; dy++) for (int dx = 0; dx < s && !any; dx++) {
                int i = (y * s + dy) * stride + (x * s + dx) * 4;
                int b = data[i], g = data[i + 1], r = data[i + 2], a = data[i + 3];
                any = a > 40 && (r + g + b) < threshold;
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
'@
    }
    Add-Type -AssemblyName System.Drawing
    $bmp = [System.Drawing.Bitmap]::new($Path)
    try {
        $rect = [System.Drawing.Rectangle]::new(0, 0, $bmp.Width, $bmp.Height)
        $bd = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly,
            [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        try {
            $bytes = [byte[]]::new($bd.Stride * $bmp.Height)
            [System.Runtime.InteropServices.Marshal]::Copy($bd.Scan0, $bytes, 0, $bytes.Length)
        } finally { $bmp.UnlockBits($bd) }
        [PenflowBlobs2]::Count($bytes, $bmp.Width, $bmp.Height, $bd.Stride, $Threshold)
    } finally { $bmp.Dispose() }
}

function Build-PenflowSimForVM {
    # The guest is a fresh Windows without the VC++ runtime, so link the C
    # runtime statically. Separate target dir keeps the normal build cache.
    param([string]$Repo)
    $old = $env:RUSTFLAGS
    try {
        $env:RUSTFLAGS = '-C target-feature=+crt-static'
        & cargo build --release -p penflow-sim --bins --manifest-path (Join-Path $Repo 'Cargo.toml') `
            --target-dir (Join-Path $Repo 'target\vm')
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    } finally { $env:RUSTFLAGS = $old }
    return (Join-Path $Repo 'target\vm\release')
}

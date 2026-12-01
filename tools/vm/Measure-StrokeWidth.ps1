<#
.SYNOPSIS
    Measure how thick the horizontal strokes in an exported canvas are along
    their length. Used with scenarios\pressure-ramp.json: the first stroke
    ramps pressure 0.05 -> 1.0, the second is a constant 1.0. If the app
    honours pen pressure, the first stroke gets thicker from left to right;
    if it only sees Windows' mouse emulation, both are uniform.

.OUTPUTS
    One object per stroke (top to bottom) with its thickness in pixels at
    10 %, 30 %, 50 %, 70 % and 90 % of its length.
#>
param([Parameter(Mandatory)][string]$Path)
$ErrorActionPreference = 'Stop'
if (-not ('PenflowWidth' -as [type])) {
    Add-Type -TypeDefinition @'
using System; using System.Collections.Generic;
public static class PenflowWidth {
    static bool Dark(byte[] d, int stride, int x, int y) {
        int i = y * stride + x * 4;
        return d[i + 3] > 40 && (d[i] + d[i + 1] + d[i + 2]) < 600;
    }
    // Bands of rows that contain ink, separated by >= 10 empty rows; for
    // each band, the ink thickness in a column at the given fractions of
    // the band's horizontal extent.
    public static List<int[]> Measure(byte[] d, int w, int h, int stride, double[] at) {
        var rowInk = new bool[h];
        for (int y = 0; y < h; y++) for (int x = 0; x < w && !rowInk[y]; x++) rowInk[y] = Dark(d, stride, x, y);
        var result = new List<int[]>();
        int yy = 0;
        while (yy < h) {
            if (!rowInk[yy]) { yy++; continue; }
            int top = yy, gap = 0, bottom = yy;
            while (yy < h && gap < 10) { if (rowInk[yy]) { bottom = yy; gap = 0; } else gap++; yy++; }
            int minX = w, maxX = -1;
            for (int y = top; y <= bottom; y++) for (int x = 0; x < w; x++) if (Dark(d, stride, x, y)) { if (x < minX) minX = x; if (x > maxX) maxX = x; }
            var row = new int[at.Length + 2];
            row[0] = top; row[1] = maxX - minX;
            for (int k = 0; k < at.Length; k++) {
                int x = minX + (int)((maxX - minX) * at[k]), n = 0;
                for (int y = top; y <= bottom; y++) if (Dark(d, stride, x, y)) n++;
                row[k + 2] = n;
            }
            result.Add(row);
        }
        return result;
    }
}
'@
}
Add-Type -AssemblyName System.Drawing
$bmp = [System.Drawing.Bitmap]::new((Resolve-Path $Path).Path)
try {
    $rect = [System.Drawing.Rectangle]::new(0, 0, $bmp.Width, $bmp.Height)
    $bd = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $bytes = [byte[]]::new($bd.Stride * $bmp.Height)
        [System.Runtime.InteropServices.Marshal]::Copy($bd.Scan0, $bytes, 0, $bytes.Length)
    } finally { $bmp.UnlockBits($bd) }
    $at = [double[]](0.1, 0.3, 0.5, 0.7, 0.9)
    foreach ($r in [PenflowWidth]::Measure($bytes, $bmp.Width, $bmp.Height, $bd.Stride, $at)) {
        [pscustomobject]@{ Top = $r[0]; Length = $r[1]; At10 = $r[2]; At30 = $r[3]; At50 = $r[4]; At70 = $r[5]; At90 = $r[6] }
    }
} finally { $bmp.Dispose() }

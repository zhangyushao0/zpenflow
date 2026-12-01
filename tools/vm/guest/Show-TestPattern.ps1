<#
.SYNOPSIS
    In the test VM: cover a display with a test pattern for capture tests.
    Coloured corners (red top-left, green top-right, blue bottom-left,
    yellow bottom-right) show the orientation of a captured frame; a
    counter that changes ten times a second shows whether it is live.
    Runs until -Seconds elapse. Follows the display if it changes size.
#>
param([string]$Device = '\\.\DISPLAY1', [int]$Seconds = 30)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
function Get-Bounds {
    ([System.Windows.Forms.Screen]::AllScreens | Where-Object DeviceName -eq $Device).Bounds
}
$f = New-Object System.Windows.Forms.Form
$f.FormBorderStyle = 'None'; $f.TopMost = $true; $f.StartPosition = 'Manual'
$f.BackColor = [System.Drawing.Color]::White; $f.Bounds = Get-Bounds
$n = 0
$f.Add_Paint({
    param($s, $e)
    $g = $e.Graphics; $w = $f.ClientSize.Width; $h = $f.ClientSize.Height; $q = [Math]::Min($w, $h) / 4
    $g.FillRectangle([System.Drawing.Brushes]::Red, 0, 0, $q, $q)
    $g.FillRectangle([System.Drawing.Brushes]::Lime, $w - $q, 0, $q, $q)
    $g.FillRectangle([System.Drawing.Brushes]::Blue, 0, $h - $q, $q, $q)
    $g.FillRectangle([System.Drawing.Brushes]::Yellow, $w - $q, $h - $q, $q, $q)
    $font = New-Object System.Drawing.Font('Consolas', [float]($q / 2))
    $g.DrawString("$script:n", $font, [System.Drawing.Brushes]::Black, $w / 3, $h / 3)
})
$t = New-Object System.Windows.Forms.Timer; $t.Interval = 100
$end = (Get-Date).AddSeconds($Seconds)
$t.Add_Tick({
    $script:n++
    $b = Get-Bounds
    if ($b -and $b -ne $f.Bounds) { $f.Bounds = $b }
    $f.Invalidate()
    if ((Get-Date) -gt $end) { $f.Close() }
})
$t.Start()
[System.Windows.Forms.Application]::Run($f)

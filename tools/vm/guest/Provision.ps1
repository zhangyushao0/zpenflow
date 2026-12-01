# Runs inside the test VM (as the auto-logon admin, over PowerShell Direct).
# Installs the VMulti driver and Krita, configures Krita for Windows Ink, and
# registers the task that runs host-submitted jobs in the interactive desktop.
$ErrorActionPreference = 'Stop'
Start-Transcript -Path C:\penflow\provision.log -Append | Out-Null

# --- VMulti -----------------------------------------------------------------
$vm = 'C:\penflow\vmulti'
if (-not (Get-PnpDevice -ErrorAction SilentlyContinue | Where-Object { $_.InstanceId -like 'ROOT\HIDCLASS\*' -and $_.FriendlyName -like '*Pentablet*' })) {
    # Trust the catalog's signer so the install doesn't stop at a
    # "Would you like to install this device software?" prompt nobody sees.
    $sig = Get-AuthenticodeSignature (Join-Path $vm 'pentablethid.cat')
    if ($sig.SignerCertificate) {
        $store = [System.Security.Cryptography.X509Certificates.X509Store]::new('TrustedPublisher', 'LocalMachine')
        $store.Open('ReadWrite'); $store.Add($sig.SignerCertificate); $store.Close()
    }
    & (Join-Path $vm 'devcon.exe') install (Join-Path $vm 'vmulti.inf') 'pentablet\hid'
    if ($LASTEXITCODE -ne 0) { throw "devcon install failed ($LASTEXITCODE)" }
}

# --- Krita ------------------------------------------------------------------
$setup = Get-ChildItem C:\penflow\downloads\krita-*-setup.exe | Select-Object -First 1
if ($setup -and -not (Test-Path 'C:\Program Files\Krita (x64)\bin\krita.exe')) {
    Start-Process -FilePath $setup.FullName -ArgumentList '/S' -Wait
}
# Windows Ink (the only API Penflow provides), no first-run dialogs.
$kritarc = 'C:\Users\penflow\AppData\Local\kritarc'
if (-not (Test-Path $kritarc)) {
    Set-Content -Path $kritarc -Encoding UTF8 -Value @"
[General]
useWin8PointerInput=true
"@
}

# --- interactive job runner ---------------------------------------------------
Set-Content -Path C:\penflow\RunJob.ps1 -Encoding UTF8 -Value @'
try {
    & C:\penflow\job.ps1 *>&1 | Out-File -FilePath C:\penflow\job.log -Encoding UTF8
} catch {
    "JOB ERROR: $_" | Out-File -FilePath C:\penflow\job.log -Append -Encoding UTF8
} finally {
    Set-Content -Path C:\penflow\job.done -Value 'done'
}
'@
$action = New-ScheduledTaskAction -Execute 'powershell.exe' `
    -Argument '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File C:\penflow\RunJob.ps1'
$principal = New-ScheduledTaskPrincipal -UserId 'penflow' -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -ExecutionTimeLimit (New-TimeSpan -Hours 2)
Register-ScheduledTask -TaskName 'PenflowInteractive' -Action $action -Principal $principal `
    -Settings $settings -Force | Out-Null

Stop-Transcript | Out-Null
exit 0

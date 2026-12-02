# Installs the bundled Virtual Display Driver (MttVDD). Runs elevated: from
# the MSI (as SYSTEM, no desktop) and from the GUI's "Install VDD" button.
#
# The driver catalog is Authenticode-signed by SignPath Foundation, not
# with a Microsoft driver signature. Windows installs such a package only
# when its signer is a trusted publisher, and otherwise asks the user. The
# MSI installs silently, so nobody could answer: the install failed
# (0xE0000242) and left a virtual display device without a driver. So the
# signer certificate is trusted for the install only: added to the
# machine's Trusted Publishers if it wasn't there, removed again after.
# Only this exact certificate (pinned below, matching the VDD release
# fetch-vdd.ps1 pins) is accepted.
#
# A device node that already exists (an earlier failed install, a repair)
# gets the driver installed on it; a new node is created only if there is
# none, so repairs don't add virtual displays.
#
# Exit code: 0 on success, 2 on failure (the GUI's helper reads 1 as
# devcon's "done, reboot recommended").

$ErrorActionPreference = 'Stop'
$SignerThumbprint = '3CF8CF26D8BA266C3A483AB7D26D4A818E317D76'
$HardwareId = 'Root\MttVDD'

$devcon = Join-Path $PSScriptRoot 'devcon.exe'
$inf = Join-Path $PSScriptRoot 'MttVDD.inf'
$cat = Join-Path $PSScriptRoot 'mttvdd.cat'

try {
    $sig = Get-AuthenticodeSignature -FilePath $cat
    if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Thumbprint -ne $SignerThumbprint) {
        throw "unexpected signature on ${cat}: $($sig.Status), signer $($sig.SignerCertificate.Thumbprint)"
    }
    $cert = $sig.SignerCertificate

    $store = New-Object System.Security.Cryptography.X509Certificates.X509Store('TrustedPublisher', 'LocalMachine')
    $store.Open('ReadWrite')
    $alreadyTrusted = $store.Certificates.Find('FindByThumbprint', $SignerThumbprint, $false).Count -gt 0
    if (-not $alreadyTrusted) { $store.Add($cert) }
    try {
        $existing = (& $devcon find $HardwareId | Out-String) -notmatch 'No matching devices'
        if ($existing) {
            Write-Output "updating the driver on the existing $HardwareId device"
            & $devcon update $inf $HardwareId
        } else {
            Write-Output "creating the $HardwareId device"
            & $devcon install $inf $HardwareId
        }
        # 1 = done, reboot recommended; the display works without one.
        $code = $LASTEXITCODE
    } finally {
        if (-not $alreadyTrusted) { $store.Remove($cert) }
        $store.Close()
    }
    if ($code -ne 0 -and $code -ne 1) { throw "devcon exited with $code" }
    Write-Output 'Virtual Display Driver installed'
    exit 0
} catch {
    Write-Output "Virtual Display Driver install failed: $_"
    exit 2
}

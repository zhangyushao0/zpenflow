#Requires -RunAsAdministrator
<#
.SYNOPSIS
    One-time setup: let the current user manage Hyper-V VMs without elevation.

.DESCRIPTION
    Adds the invoking user to the local "Hyper-V Administrators" group. Members
    can create, start, stop and checkpoint VMs and use PowerShell Direct, which
    is everything the Penflow test VM tooling needs; no other rights change.

    Group membership applies at the next sign-in, so sign out and back in (or
    reboot) afterwards.

    Run from an elevated PowerShell:
        powershell -ExecutionPolicy Bypass -File tools\vm\Grant-HyperVAccess.ps1
#>
$ErrorActionPreference = 'Stop'

# The SID of the group is well-known (S-1-5-32-578); use it so this works on
# non-English Windows where the group name is localized.
$group = Get-LocalGroup -SID 'S-1-5-32-578'
$user = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name

$already = Get-LocalGroupMember -Group $group -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -eq $user }
if ($already) {
    Write-Host "$user is already in '$($group.Name)'."
} else {
    Add-LocalGroupMember -Group $group -Member $user
    Write-Host "Added $user to '$($group.Name)'."
}
Write-Host 'Sign out and back in for the membership to take effect.'

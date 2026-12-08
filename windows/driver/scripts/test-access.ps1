# Audivane DSP: check the control device ACL. MS-PL, see LICENSE.
# Run elevated, with the driver installed and nothing holding the control
# device open.
#
#   .\scripts\test-access.ps1 -Probe <path to driver-probe.exe>
#
# Creates a temporary standard user and runs "driver-probe open --as" for
# it (a fresh logon each time, so group changes apply): first outside
# "Audivane DSP Users", expecting access denied (Win32 error 5), then as a
# member, expecting success. Removes the user afterwards.
#
# -MechanismOnly skips the group and expects "not found" (error 2) both
# times, to check the logon path on a machine without the driver.

[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string]$Probe,
    [string]$Group = 'Audivane DSP Users',
    [switch]$MechanismOnly
)

$ErrorActionPreference = 'Stop'

if (-not ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated.'
}
if (-not (Test-Path $Probe)) { throw "driver-probe not found at $Probe" }
if (-not $MechanismOnly -and -not (Get-LocalGroup -Name $Group -ErrorAction SilentlyContinue)) {
    throw "Group '$Group' not found: install the driver with scripts\install.ps1 first."
}

$name = 'avtest' + (Get-Random -Minimum 10000 -Maximum 99999)
$chars = [char[]]'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!#%+'
$password = -join (1..24 | ForEach-Object { $chars | Get-Random }) + 'a1!'

function Invoke-Open {
    param([string]$Label)
    $env:AV_PROBE_PASSWORD = $password
    try {
        $text = & $Probe open --as $name 2>&1 | Out-String
        $exit = $LASTEXITCODE
    } finally {
        Remove-Item Env:\AV_PROBE_PASSWORD -ErrorAction SilentlyContinue
    }
    Write-Host "--- $Label (exit $exit)"
    Write-Host $text.TrimEnd()
    return $exit
}

$results = @()
try {
    New-LocalUser -Name $name -Password (ConvertTo-SecureString $password -AsPlainText -Force) `
        -AccountNeverExpires -PasswordNeverExpires -Description 'Temporary: Audivane DSP access test' | Out-Null
    Add-LocalGroupMember -Group 'Users' -Member $name -ErrorAction SilentlyContinue

    $exit = Invoke-Open 'non-member'
    $results += [pscustomobject]@{ Case = 'non-member'; Exit = $exit; Expected = if ($MechanismOnly) { 2 } else { 5 } }

    if (-not $MechanismOnly) {
        Add-LocalGroupMember -Group $Group -Member $name
    }
    $exit = Invoke-Open 'member'
    $results += [pscustomobject]@{ Case = 'member'; Exit = $exit; Expected = if ($MechanismOnly) { 2 } else { 0 } }
} finally {
    $user = Get-LocalUser -Name $name -ErrorAction SilentlyContinue
    if ($user) {
        $sid = $user.SID.Value
        Remove-LocalUser -Name $name
        Get-CimInstance Win32_UserProfile | Where-Object { $_.SID -eq $sid } |
            Remove-CimInstance -ErrorAction SilentlyContinue
    }
}

$results | Format-Table -AutoSize
if (@($results | Where-Object { $_.Exit -ne $_.Expected }).Count -gt 0) {
    Write-Host 'test-access: FAIL'
    exit 1
}
Write-Host 'test-access: PASS'

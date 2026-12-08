# Audivane DSP virtual audio driver: remove from a test machine.
# MS-PL, see LICENSE. Run elevated.
#
#   .\scripts\remove.ps1 [-RemoveGroup] [-Force]
#
# Removes every ROOT\AudivaneDsp devnode and deletes the driver package(s)
# from the driver store. Only when both succeeded and the driver has
# unloaded does it delete the service key and (with -RemoveGroup) the local
# group, so a failed or reboot-pending removal keeps its configuration.
#
# Refuses while a client holds \\.\AudivaneDsp open: the driver image then
# stays loaded after removal and a reinstall needs a reboot. -Force removes
# anyway.
#
# Exit code: 0 removed, 3010 a reboot finishes the removal, 1 failed.

[CmdletBinding()]
param(
    [string]$Group = 'Audivane DSP Users',
    [switch]$RemoveGroup,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'common.ps1')

Assert-Elevated

$problems = New-Object System.Collections.Generic.List[string]
$reboot = $false

# 1. A client holding the control device keeps the driver loaded.
$control = Test-ControlDevice
if ($control -eq 'busy' -and -not $Force) {
    throw 'A client has \\.\AudivaneDsp open. Close it first (or pass -Force and reboot afterwards).'
}

# 2. Devnodes, present or not.
foreach ($device in @(Get-AudivaneDevices)) {
    Write-Host "Removing device $($device.InstanceId)"
    pnputil.exe /remove-device $device.InstanceId | Out-Host
    switch ($LASTEXITCODE) {
        0 { }
        3010 { $reboot = $true }
        default { $problems.Add("remove-device $($device.InstanceId) failed ($LASTEXITCODE)") }
    }
}
$left = @(Get-AudivaneDevices)
if ($left.Count -gt 0 -and -not $reboot) {
    $problems.Add("devnode still present: $($left.InstanceId -join ', ')")
}

# 3. Driver store packages.
foreach ($oem in @(Get-AudivanePackages)) {
    Write-Host "Deleting driver package $oem"
    pnputil.exe /delete-driver $oem /uninstall | Out-Host
    switch ($LASTEXITCODE) {
        0 { }
        3010 { $reboot = $true }
        default { $problems.Add("delete-driver $oem failed ($LASTEXITCODE)") }
    }
}
$staged = @(Get-AudivanePackages)
if ($staged.Count -gt 0 -and -not $reboot) {
    $problems.Add("driver package still staged: $($staged -join ', ')")
}

# 4. The image must have unloaded before its service goes. A client that
#    reopened after step 1, or a pending removal, keeps it loaded.
$service = Get-DriverService
if ($service -and $service.State -ne 'Stopped') {
    $reboot = $true
    Write-Warning "The driver is still loaded ($($service.State)): a client may hold \\.\AudivaneDsp."
}

if ($problems.Count -gt 0) {
    $problems | ForEach-Object { Write-Warning $_ }
    Write-Warning 'Removal failed: kept the service settings and the group.'
    exit 1
}
if ($reboot) {
    Write-Warning 'Reboot to finish the removal, then run this script again to clear the service settings.'
    exit 3010
}

# 5. Configuration, now that nothing uses it.
if ($service) {
    sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "sc delete $ServiceName failed ($LASTEXITCODE): kept the service settings and the group."
        exit 1
    }
}
if (Test-Path $ServiceKey) {
    Remove-Item -Path $ServiceKey -Recurse -Force
}
if ($RemoveGroup -and (Get-LocalGroup -Name $Group -ErrorAction SilentlyContinue)) {
    Remove-LocalGroup -Name $Group
}
Write-Host 'Removed.'
exit 0

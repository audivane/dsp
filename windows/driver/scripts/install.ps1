# Audivane DSP virtual audio driver: install or update on a test machine.
# MS-PL, see LICENSE. Run elevated.
#
#   .\scripts\install.ps1 [-Package <dir>] [-User <name>] [-KmdfVerifier]
#
# 1. Checks everything it needs before changing anything: elevation, test
#    signing, the package files, the user account, pnputil and (for a new
#    devnode) devcon.
# 2. Creates the local group "Audivane DSP Users" if missing and adds the
#    user (default: the current user). Membership applies at next sign-in.
# 3. Writes the control device ACL (SYSTEM, Administrators, the group) to
#    the service's Parameters\ControlSddl, creating only missing keys, and
#    with -KmdfVerifier the KMDF verifier values.
# 4. Stages the package and creates the root devnode ROOT\AudivaneDsp, or
#    updates the existing one, then checks the devnode is bound to exactly
#    this package (found by its INF and binary, not its version) and the service
#    loads this package's binary. If Windows keeps an older package (a build
#    with the same version is not even staged), it reports "unchanged
#    binding".
# 5. Names the endpoints "DSP" and "Direct" (endpoint-names.ps1) unless the
#    user renamed them. A failure here only warns: the driver is installed.
#
# A failed attempt undoes what it changed: the values it wrote, a group,
# membership, key, staged package or devnode it created. If a devnode or
# package cannot be removed now, it keeps the ACL, service settings and
# group they may still need, and says so.
#
# Exit code: 0 installed, 3010 a reboot finishes the installation, 1 failed.

[CmdletBinding()]
param(
    [string]$Package,
    [string]$Group = 'Audivane DSP Users',
    [string]$User = [Security.Principal.WindowsIdentity]::GetCurrent().Name,
    [switch]$KmdfVerifier
)

$ErrorActionPreference = 'Stop'

. (Join-Path $PSScriptRoot 'common.ps1')

# Windows PowerShell 5.1 leaves $PSScriptRoot empty in parameter defaults.
if (-not $Package) { $Package = Join-Path $PSScriptRoot '..\out\package' }

#
# 1. Preflight: nothing below changes the machine.
#
Assert-Elevated

$bcd = bcdedit.exe /enum '{current}' | Out-String
if ($bcd -notmatch 'testsigning\s+Yes') {
    throw 'Test signing is off (bcdedit /set testsigning on, which needs Secure Boot off, then reboot).'
}

$Package = (Resolve-Path $Package).Path
$Inf = Join-Path $Package 'AudivaneDsp.inf'
foreach ($file in 'AudivaneDsp.inf', 'AudivaneDsp.sys', 'AudivaneDsp.cat') {
    if (-not (Test-Path (Join-Path $Package $file))) { throw "No $file in $Package (run build.ps1 first)" }
}
$packageVersion = Get-InfDriverVersion $Inf

if (-not (Get-Command pnputil.exe -ErrorAction SilentlyContinue)) { throw 'pnputil.exe not found' }

$existing = @(Get-AudivaneDevices)
$devcon = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Tools\10.0.26100.0\x64\devcon.exe'
if ($existing.Count -eq 0 -and -not (Test-Path $devcon)) {
    throw "devcon.exe not found at $devcon (needed to create the root devnode)"
}

try {
    $userSid = (New-Object Security.Principal.NTAccount($User)).Translate([Security.Principal.SecurityIdentifier])
} catch {
    throw "Unknown user '$User'"
}

#
# 2 to 4, recording what this attempt changed.
#
$params = Join-Path $ServiceKey 'Parameters'
$wdf = Join-Path $params 'Wdf'
$undo = [ordered]@{
    GroupCreated   = $false
    MemberAdded    = $false
    ServiceKeyNew  = -not (Test-Path $ServiceKey)
    Values         = @()     # @{ Key; Name; Existed; Old }
    StagedPackages = @()
    DevnodeCreated = $false
}

function Set-RegistryValue {
    param([string]$Key, [string]$Name, $Value, [string]$Type)
    if (-not (Test-Path $Key)) {
        # -Force creates missing parents; it is never used on an existing key,
        # where it would replace the key and drop its values.
        New-Item -Path $Key -Force | Out-Null
    }
    $old = Get-ItemProperty -Path $Key -Name $Name -ErrorAction SilentlyContinue
    $script:undo.Values += @{ Key = $Key; Name = $Name; Existed = [bool]$old; Old = $(if ($old) { $old.$Name }) }
    Set-ItemProperty -Path $Key -Name $Name -Value $Value -Type $Type
}

function Undo-Install {
    Write-Warning 'Undoing this attempt.'
    $residual = New-Object System.Collections.Generic.List[string]
    if ($undo.DevnodeCreated) {
        foreach ($device in @(Get-AudivaneDevices)) {
            pnputil.exe /remove-device $device.InstanceId | Out-Null
            if ($LASTEXITCODE -ne 0) { $residual.Add("devnode $($device.InstanceId) (pnputil exit $LASTEXITCODE)") }
        }
    }
    foreach ($oem in $undo.StagedPackages) {
        pnputil.exe /delete-driver $oem /uninstall | Out-Null
        if ($LASTEXITCODE -ne 0) { $residual.Add("package $oem (pnputil exit $LASTEXITCODE)") }
    }
    if ($residual.Count -gt 0) {
        # Still there, or going at the next reboot: keep what it may need.
        $residual | ForEach-Object { Write-Warning "Not undone: $_" }
        Write-Warning 'Kept the control device ACL, service settings and group. Reboot, then run remove.ps1.'
        return
    }
    [array]::Reverse($undo.Values)
    foreach ($v in $undo.Values) {
        if ($v.Existed) {
            Set-ItemProperty -Path $v.Key -Name $v.Name -Value $v.Old
        } else {
            Remove-ItemProperty -Path $v.Key -Name $v.Name -ErrorAction SilentlyContinue
        }
    }
    $service = Get-DriverService
    if ($undo.ServiceKeyNew -and -not $service -and (Test-Path $ServiceKey)) {
        Remove-Item -Path $ServiceKey -Recurse -Force
    }
    if ($undo.MemberAdded) { Remove-LocalGroupMember -Group $Group -Member $User -ErrorAction SilentlyContinue }
    if ($undo.GroupCreated) { Remove-LocalGroup -Name $Group -ErrorAction SilentlyContinue }
}

$reboot = $false
try {
    # 2. Group and membership.
    if (-not (Get-LocalGroup -Name $Group -ErrorAction SilentlyContinue)) {
        New-LocalGroup -Name $Group -Description 'May open the Audivane DSP driver control device' | Out-Null
        $undo.GroupCreated = $true
    }
    $groupSid = (Get-LocalGroup -Name $Group).SID.Value
    $isMember = @(Get-LocalGroupMember -Group $Group -ErrorAction SilentlyContinue |
        Where-Object { $_.SID.Value -eq $userSid.Value }).Count -gt 0
    if (-not $isMember) {
        Add-LocalGroupMember -Group $Group -Member $User
        $undo.MemberAdded = $true
    }

    # 3. Control device ACL: all access for SYSTEM and Administrators, read
    #    and write for the group. The driver reads it when it loads.
    $sddl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;$groupSid)"
    Set-RegistryValue -Key $params -Name 'ControlSddl' -Value $sddl -Type String
    if ($KmdfVerifier) {
        Set-RegistryValue -Key $wdf -Name 'VerifierOn' -Value 1 -Type DWord
        Set-RegistryValue -Key $wdf -Name 'VerboseOn' -Value 1 -Type DWord
    }

    # 4. Package and devnode.
    $before = @(Get-AudivanePackages)
    $addArgs = @('/add-driver', $Inf)
    if ($existing.Count -gt 0) { $addArgs += '/install' }
    pnputil.exe @addArgs | Out-Host
    $addExit = $LASTEXITCODE
    $undo.StagedPackages = @(Get-AudivanePackages | Where-Object { $before -notcontains $_ })
    switch ($addExit) {
        0 { }
        3010 { $reboot = $true }
        259 { }  # ERROR_NO_MORE_ITEMS: staged, no devnode needed an update
        default { throw "pnputil /add-driver failed ($addExit)" }
    }

    if ($existing.Count -eq 0) {
        & $devcon install $Inf $HardwareId | Out-Host
        $devconExit = $LASTEXITCODE
        $undo.DevnodeCreated = @(Get-AudivaneDevices).Count -gt 0
        switch ($devconExit) {
            0 { }
            1 { $reboot = $true }  # devcon: reboot required
            default { throw "devcon install failed ($devconExit)" }
        }
    }

    # The exact package, by content: builds can share a version.
    $published = Find-PublishedPackage $Package
    if (-not $published) {
        # pnputil keeps a staged package whose INF is identical (same
        # DriverVer) and does not stage the new binary.
        $kept = @(Get-AudivaneDevices | ForEach-Object { $b = Get-BoundDriver $_.InstanceId; "$($b.InfPath) $($b.Version)" })
        throw ("unchanged binding: Windows did not stage this package's binary, keeping a package with the same INF " +
            "(bound: $($kept -join ', ')). Build with a higher -DriverVersion.")
    }

    if ($reboot) {
        Write-Warning "Staged as $published. Reboot to finish the installation, then run this script again to check the device."
        exit 3010
    }

    # Verify: one devnode, started, bound to this package, and the service
    # loading this package's binary.
    Start-Sleep -Seconds 2
    $devices = @(Get-AudivaneDevices)
    if ($devices.Count -ne 1) { throw "expected one devnode, found $($devices.Count)" }
    $bound = Get-BoundDriver $devices[0].InstanceId
    if ($bound.InfPath -ne $published) {
        throw ("unchanged binding: Windows kept $($bound.InfPath) (version $($bound.Version)) and did not " +
            "bind this package ($published, version $packageVersion). Build with a higher -DriverVersion.")
    }
    $image = Get-ServiceImage
    if ((Get-FileHash -Path $image).Hash -ne (Get-FileHash -Path (Join-Path $Package 'AudivaneDsp.sys')).Hash) {
        throw "the service loads $image, not this package's binary"
    }
    if ($devices[0].Status -ne 'OK' -or $bound.Problem -ne 0) {
        throw "device not started (status $($devices[0].Status), problem $($bound.Problem))"
    }
} catch {
    Write-Warning "Install failed: $_"
    try { Undo-Install } catch { Write-Warning "Undo stopped: $_" }
    exit 1
}

$devices | Format-Table -AutoSize Status, InstanceId, FriendlyName
Write-Host "Installed $packageVersion ($published). Control device ACL: $sddl"

# 5. Endpoint names, after the install is complete: never undone.
$instanceId = $devices[0].InstanceId
& (Join-Path $PSScriptRoot 'endpoint-names.ps1') -InstanceId $instanceId
if ($LASTEXITCODE -ne 0) {
    Write-Warning "To retry naming, run scripts\endpoint-names.ps1 -InstanceId '$instanceId' once the endpoints appear."
}
exit 0

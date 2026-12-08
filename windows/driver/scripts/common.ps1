# Audivane DSP: helpers shared by install.ps1 and remove.ps1. MS-PL, see
# LICENSE. Dot-source it; it changes nothing on its own.
#
# Package discovery does not parse localized pnputil text: it uses
# "pnputil /enum-drivers /format xml" where available and otherwise reads
# the staged oem*.inf files for the driver's hardware ID. Discovery fails
# closed: an error throws instead of reading as "nothing found".

$HardwareId = 'ROOT\AudivaneDsp'
$ServiceName = 'AudivaneDsp'
$ServiceKey = "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName"
$OriginalInf = 'audivanedsp.inf'

function Assert-Elevated {
    $principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this script elevated.'
    }
}

# Every ROOT\AudivaneDsp devnode, present or not.
function Get-AudivaneDevices {
    @(Get-PnpDevice -ErrorAction Stop | Where-Object { $_.HardwareID -contains $HardwareId })
}

# Published names (oemNN.inf) of the staged Audivane DSP packages.
function Get-AudivanePackages {
    $xmlText = pnputil.exe /enum-drivers /format xml 2>$null | Out-String
    if ($LASTEXITCODE -eq 0 -and $xmlText.TrimStart().StartsWith('<?xml')) {
        $drivers = $null
        try { $drivers = @(([xml]$xmlText).PnpUtil.Driver) } catch { }
        # Use the XML only when it has the expected shape: a list of drivers,
        # each with a published and an original name.
        $known = $drivers -and $drivers.Count -gt 0 -and
            @($drivers | Where-Object { -not $_.DriverName -or -not $_.OriginalName }).Count -eq 0
        if ($known) {
            return @($drivers | Where-Object { $_.OriginalName -ieq $OriginalInf } | ForEach-Object { $_.DriverName })
        }
    }
    # Older pnputil or an unrecognised format: staged packages are copied to
    # %windir%\INF\oemNN.inf.
    $infDir = Join-Path $env:windir 'INF'
    @(Get-ChildItem -Path $infDir -Filter 'oem*.inf' -ErrorAction Stop |
        Where-Object { Select-String -Path $_.FullName -SimpleMatch -Quiet -Pattern $HardwareId -ErrorAction Stop } |
        ForEach-Object { $_.Name })
}

# The published name of the staged package with this package's content:
# the same INF and binary in its driver store folder. The catalogue is not
# compared: signing the same files again changes it, and Windows then keeps
# the package it already has. $null if none.
function Find-PublishedPackage {
    param([string]$Package)
    $want = @{}
    foreach ($file in 'AudivaneDsp.inf', 'AudivaneDsp.sys') {
        $want[$file] = (Get-FileHash -Path (Join-Path $Package $file) -ErrorAction Stop).Hash
    }
    foreach ($oem in @(Get-AudivanePackages)) {
        $info = Get-WindowsDriver -Online -Driver $oem -ErrorAction Stop | Select-Object -First 1
        $dir = Split-Path $info.OriginalFileName
        $same = $true
        foreach ($file in $want.Keys) {
            $path = Join-Path $dir $file
            if (-not (Test-Path $path) -or (Get-FileHash -Path $path -ErrorAction Stop).Hash -ne $want[$file]) {
                $same = $false
                break
            }
        }
        if ($same) { return $oem }
    }
    $null
}

# The kernel service for the driver, or $null if it does not exist.
function Get-DriverService {
    Get-CimInstance -ClassName Win32_SystemDriver -Filter "Name='$ServiceName'" -ErrorAction Stop
}

# The binary the service loads, as a file path.
function Get-ServiceImage {
    $image = (Get-ItemProperty -Path $ServiceKey -Name ImagePath -ErrorAction Stop).ImagePath
    $image -replace '^\\SystemRoot', $env:windir -replace '^\\\?\?\\', ''
}

# Version from a package INF's DriverVer line ("date,version").
function Get-InfDriverVersion {
    param([string]$Inf)
    $line = Select-String -Path $Inf -Pattern '^\s*DriverVer\s*=\s*([^,]+),\s*([0-9.]+)' | Select-Object -First 1
    if (-not $line) { throw "No DriverVer in $Inf" }
    $line.Matches[0].Groups[2].Value
}

# The INF and version a devnode is bound to.
function Get-BoundDriver {
    param([string]$InstanceId)
    [pscustomobject]@{
        InfPath = (Get-PnpDeviceProperty -InstanceId $InstanceId -KeyName DEVPKEY_Device_DriverInfPath).Data
        Version = (Get-PnpDeviceProperty -InstanceId $InstanceId -KeyName DEVPKEY_Device_DriverVersion).Data
        Problem = (Get-PnpDeviceProperty -InstanceId $InstanceId -KeyName DEVPKEY_Device_ProblemCode).Data
    }
}

if (-not ('AudivaneDsp.Native' -as [type])) {
    Add-Type -Namespace AudivaneDsp -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string name, uint access,
    uint share, System.IntPtr security, uint disposition, uint flags, System.IntPtr template);
'@
}

# 'free', 'busy' (a client holds it: one handle at a time), 'absent', or
# 'error <n>'. Access is GENERIC_READ | GENERIC_WRITE (0xC0000000, spelled
# out for PowerShell 5.1).
function Test-ControlDevice {
    $handle = [AudivaneDsp.Native]::CreateFileW('\\.\AudivaneDsp', [uint32]3221225472, 0, [IntPtr]::Zero, 3, 0,
        [IntPtr]::Zero)
    $err = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
    if (-not $handle.IsInvalid) {
        $handle.Dispose()
        return 'free'
    }
    switch ($err) {
        170 { 'busy' }
        2 { 'absent' }
        default { "error $err" }
    }
}

# Audivane DSP virtual audio driver: build, test-sign and verify.
# MS-PL, see LICENSE.
#
#   .\build.ps1                  # Release: restore, build, sign, infverif
#   .\build.ps1 -Configuration Debug
#   .\build.ps1 -NoSign          # build and package without signing
#   .\build.ps1 -DriverVersion 1.0.0.0   # pin the INF DriverVer version
#
# Output: out\package\ (AudivaneDsp.sys, .inf, .cat), ready for
# scripts\install.ps1. Signing uses the local test certificate from
# scripts\test-cert.ps1 (needs an elevated shell the first time).

[CmdletBinding()]
param(
    [ValidateSet('Release', 'Debug')]
    [string]$Configuration = 'Release',
    [switch]$NoSign,
    # DriverVer version, for example 1.0.0.0. Default: derived from the
    # build time.
    [ValidatePattern('^\d+\.\d+\.\d+\.\d+$')]
    [string]$DriverVersion
)

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$KitVersion = '10.0.26100.0'
$Kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10'

function Invoke-Checked {
    param([string]$Exe, [string[]]$Arguments)
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Exe failed with exit code $LASTEXITCODE"
    }
}

# Finds a WDK tool in the restored NuGet WDK first, then in the installed kit.
function Find-KitTool {
    param([string]$Name)
    $roots = @()
    $roots += Get-ChildItem -Directory -Path (Join-Path $PSScriptRoot 'packages') -Filter 'Microsoft.Windows.WDK.x64.*' -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName 'c' }
    $roots += $Kits
    foreach ($root in $roots) {
        foreach ($sub in @("bin\$KitVersion\x64", "bin\$KitVersion\x86", "Tools\$KitVersion\x64")) {
            $path = Join-Path $root (Join-Path $sub $Name)
            if (Test-Path $path) { return $path }
        }
    }
    throw "$Name not found (looked in the NuGet WDK and $Kits)"
}

# 1. Restore the pinned WDK and SDK packages.
$nuget = Get-Command nuget -ErrorAction SilentlyContinue
if ($nuget) {
    Invoke-Checked $nuget.Source @('restore', 'packages.config', '-PackagesDirectory', 'packages', '-NonInteractive')
} else {
    Write-Warning 'nuget.exe not found: building against the installed WDK'
}

# 2. Build.
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
# The 64-bit MSBuild: the NuGet WDK ships x64-host tools only (ApiValidator,
# InfVerif), and the WDK targets pick tools by the MSBuild host.
$msbuild = & $vswhere -products * -latest -requires Microsoft.Component.MSBuild -find 'MSBuild\**\Bin\amd64\MSBuild.exe' | Select-Object -First 1
if (-not $msbuild) { throw 'MSBuild not found' }
$msbuildArgs = @('AudivaneDsp.sln', '/m', '/nologo', '/v:minimal',
    "/p:Configuration=$Configuration", '/p:Platform=x64')
if ($DriverVersion) { $msbuildArgs += "/p:AvDriverVersion=$DriverVersion" }
Invoke-Checked $msbuild $msbuildArgs

# 3. Package: the driver, the stamped INF and (after signing) the catalogue.
$outDir = Join-Path $PSScriptRoot "out\$Configuration"
$pkg = Join-Path $PSScriptRoot 'out\package'
if (Test-Path $pkg) { Remove-Item -Recurse -Force $pkg }
New-Item -ItemType Directory -Path $pkg | Out-Null

Copy-Item (Join-Path $outDir 'AudivaneDsp.sys') $pkg
$inf = Get-ChildItem -Path $outDir -Recurse -Filter 'AudivaneDsp.inf' | Select-Object -First 1
if (-not $inf) { throw "stamped AudivaneDsp.inf not found under $outDir" }
Copy-Item $inf.FullName $pkg
Copy-Item (Join-Path $outDir 'AudivaneDsp.pdb') (Join-Path $PSScriptRoot 'out') -ErrorAction SilentlyContinue

$signtool = Find-KitTool 'signtool.exe'
$inf2cat = Find-KitTool 'Inf2Cat.exe'
$infverif = Find-KitTool 'infverif.exe'

# 4. Test-sign: the driver, then the catalogue built over the package.
if (-not $NoSign) {
    $thumbprint = & (Join-Path $PSScriptRoot 'scripts\test-cert.ps1')
    Invoke-Checked $signtool @('sign', '/q', '/fd', 'sha256', '/sm', '/s', 'My', '/sha1', $thumbprint,
        (Join-Path $pkg 'AudivaneDsp.sys'))
    Invoke-Checked $inf2cat @("/driver:$pkg", '/os:10_NI_X64', '/uselocaltime')
    Invoke-Checked $signtool @('sign', '/q', '/fd', 'sha256', '/sm', '/s', 'My', '/sha1', $thumbprint,
        (Join-Path $pkg 'AudivaneDsp.cat'))
}

# 5. INF checks required for attestation signing.
Invoke-Checked $infverif @('/w', '/v', (Join-Path $pkg 'AudivaneDsp.inf'))

Write-Host "Package ready: $pkg"

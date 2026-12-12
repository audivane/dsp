# Audivane DSP: driver submission CAB for Partner Center attestation
# signing. MS-PL, see LICENSE.
#
#   .\build.ps1 -NoSign
#   .\scripts\new-submission-cab.ps1 [-Sign]
#
# Packs the unsigned package from build.ps1 -NoSign (INF, SYS, a fresh
# unsigned catalog) and the matching PDB into one driver folder in a CAB.
# -Sign signs the CAB with packaging\windows\sign.ps1, which needs
# AUDIVANE_SIGNER and the EV certificate registered with Partner Center.
# Submit the CAB as described in packaging\windows\SIGNING.md.

[CmdletBinding()]
param(
    [string]$Package = (Join-Path $PSScriptRoot '..\out\package'),
    [string]$Symbols = (Join-Path $PSScriptRoot '..\out\AudivaneDsp.pdb'),
    [string]$Output = (Join-Path $PSScriptRoot '..\out\AudivaneDsp-submission.cab'),
    [switch]$Sign
)

$ErrorActionPreference = 'Stop'
$KitVersion = '10.0.26100.0'
$Kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10'

function Find-KitTool([string]$Name) {
    $roots = @(Get-ChildItem -Directory -Path (Join-Path $PSScriptRoot '..\packages') -Filter 'Microsoft.Windows.WDK.x64.*' -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName 'c' }) + $Kits
    foreach ($root in $roots) {
        foreach ($sub in @("bin\$KitVersion\x64", "bin\$KitVersion\x86", "Tools\$KitVersion\x64")) {
            $path = Join-Path $root (Join-Path $sub $Name)
            if (Test-Path $path) { return $path }
        }
    }
    throw "$Name not found (looked in the NuGet WDK and $Kits)"
}

function Invoke-Checked([string]$Exe, [string[]]$Arguments) {
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Exe failed with exit code $LASTEXITCODE" }
}

$Package = (Resolve-Path -LiteralPath $Package).Path
$Output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
$inf = Join-Path $Package 'AudivaneDsp.inf'
$sys = Join-Path $Package 'AudivaneDsp.sys'
foreach ($file in $inf, $sys, $Symbols) {
    if (-not (Test-Path -LiteralPath $file)) { throw "Missing $file. Run build.ps1 -NoSign first." }
}
# Microsoft signs the binary and the catalog. A test signature would only
# get in the way, so submissions start from an unsigned build.
if ((Get-AuthenticodeSignature -LiteralPath $sys).Status -ne 'NotSigned') {
    throw 'AudivaneDsp.sys is signed. Build the submission with build.ps1 -NoSign.'
}
$driverVer = (Select-String -LiteralPath $inf -Pattern '^\s*DriverVer\s*=\s*(.+)$' | Select-Object -First 1).Matches.Groups[1].Value.Trim()

$scratch = Join-Path ([IO.Path]::GetTempPath()) ('avdsp-cab-' + [Guid]::NewGuid().ToString('N'))
$folder = Join-Path $scratch 'AudivaneDsp'
New-Item -ItemType Directory -Path $folder | Out-Null
try {
    Copy-Item -LiteralPath $inf, $sys, $Symbols -Destination $folder
    Invoke-Checked (Find-KitTool 'Inf2Cat.exe') @("/driver:$folder", '/os:10_NI_X64', '/uselocaltime')
    Invoke-Checked (Find-KitTool 'infverif.exe') @('/w', '/v', (Join-Path $folder 'AudivaneDsp.inf'))

    # One driver folder, never files at the CAB root.
    $ddf = Join-Path $scratch 'submission.ddf'
    $lines = @(
        '.OPTION EXPLICIT',
        '.Set CabinetFileCountThreshold=0',
        '.Set FolderFileCountThreshold=0',
        '.Set FolderSizeThreshold=0',
        '.Set MaxCabinetSize=0',
        '.Set MaxDiskFileCount=0',
        '.Set MaxDiskSize=0',
        '.Set CompressionType=MSZIP',
        '.Set Cabinet=on',
        '.Set Compress=on',
        ".Set DiskDirectoryTemplate=""$scratch""",
        '.Set CabinetNameTemplate=submission.cab',
        '.Set DestinationDir=AudivaneDsp'
    )
    foreach ($name in 'AudivaneDsp.inf', 'AudivaneDsp.sys', 'AudivaneDsp.cat', 'AudivaneDsp.pdb') {
        $lines += '"' + (Join-Path $folder $name) + '"'
    }
    Set-Content -LiteralPath $ddf -Value $lines -Encoding ASCII
    Push-Location $scratch
    try {
        Invoke-Checked (Join-Path ([Environment]::SystemDirectory) 'makecab.exe') @('/F', $ddf)
    } finally {
        Pop-Location
    }
    $cab = Join-Path $scratch 'submission.cab'
    if ($Sign) {
        if (-not $env:AUDIVANE_SIGNER) { throw '-Sign needs AUDIVANE_SIGNER (see packaging\windows\SIGNING.md).' }
        & (Join-Path $PSScriptRoot '..\..\..\packaging\windows\sign.ps1') -Path $cab
    }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Output) | Out-Null
    Copy-Item -LiteralPath $cab -Destination $Output -Force
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

& (Join-Path ([Environment]::SystemDirectory) 'expand.exe') -D $Output
Write-Host "Submission CAB: $Output (DriverVer $driverVer)"

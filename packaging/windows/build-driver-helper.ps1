# SPDX-License-Identifier: AGPL-3.0-only
# Run on Windows against a completed x64 driver package from this source revision.
#
#   -SigningMode local    (default) unsigned package from windows\driver\build.ps1
#                         -NoSign. Setup on each machine signs the catalog with a
#                         new certificate whose key it never keeps, and trusts
#                         only that certificate. For testers.
#   -SigningMode test     package test-signed by windows\driver\build.ps1. The
#                         public certificate that signs its catalog is embedded,
#                         and setup trusts it on the target machine. For the
#                         development machine.
#   -SigningMode release  package returned by Microsoft (attestation or WHQL).
#                         Nothing extra is embedded and setup trusts nothing.
#
#   -PlayerOut            audivane_player_out.dll (cargo build --release -p
#                         audivane-player-out, x86_64-pc-windows-msvc): the
#                         limited version's player outputs, embedded and
#                         registered by the helper.
#
# When AUDIVANE_SIGNER is set, sign.ps1 Authenticode-signs the player output
# DLL, the inner managed helper and the launcher. Unset, all stay unsigned.
# See SIGNING.md.
param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$PlayerOut,
    [Parameter(Mandatory)][string]$Output,
    [ValidateSet('local', 'test', 'release')][string]$SigningMode = 'local'
)

$ErrorActionPreference = 'Stop'
$Package = (Resolve-Path -LiteralPath $Package).Path
$PlayerOut = (Resolve-Path -LiteralPath $PlayerOut).Path
$driver = Join-Path $PSScriptRoot '..\..\windows\driver\scripts'
$source = Join-Path $PSScriptRoot 'driver-setup'
$csc = Join-Path ([Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()) 'csc.exe'
$Output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
$catalog = Join-Path $Package 'AudivaneDsp.cat'
$signature = Get-AuthenticodeSignature -LiteralPath $catalog
$signer = $signature.SignerCertificate
if ($SigningMode -eq 'local') {
    if ($signer) {
        throw "A local package needs the unsigned catalog from build.ps1 -NoSign (it is signed by $($signer.Subject))."
    }
} elseif (-not $signer) {
    throw 'The driver package must have a signed catalog. Use -SigningMode local for an unsigned package.'
} else {
    $selfSigned = [Convert]::ToBase64String($signer.SubjectName.RawData) -eq [Convert]::ToBase64String($signer.IssuerName.RawData)
}
if ($SigningMode -eq 'test') {
    if (-not $selfSigned) {
        throw "The catalog signer ($($signer.Subject)) is not a self-signed test certificate. Use -SigningMode release for a Microsoft-signed package."
    }
    $usage = $signer.Extensions | Where-Object { $_ -is [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension] }
    if (-not $usage -or @($usage.EnhancedKeyUsages | ForEach-Object Value) -notcontains '1.3.6.1.5.5.7.3.3') {
        throw 'The test certificate must allow code signing.'
    }
    $basic = $signer.Extensions | Where-Object { $_ -is [Security.Cryptography.X509Certificates.X509BasicConstraintsExtension] }
    if ($basic -and $basic.CertificateAuthority) { throw 'The test certificate must not be a certificate authority.' }
} elseif ($SigningMode -eq 'release') {
    if ($selfSigned -or $signature.Status -ne 'Valid' -or
        $signer.Subject -notlike '*O=Microsoft Corporation*' -or $signer.Issuer -notlike '*O=Microsoft Corporation*') {
        throw "A release package needs the Microsoft-signed catalog returned by Partner Center (signer $($signer.Subject), status $($signature.Status))."
    }
}
Add-Type -Path (Join-Path $source 'Pnp.cs')
[AudivaneSetup.Pnp]::VerifyCatalogFiles($catalog, @((Join-Path $Package 'AudivaneDsp.inf'), (Join-Path $Package 'AudivaneDsp.sys')))
$driverVer = (Select-String -LiteralPath (Join-Path $Package 'AudivaneDsp.inf') -Pattern '^\s*DriverVer\s*=\s*(.+)$' |
    Select-Object -First 1).Matches.Groups[1].Value.Trim()
$signedBy = if ($signer) { $signer.Subject } else { 'none (signed by setup on each machine)' }
Write-Host "Driver package: $SigningMode, DriverVer $driverVer, catalog signer $signedBy"

function Invoke-Sign([string]$Path) {
    if ($env:AUDIVANE_SIGNER) {
        & (Join-Path $PSScriptRoot 'sign.ps1') -Path $Path
    }
}

$scratch = Join-Path ([IO.Path]::GetTempPath()) ("avdsp-helper-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $scratch | Out-Null
$modeFile = Join-Path $scratch 'signing-mode.txt'
$managed = Join-Path $scratch 'AudivaneDriverManaged.exe'
try {
    Set-Content -LiteralPath $modeFile -Value $SigningMode -Encoding ASCII
    $playerOutDll = Join-Path $scratch 'audivane-player-out.dll'
    Copy-Item -LiteralPath $PlayerOut -Destination $playerOutDll
    Invoke-Sign $playerOutDll
    $cscArgs = '/nologo', '/target:exe', '/platform:x64', '/optimize+', '/warnaserror+',
        "/out:$managed", '/r:System.Windows.Forms.dll', (Join-Path $source 'Bootstrap.cs'),
        (Join-Path $source 'Routes.cs'), (Join-Path $source 'DesktopAccount.cs'), (Join-Path $driver 'Endpoints.cs'),
        (Join-Path $source 'Pnp.cs'), (Join-Path $source 'PlayerOut.cs'), "/resource:$modeFile,signing-mode.txt",
        "/resource:$playerOutDll,audivane-player-out.dll"
    if ($SigningMode -eq 'test') {
        $certificate = Join-Path $scratch 'test-signing.cer'
        [IO.File]::WriteAllBytes($certificate, $signer.RawData)
        $cscArgs += "/resource:$certificate,test-signing.cer"
    }

    foreach ($name in 'Machine.ps1', 'Pnp.cs') {
        $cscArgs += "/resource:$(Join-Path $source $name),$name"
    }
    foreach ($name in 'common.ps1', 'Endpoints.cs', 'endpoint-names.ps1') {
        $cscArgs += "/resource:$(Join-Path $driver $name),$name"
    }
    foreach ($name in 'AudivaneDsp.inf', 'AudivaneDsp.sys', 'AudivaneDsp.cat') {
        $cscArgs += "/resource:$(Join-Path $Package $name),$name"
    }
    & $csc @cscArgs
    if ($LASTEXITCODE -ne 0) { throw "Managed driver helper compilation failed ($LASTEXITCODE)." }
    Invoke-Sign $managed

    Copy-Item -LiteralPath (Join-Path $source 'Launcher.cpp') -Destination $scratch
    Set-Content -LiteralPath (Join-Path $scratch 'launcher.rc') -Value '101 RCDATA "AudivaneDriverManaged.exe"' -Encoding ASCII
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'The Visual Studio x64 C++ tools are required for the driver launcher.' }
    $dev = Join-Path $vs 'Common7\Tools\VsDevCmd.bat'
    Push-Location $scratch
    try {
        & $env:ComSpec /d /c ('call "' + $dev + '" -arch=amd64 -host_arch=amd64' +
            ' && rc /nologo launcher.rc && cl /nologo /O2 /MT /EHsc /std:c++17 /W4 /WX' +
            ' Launcher.cpp launcher.res advapi32.lib shell32.lib ole32.lib' +
            ' /link /DEPENDENTLOADFLAG:0x800 /out:AudivaneDriverSetup.exe')
        if ($LASTEXITCODE -ne 0) { throw "Native driver launcher compilation failed ($LASTEXITCODE)." }
        Invoke-Sign (Join-Path $scratch 'AudivaneDriverSetup.exe')
        Copy-Item -LiteralPath .\AudivaneDriverSetup.exe -Destination $Output -Force
    } finally {
        Pop-Location
    }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}

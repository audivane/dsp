# SPDX-License-Identifier: AGPL-3.0-only
#
# Authenticode-sign files in place on Windows, with an RFC 3161 timestamp.
# build-driver-helper.ps1 calls it for the driver helper and
# windows\driver\scripts\new-submission-cab.ps1 for the submission CAB.
# Configuration comes only from the environment (see SIGNING.md):
#
#   AUDIVANE_SIGNER unset   do nothing (unsigned build)
#   AUDIVANE_SIGNER=signtool          certificate in a Windows store (EV token)
#     AUDIVANE_SIGN_CERT_SHA1         certificate thumbprint
#     AUDIVANE_SIGN_MACHINE_STORE=1   look in LocalMachine\My, not CurrentUser\My
#     AUDIVANE_SIGN_TIMESTAMP_URL     RFC 3161 server of the certificate's CA
#   AUDIVANE_SIGNER=trusted-signing   Azure Trusted Signing
#     AUDIVANE_TRUSTED_SIGNING_DLIB      path to Azure.CodeSigning.Dlib.dll
#     AUDIVANE_TRUSTED_SIGNING_METADATA  metadata.json (endpoint, account, profile)
#     AUDIVANE_SIGN_TIMESTAMP_URL        default http://timestamp.acs.microsoft.com
#   AUDIVANE_SIGNTOOL                 optional signtool.exe path
#
# A configured signer that fails stops the build.
param([Parameter(Mandatory)][string[]]$Path)

$ErrorActionPreference = 'Stop'
if (-not $env:AUDIVANE_SIGNER) { return }

function Need([string]$Name) {
    $value = [Environment]::GetEnvironmentVariable($Name)
    if (-not $value) { throw "Set $Name to sign (see packaging\windows\SIGNING.md)." }
    $value
}

$signtool = $env:AUDIVANE_SIGNTOOL
if (-not $signtool) {
    $signtool = Get-ChildItem -Path (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin\*\x64\signtool.exe') -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $signtool) { throw 'signtool.exe not found. Install the Windows SDK or set AUDIVANE_SIGNTOOL.' }

$arguments = @('sign', '/fd', 'sha256', '/td', 'sha256', '/d', 'Audivane DSP')
switch ($env:AUDIVANE_SIGNER) {
    'signtool' {
        $arguments += '/sha1', (Need 'AUDIVANE_SIGN_CERT_SHA1'), '/tr', (Need 'AUDIVANE_SIGN_TIMESTAMP_URL')
        if ($env:AUDIVANE_SIGN_MACHINE_STORE -eq '1') { $arguments += '/sm' }
    }
    'trusted-signing' {
        $timestamp = if ($env:AUDIVANE_SIGN_TIMESTAMP_URL) { $env:AUDIVANE_SIGN_TIMESTAMP_URL } else { 'http://timestamp.acs.microsoft.com' }
        $arguments += '/tr', $timestamp, '/dlib', (Need 'AUDIVANE_TRUSTED_SIGNING_DLIB'),
            '/dmdf', (Need 'AUDIVANE_TRUSTED_SIGNING_METADATA')
    }
    default { throw "Unknown AUDIVANE_SIGNER '$($env:AUDIVANE_SIGNER)' (signtool or trusted-signing)." }
}

foreach ($file in $Path) {
    & $signtool @arguments $file
    if ($LASTEXITCODE -ne 0) { throw "signtool could not sign $file ($LASTEXITCODE)." }
    & $signtool verify /pa /q $file
    if ($LASTEXITCODE -ne 0) { throw "The signature on $file does not verify ($LASTEXITCODE)." }
}

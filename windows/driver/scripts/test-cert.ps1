# Audivane DSP: local test-signing certificate. MS-PL, see LICENSE.
#
# Ensures this build machine has a self-signed code-signing certificate in
# LocalMachine\My and is trusted (LocalMachine\Root and TrustedPublisher),
# then prints its thumbprint. Needs an elevated shell the first time.
#
# The private key is created non-exportable: it never leaves this machine
# and cannot be backed up. Test installers embed only the public
# certificate, and setup trusts it on each test machine. A certificate
# close to expiry, or a new build machine, simply gets a new one; setup
# trusts whichever certificate signs the package it installs.
#
# Test-signed drivers load only with `bcdedit /set testsigning on`, which
# needs Secure Boot off.

$ErrorActionPreference = 'Stop'

$Subject = 'CN=Audivane DSP Installer Test Signing'

$cert = Get-ChildItem Cert:\LocalMachine\My |
    Where-Object { $_.Subject -eq $Subject -and $_.HasPrivateKey -and $_.NotAfter -gt (Get-Date).AddDays(30) } |
    Sort-Object NotAfter -Descending | Select-Object -First 1

if (-not $cert) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $Subject `
        -CertStoreLocation Cert:\LocalMachine\My -KeyAlgorithm RSA -KeyLength 3072 `
        -KeyExportPolicy NonExportable -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(2)
}

# The development scripts (install.ps1) install the package directly, so this
# machine trusts its own certificate.
foreach ($store in @('Root', 'TrustedPublisher')) {
    $path = "Cert:\LocalMachine\$store"
    if (-not (Get-ChildItem $path | Where-Object { $_.Thumbprint -eq $cert.Thumbprint })) {
        $tmp = Join-Path $env:TEMP "audivane-test-cert-$($cert.Thumbprint).cer"
        Export-Certificate -Cert $cert -FilePath $tmp | Out-Null
        Import-Certificate -FilePath $tmp -CertStoreLocation $path | Out-Null
        Remove-Item $tmp
    }
}

$cert.Thumbprint

# Audivane DSP: local test-signing certificate. MS-PL, see LICENSE.
#
# Ensures a self-signed code-signing certificate exists in
# LocalMachine\My and is trusted (LocalMachine\Root and
# TrustedPublisher), then prints its thumbprint. Needs an elevated shell.
# Test-signed drivers load only with `bcdedit /set testsigning on`, which
# needs Secure Boot off.

$ErrorActionPreference = 'Stop'

$Subject = 'CN=Audivane DSP Test Signing'

$cert = Get-ChildItem Cert:\LocalMachine\My |
    Where-Object { $_.Subject -eq $Subject -and $_.NotAfter -gt (Get-Date).AddDays(30) } |
    Sort-Object NotAfter -Descending | Select-Object -First 1

if (-not $cert) {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $Subject `
        -CertStoreLocation Cert:\LocalMachine\My -KeyAlgorithm RSA -KeyLength 3072 `
        -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(3)
}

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

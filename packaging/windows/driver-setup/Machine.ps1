# SPDX-License-Identifier: AGPL-3.0-only
param(
    [Parameter(Mandatory)][ValidateSet('install', 'remove', 'resume')][string]$Action,
    [string]$Owner
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$env:PSModulePath = Join-Path $PSHOME 'Modules'
$env:Path = "$([Environment]::SystemDirectory);$([Environment]::GetFolderPath('Windows'))"
$env:TEMP = $PSScriptRoot
$env:TMP = $PSScriptRoot
. (Join-Path $PSScriptRoot 'common.ps1')
Assert-Elevated
Add-Type -Path (Join-Path $PSScriptRoot 'Pnp.cs')
Add-Type -Path (Join-Path $PSScriptRoot 'Endpoints.cs')

$Key = 'HKLM:\SOFTWARE\Audivane\DriverSetup'
$Parameters = Join-Path $ServiceKey 'Parameters'
$Group = 'Audivane DSP Users'
$GroupDescription = 'May open the Audivane DSP driver control device'
$Journal = Join-Path $PSScriptRoot 'resume.json'
$Log = Join-Path $PSScriptRoot 'resume.log'
$Request = Split-Path -Leaf $PSScriptRoot
$Task = "AudivaneDriverSetup-$Request"
$Inf = Join-Path $PSScriptRoot 'AudivaneDsp.inf'
$Sys = Join-Path $PSScriptRoot 'AudivaneDsp.sys'
$Cat = Join-Path $PSScriptRoot 'AudivaneDsp.cat'
$TestCertificate = Join-Path $PSScriptRoot 'test-signing.cer'
# A local build carries an unsigned catalog. Setup signs it on this machine
# with a new certificate whose key never leaves memory (New-LocalSignature).
$LocalSubject = 'CN=Audivane DSP Local Driver Signing'
# Setup records each store entry it adds as "<store>:<thumbprint>" and removes
# only those. Trust that was already present (imported by hand) is never touched.
$TrustStores = 'Root', 'TrustedPublisher'
$PnpUtil = Join-Path ([Environment]::SystemDirectory) 'pnputil.exe'
$PowerShell = Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'

function Get-Value($Path, $Name) {
    if (Test-Path -LiteralPath $Path) {
        $key = Get-Item -LiteralPath $Path
        try { $key.GetValue($Name) } finally { $key.Dispose() }
    }
}

function Write-Value($Path, $Name, $Value) {
    if (-not (Test-Path -LiteralPath $Path)) {
        New-Item -Path $Path -Force | Out-Null
    }
    Set-ItemProperty -LiteralPath $Path -Name $Name -Value $Value -Type String
}

function Remove-Value($Path, $Name) {
    Remove-ItemProperty -LiteralPath $Path -Name $Name -ErrorAction SilentlyContinue
}

function Invoke-Pnp([string[]]$Arguments, [int[]]$Allowed = @(0, 3010)) {
    $output = & $PnpUtil @Arguments | Out-String
    $code = $LASTEXITCODE
    if ($code -notin $Allowed) {
        throw "PnPUtil $($Arguments[0]) failed ($code). $($output.Trim())"
    }
    Write-Host $output.Trim()
    return $code
}

function Get-SigningMode {
    $mode = (Get-Content -LiteralPath (Join-Path $PSScriptRoot 'signing-mode.txt') -Raw).Trim()
    if ($mode -notin 'test', 'local', 'release') { throw 'Unknown driver signing mode.' }
    $mode
}

function Open-Store([string]$Name) {
    $store = [Security.Cryptography.X509Certificates.X509Store]::new($Name, 'LocalMachine')
    $store.Open('ReadWrite')
    $store
}

function Get-RecordedTrust {
    @(Get-Value $Key 'AddedTrust' | Where-Object { $_ })
}

function Write-RecordedTrust([string[]]$Entries) {
    $Entries = @($Entries | Where-Object { $_ } | Select-Object -Unique)
    if ($Entries.Count) {
        if (-not (Test-Path -LiteralPath $Key)) { New-Item -Path $Key -Force | Out-Null }
        Set-ItemProperty -LiteralPath $Key -Name 'AddedTrust' -Value $Entries -Type MultiString
    } else {
        Remove-Value $Key 'AddedTrust'
    }
}

function Add-Trust($State, $Certificate) {
    foreach ($name in $TrustStores) {
        $store = Open-Store $name
        try {
            if (-not $store.Certificates.Find('FindByThumbprint', $Certificate.Thumbprint, $false).Count) {
                $store.Add($Certificate)
                $State.AddedTrust = @($State.AddedTrust | Where-Object { $_ }) + "${name}:$($Certificate.Thumbprint)"
                Write-Host "Added the Audivane test certificate to the local machine $name store."
            }
        } finally {
            $store.Close()
        }
    }
}

# Removes recorded store entries and returns those Windows refused to remove.
function Remove-Trust([string[]]$Entries) {
    $left = @()
    foreach ($entry in @($Entries | Where-Object { $_ } | Select-Object -Unique)) {
        $name, $thumbprint = $entry -split ':', 2
        if ($name -notin $TrustStores -or $thumbprint -notmatch '^[0-9A-F]{40}$') {
            Write-Host "Ignored an unexpected trust record ($entry)."
            continue
        }
        try {
            $store = Open-Store $name
            try {
                foreach ($certificate in @($store.Certificates.Find('FindByThumbprint', $thumbprint, $false))) {
                    $store.Remove($certificate)
                    Write-Host "Removed the Audivane test certificate from the local machine $name store."
                }
            } finally {
                $store.Close()
            }
        } catch {
            Write-Host "Could not remove the Audivane test certificate from $name. $($_.Exception.Message)"
            $left += $entry
        }
    }
    , $left
}

# Takes back this attempt's additions. Anything Windows keeps stays recorded
# so that uninstall or a release install retries it.
function Undo-Trust($State) {
    $left = @(Remove-Trust $State.AddedTrust)
    $State.AddedTrust = @()
    if ($left.Count) { Write-RecordedTrust (@(Get-RecordedTrust) + $left) }
}

# Signs the catalog with a new self-signed certificate and returns its public
# part. The key is created in memory and is never written to disk or to a
# key store, so once this process ends nobody (Audivane included) can sign
# anything with it, and a crash cannot leave a usable key behind.
function New-LocalSignature {
    $x509 = 'Security.Cryptography.X509Certificates'
    $key = [Security.Cryptography.RSACng]::new(3072)
    try {
        if (-not $key.Key.IsEphemeral) { throw 'Windows did not create an in-memory signing key.' }
        $request = New-Object "$x509.CertificateRequest" $LocalSubject, $key,
            ([Security.Cryptography.HashAlgorithmName]::SHA256), ([Security.Cryptography.RSASignaturePadding]::Pkcs1)
        $usage = [Security.Cryptography.OidCollection]::new()
        $null = $usage.Add([Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.3'))
        $request.CertificateExtensions.Add((New-Object "$x509.X509EnhancedKeyUsageExtension" $usage, $false))
        $request.CertificateExtensions.Add((New-Object "$x509.X509BasicConstraintsExtension" $false, $false, 0, $true))
        $request.CertificateExtensions.Add((New-Object "$x509.X509KeyUsageExtension" (
            [Security.Cryptography.X509Certificates.X509KeyUsageFlags]::DigitalSignature), $true))
        $request.CertificateExtensions.Add((New-Object "$x509.X509SubjectKeyIdentifierExtension" $request.PublicKey, $false))
        $now = [DateTimeOffset]::UtcNow
        # No timestamp is possible offline, so the certificate outlives the
        # install: Windows checks the catalog again when it reinstalls the
        # device from the driver store.
        $signing = $request.CreateSelfSigned($now.AddDays(-1), $now.AddYears(30))
        try {
            $null = Set-AuthenticodeSignature -LiteralPath $Cat -Certificate $signing -HashAlgorithm SHA256
            $signer = (Get-AuthenticodeSignature -LiteralPath $Cat).SignerCertificate
            if (-not $signer -or $signer.Thumbprint -ne $signing.Thumbprint) {
                throw 'Windows could not sign the Audivane driver catalog on this machine.'
            }
            [Security.Cryptography.X509Certificates.X509Certificate2]::new($signing.RawData)
        } finally {
            $signing.Dispose()
        }
    } finally {
        $key.Dispose()
    }
}

# Windows keeps a staged package that has the same INF and SYS and ignores a
# newly signed catalog for it. A rerun of the same local build therefore uses
# the catalog that an earlier local install signed and recorded, and returns
# its certificate. A copy signed by anything else is deleted first, unless a
# device uses it.
function Use-StagedLocalCatalog($State) {
    $package = Find-PublishedPackage $PSScriptRoot
    if (-not $package) { return }
    $info = Get-WindowsDriver -Online -Driver $package -ErrorAction Stop | Select-Object -First 1
    $stored = Get-ChildItem -LiteralPath (Split-Path $info.OriginalFileName) -Filter '*.cat' | Select-Object -First 1
    $sig = if ($stored) { Get-AuthenticodeSignature -LiteralPath $stored.FullName }
    if ($sig -and $sig.Status -eq 'Valid' -and $sig.SignerCertificate.Subject -eq $LocalSubject -and
        @(Get-RecordedTrust) -contains "Root:$($sig.SignerCertificate.Thumbprint)") {
        Copy-Item -LiteralPath $stored.FullName -Destination $Cat -Force
        Write-Host "This Audivane driver is installed already ($package). Setup keeps its signature."
        return $sig.SignerCertificate
    }
    if ($State.OldPackage -eq $package) {
        throw 'The installed Audivane driver has the same files as this one but a different signature. Uninstall Audivane, then run setup again.'
    }
    Invoke-Pnp @('/delete-driver', $package) | Out-Null
    Write-Host "Removed an unused copy of this Audivane driver package ($package) with a different signature."
}

# The only step that reads the signing mode. A test package needs active Test
# Mode and its own embedded certificate. A local package needs active Test
# Mode and is signed here. A release package needs neither. All then use the
# same catalog checks and the same install path.
function Prepare-Trust($State) {
    $mode = Get-SigningMode
    if ($mode -ne 'release' -and -not [AudivaneSetup.Pnp]::TestMode()) {
        Write-Host 'This Audivane build has a test-signed audio driver. Turn on Windows Test Mode and restart, then run setup again. Nothing was changed.'
        exit 4001
    }

    $sig = Get-AuthenticodeSignature -LiteralPath $Cat
    if ($mode -eq 'local') {
        if ($sig.SignerCertificate) {
            Write-Host 'The driver catalog in this local Audivane build is signed already.'
            exit 4002
        }
        # Sign only a catalog that covers exactly these files.
        [AudivaneSetup.Pnp]::VerifyCatalogFiles($Cat, @($Inf, $Sys))
        $certificate = Use-StagedLocalCatalog $State
        if (-not $certificate) { $certificate = New-LocalSignature }
        $State.Signer = $certificate.Thumbprint
        Add-Trust $State $certificate
        $sig = Get-AuthenticodeSignature -LiteralPath $Cat
    } elseif ($mode -eq 'test') {
        $certificate = [Security.Cryptography.X509Certificates.X509Certificate2]::new($TestCertificate)
        if (-not $sig.SignerCertificate -or $sig.SignerCertificate.Thumbprint -ne $certificate.Thumbprint) {
            Write-Host 'The Audivane test certificate in this installer does not match the driver catalog signer.'
            exit 4002
        }
        Add-Trust $State $certificate
        $sig = Get-AuthenticodeSignature -LiteralPath $Cat
    }
    if ($sig.Status -ne 'Valid') {
        Undo-Trust $State
        Write-Host "Windows does not trust the Audivane driver catalog ($($sig.Status))."
        exit 4002
    }
    [AudivaneSetup.Pnp]::VerifyCatalogFiles($Cat, @($Inf, $Sys))
}

# True when a published package's catalog has a self-signed (test) signer.
function Test-TestSigned([string]$Package) {
    try {
        $info = Get-WindowsDriver -Online -Driver $Package -ErrorAction Stop | Select-Object -First 1
        $catalog = Get-ChildItem -LiteralPath (Split-Path $info.OriginalFileName) -Filter '*.cat' | Select-Object -First 1
        if (-not $catalog) { return $false }
        $signer = (Get-AuthenticodeSignature -LiteralPath $catalog.FullName).SignerCertificate
        return [bool]($signer -and [Convert]::ToBase64String($signer.SubjectName.RawData) -eq
            [Convert]::ToBase64String($signer.IssuerName.RawData))
    } catch {
        Write-Host "Could not read the signer of the current Audivane driver ($Package). $($_.Exception.Message)"
        return $false
    }
}

# A forced release bind leaves earlier test-signed packages in the driver
# store. Delete the unbound ones so that a later device reinstall cannot
# pick one. A package Windows still uses stays.
function Remove-TestPackages($State) {
    foreach ($package in @(Get-AudivanePackages | Where-Object { $_ -ne $State.Package })) {
        if (-not (Test-TestSigned $package)) { continue }
        try {
            Invoke-Pnp @('/delete-driver', $package) | Out-Null
            Write-Host "Removed the earlier test-signed Audivane driver package $package."
        } catch {
            Write-Host "Could not remove the test-signed Audivane driver package $package. $($_.Exception.Message)"
        }
    }
}

# Runs once a release or local driver is bound and recorded: the rollback
# window is closed, so trust and packages that earlier test installs added
# are no longer needed. A local install keeps only the certificate that
# signed its own catalog.
function Complete-Trust($State) {
    $mode = Get-SigningMode
    if ($mode -eq 'test') { return }
    try {
        $recorded = @(Get-RecordedTrust)
        $keep = @()
        if ($mode -eq 'local') {
            $keep = @($recorded | Where-Object { ($_ -split ':', 2)[1] -eq $State.Signer })
        }
        $drop = @($recorded | Where-Object { $_ -notin $keep })
        if ($drop.Count) {
            Write-RecordedTrust (@($keep) + @(Remove-Trust $drop))
        }
    } catch {
        Write-Host "Could not remove earlier Audivane test trust. $($_.Exception.Message)"
    }
    try {
        Remove-TestPackages $State
    } catch {
        Write-Host "Could not list earlier Audivane driver packages. $($_.Exception.Message)"
    }
    if ($mode -eq 'release') {
        Write-Host 'This Audivane driver is signed by Microsoft. Windows Test Mode is no longer needed for Audivane; setup leaves it unchanged.'
    }
}

function Get-Group {
    Get-LocalGroup -Name $Group -ErrorAction SilentlyContinue
}

function Assert-Owner($State) {
    $sid = [Security.Principal.SecurityIdentifier]::new($State.Owner)
    $null = $sid.Translate([Security.Principal.NTAccount])
    $recordedOwner = Get-Value $Key 'Owner'
    $recordedGroup = Get-Value $Key 'GroupSid'
    if ($recordedOwner -and $recordedOwner -ne $State.Owner) {
        throw 'Another Windows account owns the Audivane audio driver.'
    }

    $group = Get-Group
    if (-not $group) {
        if ($recordedGroup) { throw 'The recorded Audivane control group is missing.' }
        return
    }

    $members = @(Get-LocalGroupMember -SID $group.SID)
    $legacyAcl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;$($group.SID.Value))"
    # Adopt the group created by the development script when its original ACL
    # and its sole member agree with the existing driver's intended owner.
    $legacy = -not $recordedOwner -and -not $recordedGroup -and
        $group.Description -eq $GroupDescription -and $State.OldAcl -eq $legacyAcl
    $owned = $recordedOwner -eq $State.Owner -and $recordedGroup -eq $group.SID.Value
    if (($legacy -or $owned) -and $members.Count -eq 1 -and $members[0].SID.Value -eq $State.Owner) {
        $State.GroupSid = $group.SID.Value
        return
    }
    throw 'The Audivane DSP Users group has unexpected membership or ownership.'
}

function Install-Access($State) {
    if (-not $State.GroupSid) {
        $group = New-LocalGroup -Name $Group -Description $GroupDescription
        $State.GroupSid = $group.SID.Value
        $State.GroupCreated = $true
        $account = [Security.Principal.SecurityIdentifier]::new($State.Owner).Translate([Security.Principal.NTAccount])
        Add-LocalGroupMember -SID $group.SID -Member $account.Value
    }
    $acl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;$($State.GroupSid))(A;;GRGW;;;$($State.Owner))"
    if ($State.OldAcl -ne $acl) {
        Write-Value $Parameters 'ControlSddl' $acl
        $State.AclChanged = $true
    }
}

function Verify-Binding($State) {
    $devices = @(Get-AudivaneDevices)
    if ($devices.Count -ne 1 -or $devices[0].InstanceId -ne $State.Instance) {
        throw 'Windows did not retain a single Audivane audio device.'
    }
    $bound = Get-BoundDriver $State.Instance
    if ($bound.InfPath -ne $State.Package -or $bound.Problem -ne 0 -or $devices[0].Status -ne 'OK') {
        throw "Windows did not start the expected Audivane driver ($($State.Package)). Its binding is $($bound.InfPath), problem $($bound.Problem)."
    }
    $image = Get-ServiceImage
    if ((Get-FileHash -LiteralPath $image).Hash -ne (Get-FileHash -LiteralPath $Sys).Hash) {
        throw 'The Audivane service points to a different driver binary.'
    }
}

function Complete-Install($State) {
    Verify-Binding $State
    & $PowerShell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (
        Join-Path $PSScriptRoot 'endpoint-names.ps1') -InstanceId $State.Instance
    if ($LASTEXITCODE -ne 0) {
        throw 'Windows did not make both Audivane endpoints available for naming.'
    }
    Write-Value $Key 'Owner' $State.Owner
    Write-Value $Key 'GroupSid' $State.GroupSid
    # The engine reads this to explain a driver that stopped loading.
    Write-Value $Key 'SigningMode' (Get-SigningMode)
    Write-RecordedTrust (@(Get-RecordedTrust) + @($State.AddedTrust))
}

function Set-Pending($State) {
    $State | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $Journal -Encoding UTF8
    try {
        $script = Join-Path $PSScriptRoot 'Machine.ps1'
        $args = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $script + '" -Action resume'
        $taskAction = New-ScheduledTaskAction -Execute $PowerShell -Argument $args -WorkingDirectory $PSScriptRoot
        $trigger = New-ScheduledTaskTrigger -AtStartup
        $trigger.Delay = 'PT15S'
        $principal = New-ScheduledTaskPrincipal -UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
        Register-ScheduledTask -TaskName $Task -Action $taskAction -Trigger $trigger -Principal $principal -Settings $settings | Out-Null
        Write-Value $Key 'Request' $Request
        Write-Value $Key 'Operation' $State.Operation
        Write-Value $Key 'State' 'pending'
        Write-Host 'Windows needs a restart to complete Audivane driver setup.'
    } catch {
        Unregister-ScheduledTask -TaskName $Task -Confirm:$false -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $Journal -ErrorAction SilentlyContinue
        throw
    }
}

function Restore-Access($State) {
    if ($State.AclChanged) {
        if ($null -eq $State.OldAcl) {
            Remove-Value $Parameters 'ControlSddl'
            if (-not $State.HadParameters -and (Test-Path -LiteralPath $Parameters)) {
                $key = Get-Item -LiteralPath $Parameters
                if ($key.ValueCount -eq 0 -and $key.SubKeyCount -eq 0) { Remove-Item -LiteralPath $Parameters }
            }
            if (-not $State.HadService -and (Test-Path -LiteralPath $ServiceKey)) {
                $key = Get-Item -LiteralPath $ServiceKey
                if ($key.ValueCount -eq 0 -and $key.SubKeyCount -eq 0) { Remove-Item -LiteralPath $ServiceKey }
            }
        } else {
            Write-Value $Parameters 'ControlSddl' $State.OldAcl
        }
    }
}

function Undo-Install($State) {
    if ($State.CreatedInstance) {
        if (@(Get-AudivaneDevices | Where-Object InstanceId -eq $State.CreatedInstance).Count) {
            if ((Invoke-Pnp @('/remove-device', $State.CreatedInstance)) -eq 3010) { return $false }
        }
    } elseif ($State.OldPackage) {
        $bound = (Get-BoundDriver $State.Instance).InfPath
        if ($bound -ne $State.OldPackage) {
            Restore-Access $State
            if ([AudivaneSetup.Pnp]::Rollback($State.Instance)) { return $false }
            if ((Get-BoundDriver $State.Instance).InfPath -ne $State.OldPackage) {
                throw "Windows did not restore the previous Audivane package ($($State.OldPackage))."
            }
        }
    }
    foreach ($package in $State.Staged) {
        if (@(Get-AudivanePackages) -contains $package) {
            if ((Invoke-Pnp @('/delete-driver', $package)) -eq 3010) { return $false }
        }
    }
    Restore-Access $State
    if ($State.GroupCreated) {
        $group = Get-Group
        if ($group -and $group.SID.Value -eq $State.GroupSid) { Remove-LocalGroup -SID $group.SID }
    }
    Undo-Trust $State
    return $true
}

function Get-AudivaneEndpointNodes {
    # The exact circuit reference strings are present in the filter path even
    # for non-present endpoints. A friendly name alone is never evidence.
    foreach ($endpoint in [AudivaneSetup.Endpoints]::Render(15)) {
        if ($endpoint.Filter -match '^\{\d+\}\.\\\\\?\\root#media#\d+#\{6994ad04-93ef-11d0-a3cc-00a0c9223196\}\\audivane(dsp|direct)$' -and
            $endpoint.Id -match '^\{0\.0\.0\.00000000\}\.\{[\da-f-]{36}\}$') {
            "SWD\MMDEVAPI\$($endpoint.Id)"
        }
    }
}

function Remove-Driver($State) {
    $reboot = $false
    $State.EndpointNodes = @($State.EndpointNodes | Where-Object { $_ })
    $State.EndpointNodes += @(Get-AudivaneEndpointNodes)
    foreach ($device in @(Get-AudivaneDevices)) {
        if ((Invoke-Pnp @('/remove-device', $device.InstanceId)) -eq 3010) { $reboot = $true }
    }
    if ($reboot) { return $false }
    $service = Get-DriverService
    if ($service -and $service.State -ne 'Stopped') { return $false }
    foreach ($package in @(Get-AudivanePackages)) {
        if ((Invoke-Pnp @('/delete-driver', $package, '/uninstall')) -eq 3010) { $reboot = $true }
    }
    if ($reboot) { return $false }
    $State.EndpointNodes += @(Get-AudivaneEndpointNodes)
    foreach ($endpoint in ($State.EndpointNodes | Select-Object -Unique)) {
        if (Get-PnpDevice -InstanceId $endpoint -ErrorAction SilentlyContinue) {
            if ((Invoke-Pnp @('/remove-device', $endpoint)) -eq 3010) { $reboot = $true }
        }
    }
    if ($reboot) { return $false }
    if (@(Get-AudivaneDevices).Count -or @(Get-AudivanePackages).Count) {
        throw 'Windows still reports an Audivane device or package after removal.'
    }
    $group = Get-Group
    if ($State.GroupSid -and $group -and $State.GroupSid -eq $group.SID.Value) { Remove-LocalGroup -SID $group.SID }
    Remove-Value $Parameters 'ControlSddl'
    $left = @(Remove-Trust (Get-RecordedTrust))
    if (Test-Path -LiteralPath $Key) { Remove-Item -LiteralPath $Key }
    if ($left.Count) { Write-RecordedTrust $left }
    return $true
}

function Resume-Driver {
    $state = Get-Content -LiteralPath $Journal -Raw | ConvertFrom-Json
    $pending = $false
    try {
        if ($state.Operation -eq 'remove') {
            $pending = -not (Remove-Driver $state)
        } elseif ($state.Operation -eq 'rollback') {
            $pending = -not (Undo-Install $state)
            if (-not $pending) {
                Write-Value $Key 'Reason' $state.Reason
                Write-Value $Key 'State' 'failed'
            }
        } else {
            try {
                Complete-Install $state
                Write-Value $Key 'PackageHash' ((Get-FileHash -LiteralPath $Inf, $Sys, $Cat).Hash -join ':')
                Write-Value $Key 'State' 'ready'
                Complete-Trust $state
            } catch {
                $reason = $_.Exception.Message
                try {
                    $pending = -not (Undo-Install $state)
                    if ($pending) {
                        $state.Operation = 'rollback'
                        $state.Reason = $reason
                        Write-Value $Key 'Operation' 'rollback'
                    }
                } catch {
                    $reason += " Rollback failed. $($_.Exception.Message)"
                }
                if (-not $pending) { throw $reason }
            }
        }
    } catch {
        Write-Value $Key 'Reason' $_.Exception.Message
        Write-Value $Key 'State' 'failed'
        Write-Host $_.Exception.Message
    } finally {
        Stop-Transcript
    }
    if ($pending) {
        $state | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $Journal -Encoding UTF8
    } else {
        Unregister-ScheduledTask -TaskName $Task -Confirm:$false
        # Add-Type leaves framework compiler scratch in this protected folder.
        # The worker's current directory must be outside it before deletion.
        [Environment]::CurrentDirectory = [Environment]::SystemDirectory
        Set-Location ([Environment]::SystemDirectory)
        Remove-Item -LiteralPath $PSScriptRoot -Recurse -Force
        $parent = Split-Path -Parent $PSScriptRoot
        if (-not (Get-ChildItem -LiteralPath $parent -Force | Select-Object -First 1)) {
            Remove-Item -LiteralPath $parent
        }
    }
}

$mutexSecurity = [Security.AccessControl.MutexSecurity]::new()
foreach ($sid in 'S-1-5-18', 'S-1-5-32-544') {
    $identity = [Security.Principal.SecurityIdentifier]::new($sid)
    $mutexSecurity.AddAccessRule([Security.AccessControl.MutexAccessRule]::new($identity, 'FullControl', 'Allow'))
}
$created = $false
$mutex = [Threading.Mutex]::new($false, 'Global\AudivaneDriverSetup', [ref]$created, $mutexSecurity)
$locked = $false
try {
    try { $locked = $mutex.WaitOne(10000) } catch [Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another Audivane driver operation is running.' }
    if ($Action -eq 'resume') {
        if ((Get-Value $Key 'Request') -ne $Request) { throw 'The Audivane startup request no longer matches.' }
        Start-Transcript -LiteralPath $Log | Out-Null
        Resume-Driver
        exit 0
    }
    if ((Get-Value $Key 'State') -eq 'pending') { throw 'Restart Windows to finish the earlier Audivane driver operation.' }

    $state = [pscustomobject]@{
        Owner = $Owner
        GroupSid = $null
        GroupCreated = $false
        Instance = $null
        CreatedInstance = $null
        OldPackage = $null
        Package = $null
        HadParameters = Test-Path -LiteralPath $Parameters
        HadService = Test-Path -LiteralPath $ServiceKey
        OldAcl = Get-Value $Parameters 'ControlSddl'
        AclChanged = $false
        Staged = @()
        EndpointNodes = @()
        AddedTrust = @()
        Signer = $null
        ReplaceTest = $false
        Operation = $Action
        Reason = ''
    }

    Assert-Owner $state
    if ($Action -eq 'remove') {
        if (Remove-Driver $state) { exit 0 }
        Set-Pending $state
        exit 3010
    }

    $devices = @(Get-AudivaneDevices)
    if ($devices.Count -gt 1) { throw 'Windows reports more than one Audivane root device. Driver update would be ambiguous.' }
    if ($devices.Count -eq 1) {
        $state.Instance = $devices[0].InstanceId
        $state.OldPackage = (Get-BoundDriver $state.Instance).InfPath
    }
    $before = @(Get-AudivanePackages)
    try {
        Prepare-Trust $state
        # A release package replaces a test-signed driver even when a test build
        # made later has a higher DriverVer. Every other case keeps the newest.
        $state.ReplaceTest = (Get-SigningMode) -eq 'release' -and $state.OldPackage -and (Test-TestSigned $state.OldPackage)
        Install-Access $state
        if (-not $state.Instance) {
            Invoke-Pnp @('/add-driver', $Inf) | Out-Null
            $state.CreatedInstance = [AudivaneSetup.Pnp]::Register()
            $state.Instance = $state.CreatedInstance
        }
        $reboot = (Invoke-Pnp @('/add-driver', $Inf, '/install') @(0, 259, 3010)) -eq 3010
        $state.Package = Find-PublishedPackage $PSScriptRoot
        if ($state.ReplaceTest -and (-not $state.Package -or (Get-BoundDriver $state.Instance).InfPath -ne $state.Package)) {
            Write-Host 'Replacing the test-signed Audivane driver with the release driver.'
            if ([AudivaneSetup.Pnp]::ForceUpdate($HardwareId, $Inf)) { $reboot = $true }
            $state.Package = Find-PublishedPackage $PSScriptRoot
        }
        if (-not $state.Package) {
            throw 'Windows did not stage the expected driver. A changed package needs a newer DriverVer.'
        }
        if ($state.OldPackage -eq $state.Package -and $state.AclChanged -and -not $reboot) {
            $reboot = (Invoke-Pnp @('/restart-device', $state.Instance)) -eq 3010
        }
        $state.Staged = @(Get-AudivanePackages | Where-Object { $_ -notin $before })
        if ($reboot) {
            Set-Pending $state
            exit 3010
        }
        Complete-Install $state
        Complete-Trust $state
        exit 0
    } catch {
        $why = $_.Exception.Message
        try {
            $state.Staged = @(Get-AudivanePackages | Where-Object { $_ -notin $before })
            if (-not (Undo-Install $state)) {
                $state.Operation = 'rollback'
                $state.Reason = $why
                Set-Pending $state
                Write-Host "$why Restart Windows to finish rolling back the driver."
                exit 3011
            }
        } catch {
            $why += " Windows could not complete rollback. $($_.Exception.Message)"
        }
        throw $why
    }
} catch {
    Write-Host $_.Exception.Message
    exit 1
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}

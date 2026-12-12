# Audivane DSP virtual audio driver: name the driver's endpoints.
# MS-PL, see LICENSE. Run elevated.
#
#   .\scripts\endpoint-names.ps1 -InstanceId <devnode> [-TimeoutS 30] [-WhatIf]
#
# Windows names a new render endpoint after its form factor and the
# device, so both endpoints appear as "Speakers (Audivane)". This renames
# them "DSP" and "Direct" the way Sound settings renames an endpoint: it
# sets the endpoint's PKEY_Device_DeviceDesc through the audio policy
# service. Windows then shows "DSP (Audivane)" and "Direct (Audivane)".
#
# Each endpoint is found by its KS filter interface, which ends in the
# circuit name (\audivanedsp or \audivanedirect) and must belong to the
# specified devnode. Ambiguous matches are skipped. Only an endpoint that
# still has Windows' default name (the localized "Speakers") is renamed,
# so a name the user chose survives driver updates: Windows carries an
# endpoint's name over to the endpoint that replaces it on an update.
# A custom name equal to the default is indistinguishable from the default.
#
# install.ps1 runs this after installing or updating the driver, and the
# real installer must do the same. Windows creates the endpoints a moment
# after the device starts, so it waits up to -TimeoutS for both.
#
# Exit code: 0 both endpoints named (or kept the user's name), 1 failed.

[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string]$InstanceId,
    [int]$TimeoutS = 30
)

$ErrorActionPreference = 'Stop'

# Circuit (KS filter reference string) to endpoint name.
$Names = [ordered]@{ audivanedsp = 'DSP'; audivanedirect = 'Direct' }

if (-not ('AudivaneSetup.Endpoints' -as [type])) {
    Add-Type -Path (Join-Path $PSScriptRoot 'Endpoints.cs')
}

function Find-Endpoints {
    $matchesByCircuit = @{}
    foreach ($e in [AudivaneSetup.Endpoints]::Render()) {
        foreach ($circuit in $Names.Keys) {
            if ($e.Filter.EndsWith("\$circuit", [StringComparison]::OrdinalIgnoreCase) -and
                [AudivaneSetup.Endpoints]::InterfaceInstanceId($e.Filter) -ieq $InstanceId) {
                $matchesByCircuit[$circuit] += @($e)
            }
        }
    }
    $matchesByCircuit
}

try {
    $defaults = @('Speakers', [AudivaneSetup.Endpoints]::DefaultSpeakersName()) | Where-Object { $_ } | Select-Object -Unique
    $deadline = (Get-Date).AddSeconds($TimeoutS)
    while ($true) {
        $found = Find-Endpoints
        $complete = @($Names.Keys | Where-Object {
            $found[$_].Count -eq 1 -and $found[$_][0].Description
        }).Count -eq $Names.Count
        if ($complete -or (Get-Date) -ge $deadline) { break }
        Start-Sleep -Milliseconds 500
    }

    $failed = $false
    foreach ($circuit in $Names.Keys) {
        $candidates = $found[$circuit]
        $name = $Names[$circuit]
        if ($candidates.Count -gt 1) {
            Write-Warning "Multiple endpoints match $circuit on $InstanceId. Skipping the rename."
            $failed = $true
            continue
        }
        $e = $candidates | Select-Object -First 1
        if (-not $e.Description) {
            Write-Warning "No readable endpoint for $circuit on $InstanceId after $TimeoutS s."
            $failed = $true
        } elseif ($e.Description -ceq $name) {
            Write-Host "$circuit`: already named $name"
        } elseif ($defaults -notcontains $e.Description) {
            Write-Host "$circuit`: keeping the name `"$($e.Description)`""
        } elseif ($PSCmdlet.ShouldProcess("$circuit endpoint $($e.Id)", "rename `"$($e.Description)`" to `"$name`"")) {
            $current = (Find-Endpoints)[$circuit]
            if ($current.Count -ne 1 -or $current[0].Id -ine $e.Id -or -not $current[0].Description) {
                Write-Warning "The match for $circuit changed before the rename. Skipping the rename."
                $failed = $true
            } elseif ($defaults -notcontains $current[0].Description) {
                Write-Host "$circuit`: keeping the name `"$($current[0].Description)`""
            } else {
                [AudivaneSetup.Endpoints]::SetDescription($e.Id, $name)
                Write-Host "$circuit`: renamed `"$($current[0].Description)`" to $name"
            }
        }
    }
    if ($failed) { exit 1 }
} catch {
    Write-Warning "Naming the endpoints failed: $_"
    exit 1
}
exit 0

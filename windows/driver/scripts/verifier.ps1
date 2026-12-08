# Audivane DSP: Driver Verifier for AudivaneDsp.sys. MS-PL, see LICENSE.
# Run elevated; changes take effect after a reboot.
#
#   .\scripts\verifier.ps1 -On     # standard checks (includes DDI compliance)
#   .\scripts\verifier.ps1 -Off    # verifier /reset: clears ALL verifier settings
#   .\scripts\verifier.ps1         # show current settings
#
# -On also sets boot mode "resetonbootfail", so a driver that fails during
# boot does not leave the machine in a bugcheck loop.

[CmdletBinding()]
param([switch]$On, [switch]$Off)

$ErrorActionPreference = 'Stop'

if ($On) {
    verifier.exe /standard /driver AudivaneDsp.sys | Out-Null
    verifier.exe /bootmode resetonbootfail | Out-Null
} elseif ($Off) {
    verifier.exe /reset | Out-Null
}
verifier.exe /querysettings

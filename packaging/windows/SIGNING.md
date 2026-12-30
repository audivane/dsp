# Windows signing

The Windows installer has two signing switches. Each one is configuration
only, and they do not depend on each other:

| Switch | Values |
| --- | --- |
| Driver signing mode (baked into the driver helper) | `-SigningMode local` (default, for testers): unsigned package from `windows\driver\build.ps1 -NoSign`, signed by setup on each machine. `-SigningMode test` (development machine): package test-signed by `windows\driver\build.ps1`. `-SigningMode release`: Microsoft-signed package returned by Partner Center |
| App Authenticode (`AUDIVANE_SIGNER`) | unset: unsigned app, helper and setup. Set: every executable, the uninstaller and the setup are signed and timestamped |

All combinations build with the same commands and install through the
same setup flow: install, upgrade, rollback, restart and uninstall are one
code path. The driver mode changes only the trust steps in
`driver-setup/Machine.ps1` (`Prepare-Trust` before the install,
`Complete-Trust` after it):

| Step | `local` | `test` | `release` |
| --- | --- | --- | --- |
| Windows Test Mode required for the driver | yes | yes | no |
| Catalog signer | a new certificate made by setup, key never stored | the embedded test certificate | Microsoft |
| Trust added (Root and Trusted Publishers) | that certificate | the embedded certificate, where missing | none |
| Catalog and file checks | yes, before signing and after | yes | yes |
| After the install completes | removes other recorded trust and unused test-signed Audivane packages | nothing | removes all recorded trust and unused test-signed Audivane packages |

## Player mode and System-wide mode

User-facing copy calls the installer tiers Player mode (`limited`) and
System-wide mode (`full`, `full-release`). The `/TIER=limited` flag and the
internal tier names stay. Setup picks the mode before the administrator
prompt and before it stops the engine (the helper's unelevated
`preflight`):

| Driver mode | Test Mode | Mode (tier) | Driver | Player outputs |
| --- | --- | --- | --- | --- |
| `release` | any | System-wide (`full-release`) | installed, no Test Mode check | registered (a failure is a warning) |
| `local` or `test` | on | System-wide (`full`) | installed | registered (a failure is a warning) |
| `local` or `test` | off | Player (`limited`) | none, an existing one is removed | registered |
| any, with `/TIER=limited` | any | Player (`limited`) | none, an existing one is removed | registered |

Player mode plays to the DAC (WASAPI exclusive, all DSP) but has no
Audivane Windows outputs, so no routing and no endpoint volume. 64-bit
players play to it through its player outputs: in the player, choose the
Audivane DSP or Audivane Direct output. The finish page says how to get
System-wide mode; the installation details list the Test Mode steps. In
System-wide mode the player outputs sit next to the Windows outputs, and
the engine plays one input at a time, first come, first served.

The player outputs are one in-process DLL (`crates/player-out`) with two
drivers. Players read the list machine-wide, so Player mode has one
administrator prompt: the helper's `limited` step copies the DLL to
`%ProgramFiles%\Audivane\player-out\` (writable by administrators only, as
a DLL users could replace would load into elevated players), registers both
class IDs and records them in `HKLM\SOFTWARE\Audivane\PlayerOut`.
Uninstall removes exactly those entries and the DLL (one a player still has
loaded goes at the next restart). Every install registers them again, so
an update replaces the DLL the same way. Each output
offers the rates Audivane opens it at on the current DAC (Direct: the
DAC's native rates), and a rate change in a running player is confirmed
once the DAC plays it.
Setup never runs `bcdedit`. The elevated Test Mode check in `Prepare-Trust`
stays: if Test Mode is turned off between the check and the administrator
prompt, the System-wide install fails and rolls back as before.

Moving between modes:

- **Player to System-wide.** Turn on Test Mode, restart, run setup again:
  the normal install path. The player outputs stay registered next to the
  driver.
- **System-wide, then Test Mode turned off.** The driver stops loading. Nothing is
  removed; the engine reports `not_loaded` with the reason and the app shows
  it.
- **Player over System-wide** (setup with Test Mode off, or `/TIER=limited`). Setup
  removes the driver through the uninstall path (`Remove-Driver`) and
  registers the player outputs in the same elevated step, after the
  engine gave its routes back to the normal Windows outputs. It keeps the
  Audivane routes (`%LOCALAPPDATA%\Audivane\DSP\route-intent.xml`, with the
  defaults right after the removal). A later System-wide install restores them once
  Windows has settled the new endpoints, except where the user changed a
  route in the meantime, then deletes the file. A removal that needs a
  restart finishes at the next one; the app installs meanwhile.
- **First System-wide install.** With no Audivane endpoints before it and no saved
  routes, setup makes "DSP (Audivane)" the Windows default for every role
  (Windows would otherwise pick whichever new endpoint becomes active first).
  A role the user set in the meantime is kept.
- Presets, configuration and the DAC choice are never touched.

The engine reports the driver in `status.windows_endpoints.driver`
(`docs/control-plane.md`).

## Stages and upgrades

| Stage | Driver | Test Mode | What the tester runs |
| --- | --- | --- | --- |
| A. Development machine | test (or local) | on | the setup exe |
| B. More testers | local | on | the setup exe |
| C. Signed builds | release | not needed | the setup exe |

App signing can arrive before, with or after stage C. Moving between stages
in any order needs no manual step:

- **A or B, test or local build.** Setup checks Test Mode before the
  administrator prompt and before it stops the engine. If Test Mode is off,
  setup installs Player mode and explains how to get System-wide mode (see
  Player mode and System-wide mode). Setup never runs `bcdedit`. With Test
  Mode on, the elevated helper adds the certificate that signs the driver
  catalog to the local machine Root and Trusted Publishers stores. At most
  one restart follows, the same one Windows already asks for when a driver
  update needs it.
- **Local build.** The helper carries the unsigned catalog. The elevated
  step checks that it covers exactly the embedded INF and SYS, creates a
  self-signed code signing certificate (`CN=Audivane DSP Local Driver
  Signing`) with a key that exists only in memory, signs the catalog,
  trusts only the public certificate and discards the key. Nothing is
  written to a key store, so nobody, including Audivane, can sign anything
  that the machine trusts, and a crash cannot leave a usable key behind.
  Each install of a new driver makes a new certificate. Once that install
  is complete (after a restart, if Windows needs one), setup removes the
  trust it recorded for earlier certificates (including the shared test
  certificate of an earlier test build) and deletes the earlier test-signed
  Audivane packages that no device uses. A failed install takes back only
  its own certificate, so the previous driver stays trusted. Running the
  same build again keeps the signature that is already installed (Windows
  keeps a package with the same files), so no new certificate is made.
- **Bookkeeping.** Setup records each store entry it added
  (`HKLM\SOFTWARE\Audivane\DriverSetup`, value `AddedTrust`). A failed or
  rolled back install takes back its own additions. Uninstall removes the
  recorded entries after the driver is gone. Trust that was already present,
  such as a certificate imported by hand on a development machine, has no
  record and is never removed.
- **New test certificate.** A test build trusts whichever certificate signs
  the package it installs and records it. Older recorded certificates stay
  until uninstall, a local build or stage C.
- **C, release build over a test or local install.** No Test Mode check and no
  certificate import. Once the Microsoft-signed driver is bound, setup removes
  the test trust it recorded earlier, deletes earlier test-signed Audivane
  packages that no device uses (so a later device reinstall cannot pick
  one), and notes that Test Mode is no longer needed for Audivane. It does
  not turn Test Mode off.
- **Back to a test or local build after C** (for example on a development
  machine): the build trusts its certificate again and records it.

### DriverVer

`build.ps1` sets the INF DriverVer from the UTC build time
(`<yyyy>.<MMdd>.<HHmm>.<ss>`), and setup installs a newer DriverVer over an
older one, except that a release driver always replaces a test-signed one,
even one built after the submission.

## Test builds

For testers (local signing; the build machine needs no certificate):

```powershell
.\windows\driver\build.ps1 -NoSign
.\packaging\windows\build-driver-helper.ps1 -Package .\windows\driver\out\package -PlayerOut .\audivane_player_out.dll -Output .\audivane-driver-setup.exe
```

`build.ps1 -NoSign` leaves the SYS unsigned and writes an unsigned Inf2Cat
catalog. Test Mode loads the SYS through the catalog that setup signs, so
no embedded signature is needed. The helper build refuses a signed catalog
in this mode.

For the development machine (shared test certificate), from an elevated
PowerShell the first time:

```powershell
.\windows\driver\build.ps1
.\packaging\windows\build-driver-helper.ps1 -Package .\windows\driver\out\package -PlayerOut .\audivane_player_out.dll -Output .\audivane-driver-setup.exe -SigningMode test
```

`windows\driver\scripts\test-cert.ps1` (run by `build.ps1`) creates
`CN=Audivane DSP Installer Test Signing` in `LocalMachine\My` with a
non-exportable key that is valid for two years, and trusts it on the build
machine. A fresh build machine creates its own certificate the same way. It
is replaced automatically within 30 days of expiry. Because the key cannot
be exported, a lost build machine means a new certificate, and setup handles
that like any rotation.

The helper build embeds only the public certificate exported from the catalog
signer. It refuses a signer that is not self-signed, lacks the code signing
usage or is a certificate authority.

Every machine that runs a test build trusts this certificate for code
signing until Audivane is uninstalled or a local or release build replaces
it, and whoever holds its key can sign code for all of them. Give test
builds to the development machine only, and local builds to testers.

## Driver attestation signing (stage C)

1. Build an unsigned package with a new DriverVer (the same build as a
   local test build) and make the submission CAB (from an elevated
   PowerShell on the Windows build machine):

   ```powershell
   .\windows\driver\build.ps1 -NoSign
   .\windows\driver\scripts\new-submission-cab.ps1 -Sign
   ```

   The CAB holds INF, SYS, an unsigned catalog and the PDB in one driver
   folder. `-Sign` signs it with `sign.ps1` and the EV certificate registered
   in Partner Center (see App signing for the settings).
2. In the Partner Center hardware dashboard, submit the CAB for attestation
   signing, Windows 11 x64.
3. Download the signed package, unpack it, and build the helper from it:

   ```powershell
   .\packaging\windows\build-driver-helper.ps1 -Package <unpacked driver folder> -PlayerOut .\audivane_player_out.dll -Output .\audivane-driver-setup.exe -SigningMode release
   ```

   The helper build refuses a catalog that Windows does not trust or that is
   not signed by Microsoft, so a test package cannot ship as a release.
4. Before the first release, test the installer on stock Windows 11 with
   Secure Boot and Memory Integrity on and Test Mode off.

## App signing

Set `AUDIVANE_SIGNER` and its settings in the environment (never in the
repository). With it unset, builds stay unsigned. A configured signer that
fails stops the build. Every signature has an RFC 3161 timestamp.

On Linux, `build-installer.sh` signs the staged engine executables and the
driver helper with `packaging/windows/sign.sh` before it pins the helper's
size and hash, and passes the same hook to Tauri, which signs the app, the
uninstaller, the NSIS plugins and the setup. A helper that is already signed
on Windows is kept as it is.

| `AUDIVANE_SIGNER` | Settings |
| --- | --- |
| `osslsigncode` (EV or OV certificate) | `AUDIVANE_SIGN_TIMESTAMP_URL`; a PKCS#11 token (`AUDIVANE_SIGN_PKCS11_MODULE`, `AUDIVANE_SIGN_KEY`, `AUDIVANE_SIGN_CERT`) or a PFX (`AUDIVANE_SIGN_PFX`); optional `AUDIVANE_SIGN_PASSWORD_FILE` |
| `trusted-signing` (Azure Trusted Signing, through `jsign`) | `AUDIVANE_TRUSTED_SIGNING_ENDPOINT`, `AUDIVANE_TRUSTED_SIGNING_ACCOUNT`, `AUDIVANE_TRUSTED_SIGNING_PROFILE`; token from `az` or `AUDIVANE_TRUSTED_SIGNING_TOKEN_FILE` |

On Windows, `packaging\windows\sign.ps1` signs the inner driver helper and
its launcher in `build-driver-helper.ps1`, and the submission CAB:

| `AUDIVANE_SIGNER` | Settings |
| --- | --- |
| `signtool` (certificate in a Windows store, such as an EV token) | `AUDIVANE_SIGN_CERT_SHA1`, `AUDIVANE_SIGN_TIMESTAMP_URL`, optional `AUDIVANE_SIGN_MACHINE_STORE=1` |
| `trusted-signing` | `AUDIVANE_TRUSTED_SIGNING_DLIB`, `AUDIVANE_TRUSTED_SIGNING_METADATA` |

```sh
AUDIVANE_SIGNER=osslsigncode AUDIVANE_SIGN_TIMESTAMP_URL=<CA timestamp URL> \
AUDIVANE_SIGN_PKCS11_MODULE=<module.so> AUDIVANE_SIGN_KEY='pkcs11:...' AUDIVANE_SIGN_CERT=<chain.pem> \
  packaging/windows/build-installer.sh ./audivane-driver-setup.exe
```

New signed builds can still show a SmartScreen warning until the publisher
builds reputation.

## Release signing checklist

- [ ] An organization that can hold an EV code signing certificate, on a
  hardware token or cloud HSM. The Windows Hardware Developer Program and
  the submission CAB need it.
- [ ] A Partner Center account enrolled in the hardware program, with that EV
  certificate registered.
- [ ] An app signing identity: Azure Trusted Signing (check eligibility) or
  the same EV certificate. Confirm with Microsoft that Trusted Signing cannot
  replace EV for Partner Center before buying.
- [ ] A new `build.ps1 -NoSign` build (new DriverVer) for every submission.
- [ ] A stock Windows 11 test (Secure Boot and Memory Integrity on) before the
  first release.

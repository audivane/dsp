# Windows installer

`build-installer.sh` builds a per-user x64 NSIS installer
(`Audivane DSP_<version>_x64-setup.exe`) on Linux. Release artifacts carry
it as `Audivane-DSP-<version>-x64-setup.exe`. It cross-compiles the engine
binaries and `avdsp` with `cargo-xwin`, stages them as bundle resources, and
runs `tauri build` with the same runner. The x64 driver and driver helper
are built on Windows.

| File | Role |
| --- | --- |
| `build-installer.sh` | Builds and stages binaries and license files, then runs `tauri build --bundles nsis`. |
| `tauri.installer.json` | Overlay config merged over `app/src-tauri/tauri.conf.json` for NSIS, per-user install, resources and hooks. |
| `hooks.nsh` | Runs driver setup before app files are replaced, restores user setup and audio routes, and handles reboot completion. |
| `build-driver-helper.ps1` | Embeds the signed driver package, the player output DLL and setup code in the x64 helper. |
| `sign.sh`, `sign.ps1` | Optional Authenticode hooks on Linux and Windows (see [SIGNING.md](SIGNING.md)). |
| `prepare-nsis-template.py` | Adapts the pinned Tauri template for in-place upgrades and driver setup. |
| `SMOKE.md` | Manual install, upgrade and uninstall checklist on Windows. |
| `THIRD_PARTY_LICENSES.txt` | Third-party notices for the Windows binaries (`node tools/third-party-notices.mjs --windows`). |

## Build

Build the driver on Windows with MSVC and the WDK. Its DriverVer comes from
the build time, so each build outranks the previous one. The player output
DLL (the player outputs, used in both modes) cross-builds on Linux:

```sh
source ~/win-xbuild.env
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static" \
  cargo xwin build --release -p audivane-player-out --target x86_64-pc-windows-msvc
```

Copy `target/x86_64-pc-windows-msvc/release/audivane_player_out.dll` to the
Windows machine. For a test installer, run the following from the
repository root:

```powershell
.\windows\driver\build.ps1 -NoSign
.\packaging\windows\build-driver-helper.ps1 -Package .\windows\driver\out\package -PlayerOut .\audivane_player_out.dll -Output .\audivane-driver-setup.exe
```

This is a local signing build: setup signs the driver catalog on each
machine with a new certificate whose key it never keeps. The development
machine can use the shared test certificate instead (`build.ps1` without
`-NoSign`, helper with `-SigningMode test`). For a release, pass the
Microsoft-signed driver package to
`build-driver-helper.ps1` with `-SigningMode release`. Driver and app signing
are separate switches; [SIGNING.md](SIGNING.md) covers both, the upgrade
behavior between test and release builds, and the release signing checklist.

Requirements on Linux:

- Rust with the `x86_64-pc-windows-msvc` target and `cargo-xwin`;
- LLVM 19 (`clang-cl`, `lld-link`, `llvm-lib`, `llvm-rc`) first on `PATH`,
  required by `cargo-xwin`;
- NSIS 3.13 (`makensis`), Node, npm, Python 3, and curl.
- `pkg-config` and an AppIndicator development package (for example,
  `libayatana-appindicator3-dev` on Debian and Ubuntu). Tauri probes for it
  on the Linux build host when the tray icon is enabled.
- SCons, a host C++ compiler, zlib headers, and the 32-bit MinGW C and C++
  tools to prepare the NSIS runtime.

Set `PATH` to select MakeNSIS 3.13 and `NSISDIR` to a writable copy of its
data directory. Run `packaging/windows/prepare-nsis-runtime.sh` once to
build the matched compiler and runtime that put elevated extraction under
Program Files.

```sh
packaging/windows/build-installer.sh ./audivane-driver-setup.exe
packaging/windows/build-installer.sh ./audivane-driver-setup.exe 0.15.0
```

The first `cargo xwin` run downloads about 1 GB of MSVC CRT and Windows SDK
files (`XWIN_ACCEPT_LICENSE=1`). No separate VC++ redistributable is needed:
the engine binaries link the C runtime statically, and the app links the VC
runtime statically against Windows' system UCRT. Windows 11 includes WebView2;
the installer runs Microsoft's bootstrapper if it is absent.

## Installed layout

Files are installed into `%LOCALAPPDATA%\Audivane DSP` without administrator
rights:

```text
audivane-dsp-ui.exe        desktop app
bin\audivane-dsp.exe       engine
bin\audivane-dsp-supervisor.exe
bin\avdsp.exe              CLI
bin\audivane-web.exe       web gateway (off until `avdsp web setup`)
bin\web\                   the web UI the gateway serves
licenses\                  AGPL (LICENSE.txt), third-party notices, font and target notices
docs\control-plane.md
docs\web-gateway.md
uninstall.exe
```

The web gateway lets a paired phone or computer control the engine. Setup
ships it but does not turn it on: `avdsp web setup` registers its task
`Audivane DSP web gateway (<user>)` and adds its Windows Firewall rule (one
administrator prompt). See [web-gateway.md](../../docs/web-gateway.md#windows).
An update stops the gateway before it replaces files and starts it again
only when its task exists; uninstalling removes the task, the rule (an
administrator prompt when it is there) and `bin\web`.

During installation, `avdsp setup install` runs as the current user to:

- add `bin` to the user `PATH` (`HKCU\Environment`);
- register the per-user scheduled task `Audivane DSP engine (<user>)` with
  start at login enabled, and start the engine;
- register the app's tray autostart value (`Audivane DSP`) in the user's Run
  key.

The installer creates a Start menu shortcut and offers a desktop shortcut and
app launch on the final page. `avdsp setup` is hidden from `avdsp --help` and
is reserved for installer hooks.

## Setup modes

Setup installs one of two modes. The engine plays to the DAC chosen in the
app in WASAPI exclusive mode, with all DSP, in both.

| Mode | Installer tier | What it adds | Requirements |
| --- | --- | --- | --- |
| Player mode | `limited` | The **Audivane DSP** and **Audivane Direct** player outputs for 64-bit players | One administrator prompt |
| System-wide mode | `full`, `full-release` | The player outputs plus the Audivane audio driver: Windows sound outputs "DSP (Audivane)" and "Direct (Audivane)", per-app routing and endpoint volume | Windows Test Mode for the test-signed driver in current builds |

Defaults:

- Setup picks the mode itself, before the administrator prompt. A test or
  local build installs System-wide mode when Windows Test Mode is on and
  Player mode otherwise. A release build with a Microsoft-signed driver
  always installs System-wide mode. `/TIER=limited` forces Player mode.
- Setup never changes Test Mode, Secure Boot or security settings. With
  Test Mode off, the Player mode finish page and the installation details
  list the optional steps for System-wide mode.
- The engine starts at sign-in, the app starts in the tray, `avdsp` is on
  the user `PATH`, and the finish page offers a desktop shortcut and app
  launch.
- A first System-wide install makes "DSP (Audivane)" the Windows default
  output, unless the user set a default in the meantime.

Player outputs appear only in 64-bit players that let you pick an output
driver by name; 32-bit players do not list them. Audivane DSP runs the
configured chain and Audivane Direct plays bit-perfect at unity gain when
the format matches. The engine plays one source at a time. The first active input
keeps the DAC until it has been inactive for 1.5 seconds or you select
another active input on the Device page. Other inputs are muted meanwhile.

## Microsoft Defender

Until Audivane is signed, SmartScreen can warn about an unknown publisher,
and Microsoft Defender can flag or quarantine the setup or engine programs.
Do not turn off Defender, real-time protection or other security features
for Audivane. If Defender blocks or quarantines an Audivane file, stop and
report it on the GitHub issue tracker with the build version and the
Windows Security Protection history entry; do not restore the file or
retry around the block.

If setup reports that it could not stop the running Audivane engine, it
stopped before it replaced any files. End `audivane-dsp.exe`,
`audivane-dsp-supervisor.exe` and `audivane-web.exe` in Task Manager and run
setup again. If the
cause is a quarantined program from an earlier install, report it as above.

## Upgrade and uninstall

A newer installer updates the existing installation in place and picks
the mode again (see Setup modes). In System-wide mode the helper updates
the existing root devnode. Windows may assign new IDs to its audio
endpoints. Setup maps those IDs by circuit and restores the current user's
default roles and per-app output preferences that used the old endpoints.
Windows updates only endpoints that still have their standard name.

If driver setup fails, setup restores the prior per-user choices before
exiting. Windows can require a restart to finish binding the driver. In
that case machine setup resumes at startup and the installer finishes on
the user's next sign-in.

Uninstalling through Windows Settings or `uninstall.exe` removes the root
device, its packages and stale endpoints, the access group, and the
application and the player outputs, in one
administrator prompt (Player mode removes only the player outputs). It first checks that the engine stopped; when it
cannot stop it, nothing is removed. Windows can defer driver removal to a restart. Configuration,
presets, logs, and WebView2 data stay unless **Delete the application data**
is checked.

## Signing

Without `AUDIVANE_SIGNER`, the build is unsigned and Windows SmartScreen warns
about an unknown publisher (see Microsoft Defender). With it set, `build-installer.sh` signs every
executable, the uninstaller and the installer through `sign.sh`. See
[SIGNING.md](SIGNING.md).

## Bundled stem model

Set `AUDIVANE_STEMS_BUNDLE` to a ZIP or folder containing `small/` (R48BZS)
and `medium/` (R48BZ). Optionally include `quality/` (R48B, Medium with
seven hops of lookahead). This enables Stems in the desktop UI, engine,
CLI and gateway. The installer places each folder under
`<install folder>\stems`. Each must contain exactly `SHA256SUMS`,
`model.json` and `weights.bin`. The packaging script requires Python 3.9+
and checks every included model against `packaging/stems-bundle.sha256`.
For a single flat legacy bundle set `AUDIVANE_STEMS_BUNDLE_SUMS` to the
trusted SHA-256 of its checksum list. That override cannot change the
pins for any R48 slot. Without a bundle the desktop build omits Stems.

## Virtual audio driver

The driver helper requests administrator access once per install, update
or removal when launched from a regular user session. The control device
grants access to the installing account and the Audivane DSP Users group.
The engine uses the installing account immediately. A test build installs
the driver only with Windows Test Mode on: setup checks it before the
administrator prompt. With Test Mode off, or with `/TIER=limited`, setup
installs Player mode (no driver): one elevated step registers the player
outputs and removes an existing driver first. System-wide mode registers
the player outputs too, next to the driver (a failure there is a warning).
With Test Mode on, a local build signs the driver catalog on the machine
with a new certificate whose key it discards, and trusts only that
certificate; a development build trusts its own test certificate. Setup
removes that trust again on uninstall. A release build needs neither. See
[SIGNING.md](SIGNING.md) for the signing modes and the moves between Player
mode and System-wide mode.

## Smoke test

Run [SMOKE.md](SMOKE.md) on a Windows 11 x64 machine for every installer
that testers receive.

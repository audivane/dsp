# Windows installer

`build-installer.sh` builds an unsigned per-user x64 NSIS installer
(`Audivane DSP_<version>_x64-setup.exe`) on Linux. It cross-compiles the engine
binaries and `avdsp` with `cargo-xwin`, stages them as bundle resources, and
runs `tauri build` with the same runner.

| File | Role |
| --- | --- |
| `build-installer.sh` | Builds and stages binaries and license files, then runs `tauri build --bundles nsis`. |
| `tauri.installer.json` | Overlay config merged over `app/src-tauri/tauri.conf.json` for NSIS, per-user install, resources and hooks. |
| `hooks.nsh` | NSIS hooks that invoke `avdsp setup install` and `avdsp setup uninstall`, and remove application data when requested. |
| `THIRD_PARTY_LICENSES.txt` | Third-party notices for the Windows binaries (`node tools/third-party-notices.mjs --windows`). |

## Build

Requirements on Linux:

- Rust with the `x86_64-pc-windows-msvc` target and `cargo-xwin`;
- LLVM 19 (`clang-cl`, `lld-link`, `llvm-lib`, `llvm-rc`) first on `PATH`,
  required by the MSVC STL included from `dsp-core`'s C++ pitch bridge;
- NSIS (`makensis`), Node and npm.

```sh
packaging/windows/build-installer.sh            # uses the version from tauri.conf.json
packaging/windows/build-installer.sh 0.12.1     # overrides the installer version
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
licenses\                  AGPL (LICENSE.txt), third-party notices, font and target notices
docs\control-plane.md
uninstall.exe
```

During installation, `avdsp setup install` runs as the current user to:

- add `bin` to the user `PATH` (`HKCU\Environment`);
- register the per-user scheduled task `Audivane DSP engine (<user>)` with
  start at login enabled, and start the engine;
- register the app's tray autostart value (`Audivane DSP`) in the user's Run
  key.

The installer creates a Start menu shortcut and offers a desktop shortcut and
app launch on the final page. `avdsp setup` is hidden from `avdsp --help` and
is reserved for installer hooks.

## Upgrade and uninstall

Running a newer installer offers to uninstall the previous version first (the
default); running the same version offers to reinstall in place. In both cases,
`avdsp setup uninstall` stops the engine and saves the user's autostart and
running state before replacing files, and `avdsp setup install` restores those
choices so disabled login triggers stay off and a stopped engine stays stopped.

Uninstalling through Windows Settings (Apps) or `uninstall.exe` stops the
engine and removes the scheduled task, `PATH` entry, Run value, shortcuts and
installed files. Configuration, presets, logs (`%APPDATA%\Audivane\DSP`,
`%LOCALAPPDATA%\Audivane\DSP`) and WebView2 data remain unless **Delete the
application data** is checked.

## Signing

Code signing is not yet configured, so Windows SmartScreen warns about an
unknown publisher. Setting `bundle.windows.signCommand` in
`tauri.installer.json` to a signing wrapper taking `%1` (such as Azure Trusted
Signing or `osslsigncode`) signs the app, `bin\` executables, uninstaller and
installer from Linux.

## Virtual audio driver

The Windows virtual audio driver requires administrator privileges and will be
installed by a separate elevated step invoked from the installer (one UAC
prompt) and reversed on uninstall: adding the driver package with
`pnputil /add-driver`, creating the root devnode, and creating the local access
group for the control device with the user added to it. All per-user steps
above remain unelevated.

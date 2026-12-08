# AppImage

`packaging/release/appimage.sh` (invoked by `release.sh`) packs the staged
release tree into `Audivane-DSP-<version>-x86_64.AppImage`. The image contains
the desktop app, the `audivane-dsp` engine and the `avdsp` CLI, built on the
same Ubuntu 24.04 baseline (glibc 2.39) as the distribution packages.

| File | Role |
| --- | --- |
| `AppRun` | Entry point: opens the app, handles `--install`, `--uninstall` and `--status`, or runs the bundled `avdsp` or `audivane-dsp` binary. |
| `setup.sh` | Performs per-user install, update and removal, and is copied into the installed directory. |
| `RUNTIME-LICENSES.txt` | License notices for the embedded AppImage runtime. |

## Bundled libraries

The image bundles only Audivane DSP files. The engine relies on host
`libasound`, `libpipewire` and `libstdc++`; the desktop app relies on host
GTK 3, WebKitGTK 4.1 (with libsoup 3 and JavaScriptCore) and D-Bus. The tray
uses StatusNotifierItem over D-Bus directly and does not require an
appindicator library.

WebKitGTK is left to the host because its helper processes use compiled-in
paths and depend tightly on host GLib, GTK and Mesa libraries. If WebKitGTK is
missing, `AppRun` prints the package name to install, while the bundled engine
and CLI remain usable.

## Install, update and removal

Running the AppImage without an existing user install launches the app directly
from the image and offers **Set up and start** (`setup.sh install`). Setup
copies the three binaries into `~/.local/lib/audivane-dsp/`, symlinks them into
`~/.local/bin/`, writes `~/.config/systemd/user/audivane-dsp.service`,
`~/.local/share/applications/audivane-dsp-ui.desktop` and icons, enables and
starts the service, and records every created path in
`~/.local/lib/audivane-dsp/MANIFEST`. The app then relaunches from the
installed copy.

Copying out of the AppImage is required because the engine service runs under
`NoNewPrivileges` and cannot FUSE-mount an AppImage. It also allows the
AppImage file to be moved or deleted after setup.

When a user install already exists, running the AppImage opens the installed
app. If the AppImage is newer, it first atomically replaces the installed
files, restarts the engine service if running, and lets a running app relaunch
into the new version. An older AppImage does not downgrade automatically; pass
`--install` to force that version.

Pass `--uninstall` (or run `~/.local/lib/audivane-dsp/setup.sh uninstall`) to
stop and disable the service, close the app and remove every file listed in the
manifest along with empty parent directories. Add `--purge` to delete user
settings, presets and state as well.

System packages take precedence. When `/usr/bin/audivane-dsp` exists,
`--install` refuses to run and the AppImage's app connects to the packaged
engine. If a system package is installed on top of an existing user install,
the user unit under `~/.config/systemd/user/` still overrides the package unit
until the user install is removed; `--status` reports this condition.
`avdsp upgrade` updates distribution packages only and directs AppImage
installs to run a newer AppImage instead.

## Build tools

`appimagetool` 1.9.1 and the static type 2 runtime `20251108` (which requires
only `fusermount`, not `libfuse2`) are downloaded once into
`~/.cache/audivane-release-tools/` and verified against pinned SHA-256 digests.
`appimagetool` runs extracted, so building the AppImage does not require FUSE.

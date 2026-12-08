# Arch Linux package: `audivane-dsp`

This directory contains the `PKGBUILD` for Audivane DSP, packaging the
`audivane-dsp` engine (with its systemd user unit), the `avdsp` CLI and the
Tauri desktop app.

## Build and install on Arch

```sh
./make-source.sh          # pack committed HEAD into a .tar.zst tarball
makepkg -si
```

Run `make-source.sh` inside the git checkout. It reads the version from
`[workspace.package]` in `Cargo.toml` and writes
`audivane-dsp-<version>.tar.zst` beside the `PKGBUILD`. The `PKGBUILD` builds
solely from this local tarball (`sha256sums=('SKIP')`).

Pass `./make-source.sh --worktree` to pack the working tree with uncommitted
changes (excluding `target/`, `node_modules/` and `app/dist/`). Use this flag
for local testing only; the resulting tarball is not reproducible.

## Installed files

- `/usr/bin/audivane-dsp`: DSP engine daemon
- `/usr/bin/avdsp`: CLI for offline processing and daemon control
- `/usr/bin/audivane-dsp-ui`: desktop app
- `/usr/lib/systemd/user/audivane-dsp.service`: user unit
  (`ExecStart=/usr/bin/audivane-dsp --foreground`)
- `/usr/share/applications/audivane-dsp-ui.desktop`: desktop entry
- `/usr/share/icons/hicolor/`: scalable `audivane-dsp.svg` and pre-rendered
  PNGs from `assets/brand/icons/`
- `/usr/share/licenses/audivane-dsp/`: `LICENSE`, `THIRD_PARTY_LICENSES.txt`,
  font licenses and target curve source records
- `/usr/share/doc/audivane-dsp/`: `DEV.md` and `control-plane.md`

Runtime dependencies are PipeWire, WirePlumber, `alsa-lib`, `webkit2gtk-4.1`,
`gtk3`, `dbus`, `gcc-libs` and `glibc`. The tray uses StatusNotifierItem over
D-Bus and does not need an appindicator library. `rtkit` is an optional
dependency for real-time audio-thread priority.

## Enable the engine

The package does not start or enable the service during installation:

```sh
systemctl --user daemon-reload
systemctl --user enable --now audivane-dsp
avdsp ctl status
journalctl --user -u audivane-dsp -f
```

While running, the engine owns the PipeWire sink and holds the output DAC
exclusively. Run `systemctl --user disable --now audivane-dsp` to release the
DAC.

## Uninstall

```sh
pacman -Rns audivane-dsp
```

The package `pre_remove` hook stops and disables `audivane-dsp.service`, closes
any running `audivane-dsp-ui` and `audivane-dsp` processes, removes per-user
settings, presets, cache, state and autostart files under each user's home
directory, and clears KDE global shortcuts registered by the app.

## Clean build artifacts

`makepkg` creates `src/`, `pkg/` and `*.pkg.tar.zst`, and `make-source.sh`
creates `*.tar.zst` (all gitignored). Remove them with:

```sh
rm -rf src pkg *.pkg.tar.zst *.tar.zst
```

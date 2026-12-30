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
- `/usr/bin/audivane-web`: web gateway (off until `avdsp web setup`)
- `/usr/lib/systemd/user/audivane-dsp.service`: user unit
  (`ExecStart=/usr/bin/audivane-dsp --foreground`)
- `/usr/lib/systemd/user/audivane-web.service`: the gateway's user unit
- `/usr/share/audivane-dsp/web/`: the built UI the gateway serves
- `/usr/lib/audivane-dsp/audivane-web-firewall`: the gateway's firewall
  helper, run as root through `sudo` or `pkexec` to open or close its port
- `/usr/share/polkit-1/actions/org.audivane.dsp.web-firewall.policy`: the
  helper's polkit action (an administrator's password each time)
- `/usr/share/applications/audivane-dsp-ui.desktop`: desktop entry
- `/usr/share/icons/hicolor/`: scalable `audivane-dsp.svg` and pre-rendered
  PNGs from `assets/brand/icons/`
- `/usr/share/licenses/audivane-dsp/`: `LICENSE`, `THIRD_PARTY_LICENSES.txt`,
  font licenses and target curve source records
- `/usr/share/doc/audivane-dsp/`: `DEV.md`, `control-plane.md` and
  `web-gateway.md`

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

For a computer without a screen, controlled from a phone or another computer,
run `avdsp web setup` as the user who plays the music instead. See
[web-gateway.md](../../docs/web-gateway.md#setting-up-a-box).

## Uninstall

```sh
pacman -Rns audivane-dsp
```

The package `pre_remove` hook stops and disables `audivane-web.service` and
`audivane-dsp.service`, closes any running `audivane-dsp-ui`, `audivane-web`
and `audivane-dsp` processes, and keeps your settings, presets, imported models
and backups. Switching between full and minimal packages also keeps these files.

## Clean build artifacts

`makepkg` creates `src/`, `pkg/` and `*.pkg.tar.zst`, and `make-source.sh`
creates `*.tar.zst` (all gitignored). Remove them with:

```sh
rm -rf src pkg *.pkg.tar.zst *.tar.zst
```

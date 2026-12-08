# Audivane DSP developer notes

This file covers workspace layout, building, running and testing. See
[docs/architecture.md](docs/architecture.md) for system design,
[docs/pipewire-driver.md](docs/pipewire-driver.md) for PipeWire clock
ownership, and [docs/control-plane.md](docs/control-plane.md) for IPC, routing,
configuration and restore files.

## Layout

| Crate | Binary | Role |
| --- | --- | --- |
| `crates/protocol` | | Serde config and IPC types shared across all crates |
| `crates/dsp-core` | | Pure f64 DSP without I/O or heap allocation in `process` |
| `crates/io-core` | | Platform-neutral driver logic: lifecycle, rate choice, varispeed, open plan |
| `crates/io-alsa` | | Direct ALSA `hw:` output, DAC clock and `ReserveDevice1` |
| `crates/io-pw` | | PipeWire sinks paced by the DAC clock, plus routing |
| `crates/io-wasapi` | | WASAPI exclusive output, endpoints, DAC clock and MMCSS (Windows) |
| `crates/io-win` | | Windows driver loop over `io-wasapi` and software endpoints |
| `crates/daemon` | `audivane-dsp` | Audio engine daemon (systemd user service on Linux) |
| `crates/cli` | `avdsp` | Offline DSP tools, benchmarks and daemon control |
| `crates/brir` | | SOFA, HeSuVi and Impulcifer binaural impulse response loaders |
| `crates/platform` | | Per-OS paths, local IPC socket and Windows service helpers |
| `app/src-tauri` | `audivane-dsp-ui` | Tauri desktop app (GUI code behind the `gui` feature) |

## Build and test

```sh
cargo build                       # dev build (dsp-core uses opt-level 3)
cargo nextest run --workspace     # workspace test suite in parallel
cargo nextest run -p audivane-dsp-core
cargo build --profile fastrel     # thin LTO, incremental build for local profiling
cargo build --release             # fat LTO, single codegen unit for shipped binaries
python3 tests/reference/run.py    # NumPy/SciPy reference checks (requires avdsp)
```

Code on the audio thread must not allocate, take locks or make syscalls other
than the ALSA or PipeWire calls themselves.

Long-running and hardware-dependent tests sit behind `#[ignore]` (run with
`cargo nextest run --run-ignored all`), including tier B filter fingerprints,
the live PipeWire default-sink test, the music corpus and overload reports.

### Feature-gated suites and examples

Long Harmonics qualification suites and catalog fitting tools require the
`dsp-core` feature `qualification`:

```sh
cargo nextest run --cargo-profile fastrel -p audivane-dsp-core --features qualification \
    -E 'test(/clipping_playback_sweep|line_stage_full_qualification/)'
AUDIVANE_MUSIC_CORPUS=<dir> cargo nextest run --cargo-profile fastrel -p audivane-dsp-core \
    --features qualification --run-ignored all -E 'test(feedback_music_corpus)'
```

The Harmonics circuit fitter starts with a loaded magnitude fit and then
measures a coherent small-signal multisine at the wired jack from 4 Hz to
36 kHz, including points outside the audio band to constrain the knees. The
comparison removes declared renderer latency, fixes polarity from the 1 kHz
tone and matches gain magnitude at 1 kHz. It updates the existing network's LF
corner, HF corner and Q where those sections are present using alternating
frequency bins for bounded least squares. Held-out bins must show lower
relative complex RMS error and at most a 1 dB increase in RMS magnitude error
in each octave, and the candidate must realise within the magnitude fit's pole
count at 44.1, 48, 88.2, 96, 176.4 and 192 kHz; otherwise the fitter keeps the
magnitude result.

The `harmonics_circuit_fit` example (built with `--features qualification`)
supports `--measure-network` to inspect the fit, `--refit-network` to test
existing catalog fits with nonlinear parameters held fixed, and
`--verify-volume` to check genre-and-drive median music nulls against shipped
approximations for a catalog update.

The `classab_research` example reproduces the Class AB amplifier measurements
under `--features classab-research` (callback timing) or
`--features classab-research-solver` (solver ablations and traces). Neither feature alters default builds; see
[docs/classab-research.md](docs/classab-research.md) for usage details.

The `io-alsa` `SIGXCPU` overload test runs simulated by default. With `rtkit`,
run it under real-time scheduling (fails if `rtkit` denies promotion):

```sh
AUDIVANE_IT_RT=1 cargo nextest run -p audivane-io-alsa -E 'binary(/rt_overload/)'
```

The daemon IPC and CLI suite runs raw protocol lines and the `avdsp` binary on
a temporary socket against a `MockEngine`, building `avdsp` on demand (override
with `AVDSP_BIN`):

```sh
cargo nextest run -p audivane-dsp-daemon
# Live PipeWire default-sink test (temporarily switches and restores default sink):
AUDIVANE_IT_DEFAULT_SINK=1 cargo nextest run -p audivane-dsp-daemon \
    --run-ignored all -E 'test(graph_it)'
```

The default-sink test holds `$TMPDIR/avdsp-f3-default-sink.lock` to prevent
concurrent runs from interleaving and restores original settings on panic.
Unix-socket paths are limited to 107 bytes; set `TMPDIR=/tmp` if your
environment uses a long temporary path.

## Build from source

Building requires stable Rust, Node 22.13 or newer, `clang`, and development
packages for WebKitGTK 4.1, GTK 3, PipeWire 1.0 or newer, ALSA and D-Bus. On
Ubuntu or Debian:

```sh
sudo apt install build-essential pkg-config clang libclang-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev librsvg2-dev \
  libpipewire-0.3-dev libspa-0.2-dev libasound2-dev libdbus-1-dev
(cd app && npm ci && npm run build)
cargo build --release -p audivane-dsp-daemon -p audivane-dsp-cli
cargo build --profile release-ui -p audivane-dsp-ui --features custom-protocol
```

This produces `target/release/audivane-dsp`, `target/release/avdsp` and
`target/release-ui/audivane-dsp-ui`. On Arch Linux, `packaging/arch/` builds a
package with `makepkg` (see [packaging/arch/README.md](packaging/arch/README.md)).

## Windows build (in progress)

Windows binaries cross-compile from Linux with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin) targeting
`x86_64-pc-windows-msvc`. The C++ pitch bridge in `dsp-core` includes the MSVC
STL and requires Clang 19 or newer as `clang-cl`, with LLVM 19 `lld-link` and
`llvm-lib` first on `PATH`:

```sh
rustup target add x86_64-pc-windows-msvc
cargo install --locked cargo-xwin
(cd app && npm ci && npm run build)
cargo xwin check --target x86_64-pc-windows-msvc
cargo xwin build --target x86_64-pc-windows-msvc --release \
  -p audivane-dsp-daemon -p audivane-dsp-cli
cargo xwin build --target x86_64-pc-windows-msvc --profile release-ui \
  -p audivane-dsp-ui --features custom-protocol
cargo xwin check --target x86_64-pc-windows-msvc -p audivane-platform --tests
cargo xwin clippy --target x86_64-pc-windows-msvc -p audivane-io-wasapi --all-targets -- -D warnings
cargo xwin build --target x86_64-pc-windows-msvc --profile fastrel \
  -p audivane-io-wasapi --example play_wav
```

`play_wav` in `crates/io-wasapi/examples` probes endpoints, generates test WAVs
and plays WAV files in exclusive mode while hashing the bytes handed to WASAPI
against the file (`play_wav probe`,
`play_wav gen t.wav --rate 96000 --bits 24`, `play_wav play t.wav`, which
prints `BIT-PERFECT` or `MISMATCH`, underruns and delay). Run it in the desktop
session or over ssh when no other program holds the DAC exclusively.

The desktop app requires WebView2 (included with Windows 11). Platform paths
and socket locations are defined in `crates/platform/src/paths.rs`, and
`avdsp ctl --socket` and `$AUDIVANE_DSP_SOCKET` work as on Linux. On Windows,
the daemon runs `io-win` over `io-wasapi` with software endpoints fed by a test
socket until the virtual audio driver is integrated; `io-alsa` and `io-pw`
compile as empty crates. See "Platforms" in
[docs/architecture.md](docs/architecture.md) and
[packaging/windows/README.md](packaging/windows/README.md).

## Release packages

```sh
packaging/release/release.sh            # build committed HEAD into dist/release/<version>/
packaging/release/release.sh --worktree # include uncommitted changes
packaging/release/release.sh --clean    # drop the cached target directory first
packaging/release/release.sh --fast     # thin LTO test build into dist/release/<version>-fast/
packaging/release/release.sh --skip-smoke
```

One build produces `.deb`, `.rpm`, Arch `.pkg.tar.zst`, the AppImage and
`SHA256SUMS` from a single staged tree. Compilation runs inside a rootless
Ubuntu 24.04 sysroot (`packaging/release/baseline.sh`, without root or
containers), producing binaries that require glibc 2.39 or newer for Ubuntu
24.04+, Debian 13+, Fedora 40+ and Arch. The engine and CLI use the `release`
profile (fat LTO, one codegen unit, stripped), while the desktop app uses
`release-ui` (thin LTO, 16 codegen units); both compile in parallel alongside
the protocol unit tests in release mode in a third target directory with thin
LTO. Unless `--skip-smoke` is passed, the local script installs the Arch and
Debian packages twice in build roots to exercise upgrade scriptlets and runs
the AppImage's bundled CLI and setup status. The manual `Release packages`
GitHub workflow builds and uploads the artifacts on Ubuntu 24.04. See
[packaging/appimage/README.md](packaging/appimage/README.md) for AppImage
details.

`packaging/release/postinstall.sh` is shared across `.deb`, `.rpm` and Arch
release packages (mirrored by `packaging/arch/audivane-dsp.install` for
`makepkg`); `package.sh` wraps it with a dispatch line per format (deb
`configure <old>`, rpm `$1`, Arch `post_install`), and Arch gets a separate
`post_upgrade`. Upgrades run
`systemctl --user -M <user>@ try-restart audivane-dsp.service` for each active
user manager.

To test `avdsp upgrade` against a local HTTP server instead of GitHub, point
`AUDIVANE_UPGRADE_API=http://127.0.0.1:8000` at a server implementing
`releases/latest` and `releases/tags/<tag>` with `tag_name`, `html_url` and
`assets[].browser_download_url`. When `AUDIVANE_UPGRADE_API` is set,
`AUDIVANE_UPGRADE_TEST_AS_ROOT=1` permits running package installation as root
inside a sysroot without `sudo`.

## Loopback test rig

On a headless machine, `snd-aloop` provides a virtual soundcard:

```sh
sudo modprobe snd-aloop index=10 id=Loopback pcm_substreams=4
```

- Playback device `hw:Loopback,0,N` acts as the DAC (8 kHz to 768 kHz,
  S16/S24/S32).
- Capture device `hw:Loopback,1,N` returns the exact samples played on
  substream `N` for bit-exact verification.
- The loopback card runs on its own system timer clock, exercising clock-drift
  behaviour like an external DAC.
- PipeWire and WirePlumber run as user services; `pw-play`, `pw-record`,
  `pw-cat`, `pw-dump` and `pw-top` drive and inspect the graph.

## Running the daemon

```sh
cargo build --profile fastrel -p audivane-dsp-daemon -p audivane-dsp-cli
target/fastrel/audivane-dsp --foreground            # or: systemctl --user start audivane-dsp
avdsp ctl status
avdsp ctl eq set ~/eq/ParametricEQ.txt              # AutoEQ / Equalizer APO file
avdsp ctl upsample --max-rate 768000 --taps 100000  # 44.1 to 705.6 kHz, 48 to 768 kHz
avdsp ctl ab set other.txt && avdsp ctl ab b        # A/B with K-weighted level match
avdsp ctl route --app strawberry direct             # bit-perfect path for one app
avdsp ctl mode system                               # route all streams through Audivane DSP
avdsp ctl preset save "HD 650"                      # save preset beside config.json
avdsp ctl preset import ~/eq/AutoEQ.txt --name "LCD-2"
avdsp ctl devices                                   # list /proc/asound playback devices
avdsp ctl watch                                     # live meters and status
avdsp ctl selftest
```

Configuration is stored in `$XDG_CONFIG_HOME/audivane-dsp/config.json`
(minimal example: `{"device":"hw:CARD=USB,DEV=0"}`), and the control socket
lives at `$XDG_RUNTIME_DIR/audivane-dsp.sock`. The systemd user unit is
`packaging/audivane-dsp.service`. On clean exit, or on startup after a crash,
the daemon restores PipeWire `settings` keys and the session default sink from
`$XDG_RUNTIME_DIR/audivane-dsp/*-restore.json`.

Offline CLI subcommands (`avdsp process`, `render`, `eq`, `levelmatch`,
`kernel`, `nulltest`, `bypass-test`, `gen` and `bench`) run without the daemon;
see `avdsp --help`. `avdsp upgrade` updates a packaged install (see the README).

## Rig scripts

Run the loopback rig scripts sequentially:
`for t in tests/daemon/*.sh; do bash "$t" || break; done`. Each script requires
WirePlumber 0.5, a free loopback substream (default 1 for `test_bitperfect.sh`)
and built `audivane-dsp` and `avdsp` binaries (default `target/fastrel`), locks
the rig, and runs inside its own isolated PipeWire and D-Bus session.

| Script | Coverage |
| --- | --- |
| `tests/daemon/daemon_ctl_e2e.sh` | Live daemon and `avdsp ctl`: EQ+×4 gain, A/B level, selftest, Direct bit-perfect, release/acquire and shutdown |
| `tests/daemon/test_bitperfect.sh` | 48 kHz 24-bit Direct bit-exact capture (optional args: binary dir, loopback substream, word format `s32`, `s24_3` or `s16`) |
| `tests/daemon/engine_direct.sh` | Direct sink activation and handoff |
| `tests/daemon/engine_dsp.sh` | 60 s EQ + 65k-tap ×4 playback without xruns, level within 0.05 dB |
| `tests/daemon/engine_ab.sh` | Gapless A/B switching with level offset |
| `tests/daemon/engine_swap_gap.sh` | Live EQ edits on a long filter without audio gaps |
| `tests/daemon/engine_rate_follow.sh` | `MaxRate` resolution across 44.1, 48 and 96 kHz |
| `tests/daemon/engine_high_rates.sh` | 352.8/384 kHz at ×2 and 705.6/768 kHz at ×1 under `MaxRate(768000)`, quantum capped at 8192 |
| `tests/daemon/engine_rate_conflict.sh` | Simultaneous 44.1 and 48 kHz clients, handover and 2 s dwell |
| `tests/daemon/engine_direct_dsp_upsample.sh` | Preserving upsampling across Direct/DSP transitions and config edits |
| `tests/daemon/engine_release.sh` | 20× rapid release/acquire cycles with WirePlumber |
| `tests/daemon/engine_device_switch.sh` | Device switching, error state and recovery |
| `tests/daemon/engine_metadata.sh` | PipeWire metadata restoration on normal exit and after `kill -9` |
| `tests/daemon/engine_volume.sh` | Single-stage volume application, ceiling, guard lock/limit and Direct unity handling |
| `tests/daemon/engine_xrun.sh` | Recovery after a forced xrun |
| `tests/stress/direct_start.sh` | 30× fresh-start Direct stress script (`tests/stress/direct_start.sh 30`, outside the loop above) |
| `tests/reference/run.py` | DSP cross-check against NumPy and SciPy |

### Gap telemetry

`engine_rig` snapshots and daemon engine snapshots expose a `gaps` object of
cumulative relaxed-atomic audio-thread counters: ring zero-fills (`*_zero_periods` and `*_zero_frames`),
ring underruns, PipeWire short and zero input buffers per sink, frames pushed,
popped, dropped and drained, ALSA reopens, resumes, rate switches and fades,
idle stops, prime and drain silence periods, and sink stream start and pause
counts. Rig scripts print the final snapshot on failure so dropouts can be
traced to the engine ring, upstream client or capture side.

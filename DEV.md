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
| `crates/io-win` | | Windows driver loop connecting virtual and player output endpoints to `io-wasapi` |
| `crates/io-web` | | Browser audio output for the engine (`AudioWorklet` ring, `WebSystem`, `WebDac`) |
| `crates/daemon` | `audivane-dsp`, `audivane-dsp-supervisor` | Audio engine daemon and Windows restart supervisor |
| `crates/cli` | `avdsp` | Offline DSP tools, benchmarks and daemon control |
| `crates/brir` | | SOFA, HeSuVi and Impulcifer binaural impulse response loaders |
| `crates/stems` | | Stem separation: model import, separation workers and audio-thread stage |
| `crates/platform` | | Per-OS paths, local IPC socket and Windows service helpers |
| `crates/web` | `audivane-web` | Web gateway for controlling the engine from a paired browser |
| `crates/web-firewall` | `audivane-web-firewall` | Root helper that opens or closes the web gateway port in `firewalld` or `ufw` |
| `crates/web-decode` | | Browser player decoder (format probing, metadata, lossless/gapless decoding) |
| `crates/engine-web` | `engine-web` | Browser engine module (`wasm32-wasip1-threads`) |
| `crates/harmonics-wasm` | | Isolated Harmonics stage for the browser (raw C ABI over allowlisted stock systems) |
| `crates/player-out` | | In-process Windows player output drivers (Audivane DSP, Audivane Direct) |
| `crates/win-driver-contract` | | Windows virtual audio driver IOCTL contract bindings |
| `crates/win-player-out-contract` | | Shared-memory layout between the engine and Windows player output driver |
| `app/src-tauri` | `audivane-dsp-ui` | Tauri desktop app (GUI code behind the `gui` feature) |

## Build and test

```sh
cargo build                       # dev build (dsp-core uses opt-level 3)
cargo nextest run --workspace     # workspace test suite in parallel
cargo nextest run -p audivane-dsp-core
tools/fingerprints-if-needed      # tier A filter fingerprints, when filter code changed
cargo build --profile fastrel     # thin LTO, incremental build for local profiling
cargo build --release             # fat LTO, single codegen unit for shipped binaries
python3 tests/reference/run.py    # NumPy/SciPy reference checks (requires avdsp)
```

The browser builds (`tools/build-engine-wasm` and `tools/build-harmonics-wasm`)
use `../scratchpad/tools/rigpace` when executable. Standalone checkouts run
commands directly, as do builds already inside a Rigpace job (`RIGPACE_UNIT`).
To reserve the entire build explicitly, run
`rigpace build -- tools/build-engine-wasm` or
`rigpace build -- tools/build-harmonics-wasm` from the checkout root.

Code on the audio thread must not allocate, take locks or make syscalls other
than the ALSA or PipeWire calls themselves.

Native binaries compile for baseline `x86-64` without global `-C target-cpu`
flags so shipped packages remain portable; hot DSP kernels in `dsp-core`
(convolution/FFT, dot products, upsampling cascades, limiter, tilted clip, and
the solid-state feedback circuit) detect `avx2` and `fma` at runtime via
`is_x86_feature_detected!` and fall back to portable x86-64 otherwise. Only the
browser engine target (`wasm32-wasip1-threads`) enables `+simd128` in
`.cargo/config.toml`.

The default nextest profile leaves out the tier A filter fingerprint shards.
`tools/fingerprints-if-needed [BASE]` runs them (`--profile fingerprints`)
when the diff from BASE (default `engine-features`) touches filter design,
presets, the resamplers, the chain's upsampler build, the fingerprint test or
fixtures, `Cargo.lock` or the toolchain; `--force` runs them regardless.

Long-running and hardware-dependent tests sit behind `#[ignore]` (run with
`cargo nextest run --run-ignored all`), including tier B filter fingerprints,
the live PipeWire default-sink test (built with the daemon feature
`live-pipewire`), the music corpus and the stock catalog generators.

The DSP core groups most integration tests into the `harmonics`, `level`
and `engine` binaries. Select the binary and module prefix to run one module.

```sh
cargo nextest run -p audivane-dsp-core --test level -E 'test(/^limiter::/)'
```

### Compare upsampling presets offline

```sh
cargo run --release -p audivane-dsp-core --example measure_filter -- 48000 192000 kaiser_steep kaiser_steep_mp
```

Give source and output rates in Hz (integer upsampling only), then preset
names. Each JSON line includes the peak window for a unit impulse and the
default engine latency in output frames. Phase uses the full impulse with
leading zeros removed. For each tone, the corresponding image level is
measured at source rate minus tone frequency, relative to passband gain.

### Feature-gated suites and examples

Long Harmonics qualification suites and catalog fitting tools require the
`dsp-core` feature `qualification`:

```sh
cargo nextest run --cargo-profile fastrel -p audivane-dsp-core --features qualification \
    -E 'test(/clipping_playback_sweep|line_stage_full_qualification/)'
AUDIVANE_MUSIC_CORPUS=/path/to/flac-directory cargo nextest run --cargo-profile fastrel -p audivane-dsp-core \
    --features qualification --run-ignored all -E 'test(feedback_music_corpus)'
```

The music corpus test reads `.flac` files from the specified directory and
uses `$HOME/.local/bin/ffmpeg` to decode them.

The routine suite keeps one representative per circuit family, rate and
load. The whole-catalog sweeps (stock calibration, wiring and reset, catalog
tone characterizations, the extra Class AB rates and tiers, the 384 kHz
handover cells, the 4 ohm live residual) carry the `qualification_` prefix.
Run them after a change to Harmonics physics, the circuit solvers or
`crates/protocol/catalog/harmonics_systems.json`. The prefix also marks the
Class AB worker timeout test, which needs a real worker to meet a callback
deadline: run it on a quiet machine after a change to the Class AB worker
exchange or its overload feedback.

```sh
cargo nextest run --cargo-profile fastrel -p audivane-dsp-core -p audivane-dsp-daemon \
    --features qualification -E 'test(/qualification_/)'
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

```sh
cargo nextest run -p audivane-dsp-daemon
# Live PipeWire default-sink test (temporarily switches and restores default sink):
AUDIVANE_IT_DEFAULT_SINK=1 cargo nextest run -p audivane-dsp-daemon \
    --features live-pipewire --run-ignored all -E 'test(graph_it)'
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

## Windows build (experimental)

Windows binaries cross-compile from Linux with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin) targeting
`x86_64-pc-windows-msvc`. The cross build needs Clang 19 or newer as
`clang-cl`, with LLVM 19 `lld-link` and `llvm-lib` first on `PATH`:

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
`io-win` supports virtual audio endpoints and player output endpoints.
Set `AUDIVANE_SOFT_ENDPOINTS=1` for in-process test endpoints.
`io-alsa` and `io-pw` compile as empty crates. See "Platforms" in
[docs/architecture.md](docs/architecture.md) and
[packaging/windows/README.md](packaging/windows/README.md).

## Release packages

```sh
packaging/release/release.sh            # Arch package with thin-LTO engine in dist/arch/
packaging/release/release.sh --fast     # unoptimized Arch build for quick local UI iteration
packaging/release/release.sh --worktree # include uncommitted changes
packaging/release/release.sh --clean    # drop the cached target directory first
packaging/release/release.sh --release  # Linux and Windows together (fat LTO engine)
packaging/release/release.sh --release --skip-smoke
```

For a full release, follow the
[Windows build guide](packaging/windows/README.md) to build the driver,
player output DLL and driver helper from the same revision. On the Linux
builder, set `AUDIVANE_WINDOWS_HELPER` to the helper executable and run
`packaging/release/release.sh --release`.
The release asset is `Audivane-DSP-<version>-x64-setup.exe`. Verify its
entry in `SHA256SUMS` and test the final installer on Windows before
distribution. Neither command uploads files.

The default Arch build compiles `audivane-dsp-daemon` with thin LTO (`codegen-units=16`) and the CLI, web gateway and desktop UI with fast settings, sharing a single Cargo job budget across all crates. Pass `--fast` for an unoptimized local build, or set `ARCH_JOBS` to override the job budget without pinning CPUs.

With `--release` the script produces `.deb`, `.rpm`, Arch `.pkg.tar.zst`, the AppImage and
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
GitHub workflow builds and uploads the Linux artifacts on Ubuntu 24.04. See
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

### PipeWire recovery check

With this build installed, start playback at a comfortable
volume in a player that reconnects to PipeWire. Enable a follower if one is
configured. Open the app and run:

```sh
avdsp ctl mode system
avdsp ctl status
wpctl status
systemctl --user show audivane-dsp.service -p MainPID
systemctl --user restart pipewire.service pipewire-pulse.service wireplumber.service
avdsp ctl status
wpctl status
systemctl --user show audivane-dsp.service -p MainPID
```

Check that the daemon PID stays the same, both Audivane sinks return, the
DSP sink is the default again, and the master and follower play. Use
`avdsp ctl streams` to find the player's app name or binary and repeat the
restart in app mode with `avdsp ctl mode apps --rule 'PLAYER=dsp'` (replace
`PLAYER` with that name). Check that the rule routes the player's new stream
and the normal default remains in place.

For a sustained outage, stop the sockets as well as the services to prevent
socket activation:

```sh
systemctl --user stop pipewire-pulse.socket pipewire.socket pipewire-pulse.service wireplumber.service pipewire.service
avdsp ctl --json status
avdsp ctl release
systemctl --user start pipewire.socket pipewire-pulse.socket pipewire.service pipewire-pulse.service wireplumber.service
avdsp ctl status
avdsp ctl acquire
```

Before release, check for `pipewire_reconnecting: true` in the JSON and
**Waiting for PipeWire** in the app. The DAC should be silent throughout
the outage. Release should succeed, with the engine still idle when
PipeWire comes back. After acquire, check playback returns. To check quit,
repeat the stop command, run `avdsp ctl shutdown`, and check
`systemctl --user is-active audivane-dsp.service` reports `inactive`. Run
the same start command to restore the audio services. With the engine
stopped, record `pw-metadata -n settings 0 clock.force-rate` and
`pw-metadata -n settings 0 clock.allowed-rates`. Start the engine with
`systemctl --user start audivane-dsp.service`, then run `avdsp ctl release`
and check both values match what you recorded.

## Rig scripts

The loopback rig scripts in `tests/daemon/` and `tests/stress/` are manual
checks against a live PipeWire session and `snd-aloop`. See
[tests/README.md](tests/README.md) for prerequisites and what each covers.

### Gap telemetry

`engine_rig` snapshots and daemon engine snapshots expose a `gaps` object of
cumulative relaxed-atomic audio-thread counters: ring zero-fills (`*_zero_periods` and `*_zero_frames`),
ring underruns, PipeWire short and zero input buffers per sink, frames pushed,
popped, dropped and drained, ALSA reopens, resumes, rate switches and fades,
idle stops, prime and drain silence periods, and sink stream start and pause
counts. Rig scripts print the final snapshot on failure so dropouts can be
traced to the engine ring, upstream client or capture side.

## Linux desktop codec bundle

In the Ubuntu 24.04 baseline root, build the audio tools with
`packaging/release/offline-tools.sh OUT` and then
`packaging/release/live-tools.sh OUT`. They share the pinned source cache.
The second build tests and stages the private worker library in `OUT/bin`.
Use `packaging/release/build-ldac.sh ../abx OUT/bin` with the sibling
ABX checkout and its cached browser materials. Set `AUDIVANE_CODEC_BIN`
to the absolute path of `OUT/bin` when running the Linux package script.
The installed app resolves the three private tools and the worker library together. For source
builds, put the directory first on PATH before running the file tests.

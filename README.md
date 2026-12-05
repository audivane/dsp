<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/audivane-logo-dark.svg">
    <img src="assets/brand/audivane-logo.svg" alt="Audivane" height="56">
  </picture>
</p>

<h3 align="center">Upsampling with inspectable filters, and harmonic distortion modelled on audio circuits.</h3>

<p align="center">
  EQ, room correction and measured headphone crossfeed, system-wide in 64-bit float on Linux with PipeWire.
</p>

<p align="center">
  <a href="#install"><b>Install</b></a>&nbsp;&nbsp;&nbsp;
  <a href="https://audivane.app/dsp/">Website</a>&nbsp;&nbsp;&nbsp;
  <a href="https://audivane.app/docs/dsp/">Setup guide</a>&nbsp;&nbsp;&nbsp;
  <a href="docs/architecture.md">Architecture</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/app-dark.webp">
    <img src="docs/images/app-light.webp" alt="Parametric EQ in the mock app, with left and right EQ curves over the simulated spectrum, tone and tilt controls, bands and a playback status bar; the signal path has the class AB solid-state power amp on in Harmonics" width="860">
  </picture>
</p>

Version 0.12.0. Packages for Arch, Debian, Ubuntu and Fedora, plus an
AppImage. See [what changed in 0.12.0](CHANGELOG.md#0120). Audivane DSP is
developed in a private repository, 1,705 commits so far, and each public
release lands here as one squashed commit. The screenshots use the browser
mock with simulated playback.

## Upsampling

Integer ratios up to ×64, fractional (44.1 to 48 kHz) and decimating (192 to
48 kHz), up to 3.072 MHz, with filters of 1 to 8.4M taps.

Long filters use partitioned FFTs to spread the work across playback blocks.
The app shows each filter's estimated cost, memory and delay.

- **Recommended** picks the highest power-of-two multiple of the source rate
  the device supports, up to 768 kHz, flat to 20 kHz and stopped at Nyquist.
- **Presets** come in linear, minimum or intermediate phase.
- **Custom:** design your own filter or start from a preset, with a window,
  equiripple or least-squares design, and hear changes as you edit.
- **Inspect** the response, transition band, impulse and cost at each source
  rate.
- **Per-rate fallback** gives music at a rate that is too heavy a lighter
  filter, and the app tells you why.

The preset families:

| Family | Trade-off |
| --- | --- |
| Gaussian | Smooth roll-off, no ringing at one frequency. |
| Flat-top | Sidelobes at −196 to −248 dB, slower transition. |
| Chebyshev | Short, with an even −193 dB stopband floor. |
| Kaiser | Wide passband, or compact with a cutoff that follows the rate. |
| Half-band, Hann | Cutoff at Nyquist; every input sample is kept. |
| Lanczos, Nuttall | Short and light, little ringing, early roll-off. |
| Short leaky | Short, early roll-off, lets some images through. |
| Cascades | ×2 and ×3 stages: FIR, FFT, elliptic or inverse Chebyshev. |
| Interpolators, block FFT | Near-zero CPU and delay, or a brick wall per block. |
| NOS | Zero-order hold: each sample repeated, at integer ratios. |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/upsampling-dark.webp">
    <img src="docs/images/upsampling-light.webp" alt="Upsampling with a 65,536-tap linear-phase Kaiser filter at ×4, Stop at Nyquist selected, with cost by source rate and the transition and impulse plots" width="860">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/upsampling-plots-dark.webp">
    <img src="docs/images/upsampling-plots-light.webp" alt="Nyquist transition and impulse response for 44.1 to 176.4 kHz, with the −120 dB crossing at 22,048.490 Hz" width="860">
  </picture><br><sub>Transition and impulse of the filter above.</sub>
</p>

## Harmonics

Build a path from a virtual DAC through tape and amps to a speaker or
headphone load, from a stock system or from Blank. Each device drives the
impedance of the next. Playback supports one series path ending at one load.

- **Circuit** solves the amp in double precision as the music plays:
  single-ended and push-pull triodes, a push-pull pentode, a tube line stage
  and OTL headphone amp, a class A MOSFET follower and a class AB feedback
  amp. Edit any part beside the circuit diagram.
- **Approximation** is a lighter model fitted to the circuit, with editable
  harmonic curves, sag, a transformer or tape core and an output network.
  Every stock circuit carries one. **Refit from circuit** measures the
  circuit with test tones and fits it in the background.
- **Every stock fit is trained on music** with an in-house method that
  scores the error by how far it rises above what the music masks, at 75
  to 105 dB SPL. The method is not part of this repository.
- **Solver rate** runs from 88.2 to 768 kHz, or Auto, which steps down under
  sustained load. The class AB amp needs Standard or higher.
- **Load:** nine built-in loads, or an impedance curve from REW, ZMA or CSV.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harmonics-dark.webp">
    <img src="docs/images/harmonics-light.webp" alt="Single-ended triode amp system with the digital volume before the virtual DAC, the power amp selected in Circuit mode at Standard, and the circuit diagram and parts below" width="860">
  </picture>
</p>

### Volume and amp protection

Volume is software throughout and leaves the DAC's mixer alone. Direct can
play bit-perfect at unity with a compatible format and rate. With Harmonics,
the knob can sit at the virtual DAC, a passive pot, an amp's input pot or
after the path, so turning up drives what follows harder. The slider marks
where the amp clips, and amp protection can limit peaks before it.

A final true-peak limiter runs during DSP playback, and auto headroom learns
one cut per output for peaks from EQ, convolution and upsampling.

### Analysis

The nonlinear residual shows what the path adds to the music, with its
small-signal response removed. Test signals add THD, THD+N, the GedLee
metric, the harmonic spectrum, sweeps and gain into the load. Aliasing is
counted separately.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-analysis-dark.webp">
    <img src="docs/images/harm-analysis-light.webp" alt="Analysis for the fitted push-pull tube power amp, with simulated music readings on the left and test-signal readings on the right" width="860">
  </picture>
</p>

<table>
<tr>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-live-dark.webp">
    <img src="docs/images/harm-live-light.webp" alt="Live spectrum of the simulated music and nonlinear residual" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-history-dark.webp">
    <img src="docs/images/harm-history-light.webp" alt="Live history with traces for the nonlinear residual, music level and sag" width="420">
  </picture></td>
</tr>
</table>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-spectrum-dark.webp">
    <img src="docs/images/harm-spectrum-light.webp" alt="Distortion spectrum of a test sine through the fitted push-pull tube power amp, with tone controls and harmonic peaks" width="860">
  </picture>
</p>

<table>
<tr>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-level-dark.webp">
    <img src="docs/images/harm-level-light.webp" alt="Harmonic levels as the test sine's input level changes" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-freq-dark.webp">
    <img src="docs/images/harm-freq-light.webp" alt="THD and harmonic levels as the test sine's frequency changes" width="420">
  </picture></td>
</tr>
</table>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-output-dark.webp">
    <img src="docs/images/harm-output-light.webp" alt="Loaded gain and impedance plots for the push-pull tube power amp into an 8 ohm ported two-way speaker load" width="860">
  </picture>
</p>

The editors show the circuit's transformer settings and what fitted curves,
sag and tape do to a test signal.

<table>
<tr>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-transfer-dark.webp">
    <img src="docs/images/harm-transfer-light.webp" alt="Transfer curve for the single-ended triode approximation against a dashed straight line, with the bend magnified tenfold" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-flux-dark.webp">
    <img src="docs/images/harm-flux-light.webp" alt="Gapped output transformer settings for the direct-coupled single-ended triode circuit" width="420">
  </picture></td>
</tr>
<tr>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-sag-dark.webp">
    <img src="docs/images/harm-sag-light.webp" alt="Push-pull approximation with the test signal's input level and the level seen by the curve as the supply sags" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-tape-dark.webp">
    <img src="docs/images/harm-tape-light.webp" alt="One cycle through the Mastering tape approximation, showing a hysteresis loop with rising and falling directions marked" width="420">
  </picture></td>
</tr>
</table>

## Stereo image

- **Crossfeed:** four published designs or your own cutoff and level, at the
  same loudness.
- **Binaural (measured)** uses speaker-to-ear responses from a SOFA file or a
  HeSuVi or Impulcifer WAV, with a trim per ear.
- **Width** goes from mono to twice as wide, everywhere or above the bass.
  One step wider raises typical stereo by about 0.6 dB.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/stereo-image-dark.webp">
    <img src="docs/images/stereo-image-light.webp" alt="Stereo image with Binaural (measured) selected, an example SOFA file, speaker angles, stereo width and separate left and right ear trims" width="760">
  </picture>
</p>

## Pitch, speed and tempo

- **Pitch shift** up to an octave either way, in cents, semitones or from one
  tuning to another (440 to 432 Hz), with 120 or 240 ms of delay.
- **Varispeed** from 0.5× to 1.5×, like a turntable. Keep pitch changes only
  the tempo, up to 96 kHz.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/pitch-dark.webp">
    <img src="docs/images/pitch-light.webp" alt="Pitch shifted up one semitone at High quality, with Varispeed at 1.000×" width="760">
  </picture>
</p>

## A/B and blind tests

Compare a stage or build a side B with its own settings. Levels match with a
K-weighted reference, or **Match to this track** measures both sides on the
music playing now. Run a blind ABX, A/B or preference test from the
comparison, with a p-value and a commitment you can verify afterwards.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/blind-test-dark.webp">
    <img src="docs/images/blind-test-light.webp" alt="A/B comparison with EQ on in A and off in B, a 6.10 dB analytic cut on B, Auto headroom and a 16-trial ABX setup" width="760">
  </picture>
</p>

## One processor for the whole system

The engine opens your DAC directly over ALSA and runs PipeWire on its clock,
in 64-bit float. It follows the source rate where the hardware supports it.
The status bar shows the rate path, including conversion, and you can edit
the DSP stages live.

| | |
| --- | --- |
| **Two outputs** | A DSP sink for the whole system (or only the apps you pick), and *Audivane Direct*, a bit-perfect sink for your music player |
| **Parametric EQ** | L+R, L and R sections; peaking, shelf, pass, band-pass, notch and all-pass bands; bass, treble and tilt; AutoEQ and Equalizer APO import; target and measurement overlays |
| **Convolution** | WAV impulse responses for room correction or crossfeed, or a FIR matrix (each output a sum of filtered inputs); response plot, boost cap and clip warnings |
| **Output** | True-peak limiting, TPDF and noise-shaped dither, S16/S24/S32 |
| **More stages** | DC blocker, stereo image, pitch and varispeed |
| **Also play on** | Up to three follower DACs with drift correction and their own filter and volume settings |
| **Presets** | Whole-chain presets, and presets for each page |
| **Volume and desktop** | Software volume, tray, volume keys and start at login |
| **Under load** | The engine can pick a lighter playback plan under sustained load and reports the change |
| **Monitoring** | Level meters, pre/post spectrum, streams and DSP load in the status bar |

### Room correction and followers

Load a WAV impulse response or a FIR matrix on the Convolution page. A room
calibration bundle can install mains and subwoofer filters and alignment
together. Turning the bundle off lets the mains play without the calibration
and mutes the followers it calibrates. Loading a chain preset keeps the room
calibration. A/B compares the main output while the followers keep playing
their loaded calibration.

## Install

x86-64 Linux with PipeWire and WirePlumber. Everything is on
[Releases](https://github.com/audivane/dsp/releases/latest) with SHA-256 checksums.

The AppImage installs for your user without root. It needs glibc 2.39 or
newer and the host's GTK 3, WebKitGTK 4.1, ALSA, PipeWire and D-Bus libraries.

```sh
curl -fLO https://github.com/audivane/dsp/releases/download/0.12.0/Audivane-DSP-0.12.0-x86_64.AppImage
chmod +x Audivane-DSP-0.12.0-x86_64.AppImage && ./Audivane-DSP-0.12.0-x86_64.AppImage
```

The app opens and offers **Set up and start**: it installs the engine, the app
and `avdsp` for your user under `~/.local`, adds a menu entry and starts the
engine's user service. Use `--uninstall` to remove the install. Add
`--purge` to delete its settings too.

Or install the package for your distribution:

```sh
# Arch Linux
curl -fLO https://github.com/audivane/dsp/releases/download/0.12.0/audivane-dsp-0.12.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./audivane-dsp-0.12.0-1-x86_64.pkg.tar.zst

# Ubuntu 24.04+ / Debian 13+
curl -fLO https://github.com/audivane/dsp/releases/download/0.12.0/audivane-dsp_0.12.0-1_amd64.deb
sudo apt install ./audivane-dsp_0.12.0-1_amd64.deb

# Fedora 40+
sudo dnf install https://github.com/audivane/dsp/releases/download/0.12.0/audivane-dsp-0.12.0-1.x86_64.rpm
```

With a package, start the engine for your user and open **Audivane DSP** from your app menu:

```sh
systemctl --user daemon-reload
systemctl --user enable --now audivane-dsp
```

While it runs, the engine uses your DAC exclusively. Run
`systemctl --user disable --now audivane-dsp` to hand it back. The
[setup guide](https://audivane.app/docs/dsp/) covers choosing the DAC,
routing and troubleshooting.

### Update

```sh
avdsp upgrade            # shows the installed and latest versions and the release notes, asks, then updates
avdsp upgrade --check    # only report: exit 0 when up to date, 10 when an update exists
```

For a packaged install, run it as your normal user. It downloads the package
into `~/.cache/audivane-dsp/upgrade`, verifies it against the release's
`SHA256SUMS` and uses your package manager through sudo. It checks the new
version after installation. Pass `--yes` to skip the question or
`--version <tag>` to install a particular release. Package upgrades restart
running engine services. The app relaunches into the new version or offers
**Restart** if it needs you to do it.

To update an AppImage install, open the newer AppImage. An older AppImage
opens the installed version unless you pass `--install`.

## Build from source

Follow the [build instructions](DEV.md#build-from-source) for the
system dependencies and commands to build the engine, CLI and desktop app.

## Repository

| Path | What |
| --- | --- |
| `crates/` | Engine, DSP, I/O, protocol and CLI ([crate map](DEV.md#layout)) |
| `app/` | Desktop app (Tauri 2 + React) |
| `packaging/` | systemd user unit, release pipeline (`.deb`, `.rpm`, Arch, AppImage) and `PKGBUILD` |
| `docs/` | [Architecture](docs/architecture.md), [control plane](docs/control-plane.md), [PipeWire driver](docs/pipewire-driver.md) |

## Contributing

Bug reports and pull requests are welcome; please read
[CONTRIBUTING.md](CONTRIBUTING.md). Pull requests need a one-time
[Contributor License Agreement](CLA.md), which a bot will ask you to sign.

## License

Copyright © 2026 Triet ([@Triet1402](https://github.com/Triet1402)).
Audivane DSP is free software under the
[GNU Affero General Public License v3.0 only](LICENSE). Third-party crates and
packages keep their own licenses, listed in
[`THIRD_PARTY_LICENSES.txt`](packaging/THIRD_PARTY_LICENSES.txt). The bundled
fonts (a Geist subset and renamed IBM Plex Mono subsets) are under the SIL
OFL 1.1 ([font licensing](docs/font-licensing.md)), and the target curves are
documented in the `SOURCES.md` files under [`app/src/assets/`](app/src/assets).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/audivane-logo-dark.svg">
    <img src="assets/brand/audivane-logo.svg" alt="Audivane" height="56">
  </picture>
</p>

<h3 align="center">Upsampling with inspectable filters, and harmonic distortion modelled on audio circuits.</h3>

<p align="center">
  System-wide EQ, room correction and measured headphone crossfeed in 64-bit float on Linux with PipeWire.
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
    <img src="docs/images/app-light.webp" alt="Parametric EQ in the browser mock app, showing left and right EQ curves over a simulated spectrum, tone and tilt controls, bands, a playback status bar, and the class AB solid-state power amp active in Harmonics" width="860">
  </picture>
</p>

Audivane DSP 0.13.0 ships packages for Arch, Debian, Ubuntu and Fedora, plus an
AppImage; see [CHANGELOG.md](CHANGELOG.md#0130) for release notes. Each public
release lands here as one squashed commit from a private development repository
(1,827 commits as of 0.13.0). Screenshots below are captured from the browser
mock with simulated playback.

## Upsampling

The upsampler supports integer ratios up to ×64, fractional conversions (such
as 44.1 to 48 kHz) and decimation (such as 192 to 48 kHz), at output rates up
to 3.072 MHz with filters of 1 to 8.4M taps. Long filters use partitioned FFTs
to spread the work across playback blocks, and the app displays each filter's
estimated CPU cost, memory and delay.

- **Recommended** selects the highest power-of-two multiple of the source rate
  that the device supports, up to 768 kHz, flat to 20 kHz and stopped at
  Nyquist.
- **Presets** are available in linear, minimum or intermediate phase.
- **Custom** lets you build a filter from scratch or from a preset using
  windowed sinc, equiripple or least-squares designs, with changes applied
  live during playback.
- **Inspect** plots the frequency response, transition band, impulse response
  and per-rate cost for each source rate.
- **Per-rate fallback** substitutes a lighter filter at any source rate that
  exceeds the CPU or build limits, and explains why.

Preset families:

| Family | Characteristics |
| --- | --- |
| Gaussian | Smooth roll-off without single-frequency ringing. |
| Flat-top | Sidelobes at −196 to −248 dB with a slower transition. |
| Chebyshev | Short filter with an even −193 dB stopband floor. |
| Kaiser | Wide passband, or a compact form whose cutoff follows the rate. |
| Half-band, Hann | Cutoff at Nyquist; every input sample is preserved. |
| Lanczos, Nuttall | Short and light with low ringing and an early roll-off. |
| Short leaky | Short filter with an early roll-off that passes some imaging. |
| Cascades | Multi-stage ×2 and ×3 filters using FIR, FFT, elliptic or inverse Chebyshev stages. |
| Interpolators, block FFT | Near-zero CPU and delay, or a brick-wall response per block. |
| NOS | Zero-order hold that repeats each sample at integer ratios. |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/upsampling-dark.webp">
    <img src="docs/images/upsampling-light.webp" alt="Upsampling with a 65,536-tap linear-phase Kaiser filter at ×4, Stop at Nyquist selected, showing cost by source rate along with transition and impulse plots" width="860">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/upsampling-plots-dark.webp">
    <img src="docs/images/upsampling-plots-light.webp" alt="Nyquist transition and impulse response for 44.1 to 176.4 kHz, with the −120 dB crossing at 22,048.490 Hz" width="860">
  </picture><br><sub>Transition and impulse response of the filter above.</sub>
</p>

## Harmonics

Harmonics models a series path from a virtual DAC through tape and amplifiers
to a speaker or headphone load, starting from a stock system or Blank. Each
device drives the input impedance of the next.

- **Circuit** solves the amplifier circuit in double precision during playback.
  Models cover single-ended and push-pull triodes, a push-pull pentode, a tube
  line stage and OTL headphone amp, a class A MOSFET follower and a class AB
  feedback amp. Every component beside the schematic is editable.
- **Approximation** is a lighter model fitted to the circuit, with editable
  harmonic curves, power-supply sag, a transformer or tape core and an output
  network. Stock approximations are fitted to each circuit on recorded music,
  scored by how far the error rises above what the music masks at 75 to
  105 dB SPL. After editing a circuit or changing the load, **Refit from
  circuit** measures it with test tones and fits a new approximation in the
  background.
- **Solver rate** runs from 88.2 to 768 kHz, or in Auto mode, which steps down
  under sustained CPU load. The class AB amp requires Standard or higher.
- **Load** offers nine built-in speaker and headphone loads, a flat resistor,
  or an imported impedance curve from REW, ZMA or CSV.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harmonics-dark.webp">
    <img src="docs/images/harmonics-light.webp" alt="Single-ended triode amp system with digital volume before the virtual DAC, the power amp selected in Circuit mode at Standard rate, and the circuit diagram and component values below" width="860">
  </picture>
</p>

### Volume and peak protection

Master volume is always applied in software, leaving the DAC hardware mixer
untouched. With Harmonics active, the volume control can sit at the virtual
DAC, at a passive pot, at an amplifier's input pot or after the path, so
raising the level drives subsequent devices harder. The volume slider marks
where the playing amp begins to clip, and optional amp protection limits peaks
before the amp.

DSP playback always runs a final true-peak limiter. Auto headroom learns one
gain cut per output for peaks added by EQ, convolution and upsampling, and
attenuation applied ahead of the virtual DAC covers that cut.

### Analysis

The live nonlinear residual isolates what the path adds to the music after
removing its small-signal linear response. Test-signal analysis reports THD,
THD+N, the GedLee metric, the harmonic spectrum, level and frequency sweeps,
and loaded gain and impedance. Aliasing is measured and reported separately
from harmonic distortion.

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
    <img src="docs/images/harm-level-light.webp" alt="Harmonic levels as the test sine input level changes" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-freq-dark.webp">
    <img src="docs/images/harm-freq-light.webp" alt="THD and harmonic levels as the test sine frequency changes" width="420">
  </picture></td>
</tr>
</table>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-output-dark.webp">
    <img src="docs/images/harm-output-light.webp" alt="Loaded gain and impedance plots for the push-pull tube power amp into an 8 ohm ported two-way speaker load" width="860">
  </picture>
</p>

The device editors also show transformer parameters and how fitted curves,
supply sag and tape hysteresis respond to a test signal.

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
    <img src="docs/images/harm-sag-light.webp" alt="Push-pull approximation showing the test signal input level and the level seen by the curve as the supply sags" width="420">
  </picture></td>
<td width="50%" align="center"><picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harm-tape-dark.webp">
    <img src="docs/images/harm-tape-light.webp" alt="One cycle through the Mastering tape approximation, showing a hysteresis loop with rising and falling directions marked" width="420">
  </picture></td>
</tr>
</table>

## Stereo image

- **Crossfeed** provides four published designs or custom cutoff and level
  settings at matched loudness.
- **Binaural (measured)** loads speaker-to-ear impulse responses from a SOFA
  file or a HeSuVi or Impulcifer WAV, with independent left and right ear
  trims.
- **Width** scales stereo width from mono to 2× across the full band or above
  a bass corner. Each step wider raises typical stereo content by about 0.6 dB.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/stereo-image-dark.webp">
    <img src="docs/images/stereo-image-light.webp" alt="Stereo image with Binaural (measured) selected, an example SOFA file, speaker angles, stereo width and separate left and right ear trims" width="760">
  </picture>
</p>

## Pitch, speed and tempo

- **Pitch shift** shifts up to one octave up or down in cents, semitones or
  concert tuning (such as 440 to 432 Hz), with 120 or 240 ms of latency.
- **Varispeed** adjusts speed and pitch together from 0.5× to 1.5×. Enabling
  **Keep pitch** changes tempo only, at source rates up to 96 kHz.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/pitch-dark.webp">
    <img src="docs/images/pitch-light.webp" alt="Pitch shifted up one semitone at High quality, with Varispeed at 1.000×" width="760">
  </picture>
</p>

## A/B and blind tests

Compare any individual stage or build a custom side B with its own chain
settings. Levels match analytically against a K-weighted reference, or **Match
to this track** measures both sides on the current track. Blind ABX, A/B
identification and preference runs compute a binomial p-value and include a
SHA-256 commitment that can be verified after the run.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/blind-test-dark.webp">
    <img src="docs/images/blind-test-light.webp" alt="A/B comparison with EQ on in A and off in B, a 6.10 dB analytic cut on B, Auto headroom and a 16-trial ABX setup" width="760">
  </picture>
</p>

## System-wide processing

The engine opens your DAC directly over ALSA and drives the PipeWire graph from
the DAC clock, processing audio in 64-bit float. It follows the source sample
rate whenever the hardware supports it, reports the active rate path in the
status bar, and applies stage edits live.

| Area | Capabilities |
| --- | --- |
| **Two outputs** | A DSP sink for the whole system or selected apps, plus Audivane Direct for bit-perfect playback at unity volume when format and rate match. |
| **Parametric EQ** | L+R, L and R sections; peaking, shelf, pass, band-pass, notch and all-pass bands; bass, treble and tilt; AutoEQ and Equalizer APO import; target and measurement overlays. |
| **Convolution** | WAV impulse responses or FIR matrices for room correction and crossovers, with a response plot, boost cap and clip warnings. |
| **Output** | True-peak limiting, TPDF and noise-shaped dither, and S16, S24 or S32 output. |
| **Additional stages** | DC blocker, stereo image, pitch shift and varispeed. |
| **Follower DACs** | Up to three additional DACs with clock-drift tracking and their own filters and volume settings. |
| **Presets** | Whole-chain presets and per-page presets. |
| **Desktop integration** | System tray, global volume keys, on-screen display and start at login. |
| **Overload protection** | Steps down to a lighter playback plan under sustained CPU load and reports the fallback. |
| **Monitoring** | Peak meters, pre/post spectrum, active streams and DSP load in the status bar. |

### Room correction and followers

Load a WAV impulse response or a FIR matrix on the Convolution page. A room
calibration bundle installs main-speaker and subwoofer filters together with
their time alignment. Disabling the bundle plays the mains unfiltered and mutes
the followers calibrated by that bundle. Loading a chain preset preserves the
active room calibration, and A/B compares only the main output while followers
keep playing their loaded calibration.

## Install

Audivane DSP targets x86-64 Linux with PipeWire and WirePlumber. Release
artifacts and `SHA256SUMS` are published on
[GitHub Releases](https://github.com/audivane/dsp/releases/latest).

The AppImage installs per user without root. It requires glibc 2.39 or newer
and the host's GTK 3, WebKitGTK 4.1, ALSA, PipeWire and D-Bus libraries.

```sh
curl -fLO https://github.com/audivane/dsp/releases/download/0.13.0/Audivane-DSP-0.13.0-x86_64.AppImage
chmod +x Audivane-DSP-0.13.0-x86_64.AppImage && ./Audivane-DSP-0.13.0-x86_64.AppImage
```

Opening the AppImage offers **Set up and start**, which installs the engine,
desktop app and `avdsp` CLI under `~/.local`, adds an application menu entry
and starts the user service. Pass `--uninstall` to remove the user install, or
add `--purge` to delete its settings as well.

Alternatively, install the distribution package:

```sh
# Arch Linux
curl -fLO https://github.com/audivane/dsp/releases/download/0.13.0/audivane-dsp-0.13.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./audivane-dsp-0.13.0-1-x86_64.pkg.tar.zst

# Ubuntu 24.04+ / Debian 13+
curl -fLO https://github.com/audivane/dsp/releases/download/0.13.0/audivane-dsp_0.13.0-1_amd64.deb
sudo apt install ./audivane-dsp_0.13.0-1_amd64.deb

# Fedora 40+
sudo dnf install https://github.com/audivane/dsp/releases/download/0.13.0/audivane-dsp-0.13.0-1.x86_64.rpm
```

After installing a package, start the user service and open **Audivane DSP**
from your application menu:

```sh
systemctl --user daemon-reload
systemctl --user enable --now audivane-dsp
```

While the engine runs, it holds your DAC exclusively. Run
`systemctl --user disable --now audivane-dsp` to release the DAC back to
WirePlumber. See the [setup guide](https://audivane.app/docs/dsp/) for DAC
selection, routing and troubleshooting.

### Update

```sh
avdsp upgrade            # inspect the latest release, confirm, then update
avdsp upgrade --check    # exit 0 when up to date, 10 when an update exists
```

Run `avdsp upgrade` as your normal user on packaged installs. It downloads the
matching package into `~/.cache/audivane-dsp/upgrade`, verifies it against
`SHA256SUMS`, installs it via `sudo` and confirms the installed version. Pass
`--yes` to skip confirmation or `--version <tag>` to install a specific
release. Package upgrades restart running user engine services, and the desktop
app relaunches into the new version or shows a **Restart** button if it cannot.

To update an AppImage install, run the newer AppImage file. Running an older
AppImage opens the installed version unless `--install` is passed.

## Build from source

See [DEV.md](DEV.md#build-from-source) for build dependencies and commands to
compile the engine, CLI and desktop app.

## Repository

| Path | Contents |
| --- | --- |
| `crates/` | Engine, DSP, I/O, protocol and CLI ([crate map](DEV.md#layout)) |
| `app/` | Desktop app (Tauri 2 and React) |
| `packaging/` | systemd user unit, release packaging scripts (`.deb`, `.rpm`, Arch, AppImage), `PKGBUILD` and Windows installer |
| `windows/` | Windows virtual audio driver ([driver](windows/driver/README.md), MS-PL) and its test tool |
| `docs/` | [Architecture](docs/architecture.md), [control plane](docs/control-plane.md) and [PipeWire driver](docs/pipewire-driver.md) |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for bug reports and pull requests. Pull
requests require a one-time [Contributor License Agreement](CLA.md), presented
by a bot on your first pull request.

## License

Copyright © 2026 Triet ([@Triet1402](https://github.com/Triet1402)).
Audivane DSP is free software under the
[GNU Affero General Public License v3.0 only](LICENSE). Third-party crates and
packages keep their own licenses, listed in
[`THIRD_PARTY_LICENSES.txt`](packaging/THIRD_PARTY_LICENSES.txt). The bundled
fonts (a Geist subset and renamed IBM Plex Mono subsets) are under the SIL
OFL 1.1 ([font licensing](docs/font-licensing.md)), and the target curves are
documented in the `SOURCES.md` files under [`app/src/assets/`](app/src/assets).
The Windows driver in [`windows/driver/`](windows/driver) is derived from
Microsoft's ACX sample drivers and stays under the
[Microsoft Public License](windows/driver/LICENSE).

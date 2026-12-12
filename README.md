<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/audivane-logo-dark.svg">
    <img src="assets/brand/audivane-logo.svg" alt="Audivane" height="56">
  </picture>
</p>

<h3 align="center">System-wide audio DSP, upsampling filters you can inspect, and real-time amp circuits.</h3>

<p align="center">
  64-bit float processing on Linux with PipeWire. Version 0.14 adds experimental Windows 11 x64 support.
</p>

<p align="center">
  <a href="#install"><b>Install</b></a>&nbsp;&nbsp;&nbsp;
  <a href="https://audivane.app/dsp/">Website</a>&nbsp;&nbsp;&nbsp;
  <a href="https://audivane.app/dsp/demo/">Try the demo</a>&nbsp;&nbsp;&nbsp;
  <a href="https://audivane.app/docs/dsp/">Setup guide</a>&nbsp;&nbsp;&nbsp;
  <a href="docs/architecture.md">Architecture</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/app-dark.webp">
    <img src="docs/images/app-light.webp" alt="Parametric EQ in the browser mock app, showing left and right EQ curves over a simulated spectrum, tone and tilt controls, bands, a playback status bar, and the class AB solid-state power amp active in Harmonics" width="860">
  </picture>
</p>

Audivane DSP combines parametric EQ, FIR convolution, measured SOFA headphone
crossfeed and loudness-matched blind tests. See [the 0.14 release notes](CHANGELOG.md#0140).
Each public release
lands here as one squashed commit from a private development repository
(2,205 commits as of 0.14.0). Screenshots use simulated playback in the
browser mock.

## Upsampling

Upsample by integer steps up to ×64, convert between rate families (such as
44.1 to 48 kHz), or downsample (such as 192 to 48 kHz), at output rates up to
3.072 MHz with FIR filters of 1 to 8.4M taps. Long filters use partitioned
FFTs to spread the work across playback blocks, and the app shows each
filter's estimated CPU cost, memory, and delay before you play audio.

- **Recommended** upsamples to the highest power-of-two multiple of the source
  rate your DAC supports, up to 768 kHz, with a passband flat to 20 kHz and a
  stopband starting at Nyquist.
- **Presets** come in linear, minimum, or intermediate phase.
- **Custom** lets you build a filter from scratch or tweak any preset using
  windowed sinc, equiripple, or least-squares designs, with changes heard live.
- **Inspect** plots the frequency response, transition band, impulse response,
  and CPU cost for each source rate.
- **Per-rate fallback** switches to a lighter filter at any source rate that
  exceeds the CPU or build limits, and tells you why.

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

Harmonics chains a virtual DAC, tape, amplifiers, and a speaker or headphone
load, starting from one of 18 stock systems or from Blank. Each device drives
the input impedance of the next.

- **Circuit** solves the amplifier schematic in double precision while music
  plays. Models cover single-ended and push-pull triodes, a push-pull pentode,
  a tube line stage and OTL headphone amp, a class A MOSFET follower, and a
  class AB feedback amp. Every component beside the schematic can be edited
  live. At Standard rate, the class AB amp's small-signal gain stays within
  0.0043 dB and its phase within 0.097° of ngspice across four reactive loads,
  and its fourth harmonic at clipping stays within 0.4 dB with a 1.5x work cap.
- **Approximation** is a lighter model fitted to the circuit, with editable
  harmonic curves, power-supply sag, a transformer or tape core, and an
  output network. Stock approximations are fitted on recorded music across 75 to
  105 dB SPL, focusing on differences above what the music masks. After editing
  a circuit or changing the load, **Refit from circuit** measures it with test tones in the
  background and updates the approximation.
- **Solver rate** runs from 88.2 to 768 kHz, or in Auto mode, which steps down
  if CPU load stays high. The class AB amp requires Standard or higher.
- **Load** includes nine built-in speaker and headphone loads, a flat resistor,
  or an imported impedance curve from REW, ZMA, or CSV.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harmonics-dark.webp">
    <img src="docs/images/harmonics-light.webp" alt="Single-ended triode amp system with digital volume before the virtual DAC, the power amp selected in Circuit mode at Standard rate, and the circuit diagram and component values below" width="860">
  </picture>
</p>

### Volume and peak protection

Master volume is applied in software. On Linux, **Device → Volume** also
offers independent hardware mixer sliders for supported sound cards. With
Harmonics active, the volume control can sit at the virtual DAC, at a passive
pot, at an amplifier's input pot or after the path, so
raising the level drives subsequent devices harder. The volume slider marks
where the playing amp begins to clip, and optional amp protection limits peaks
before the amp.

DSP playback always runs a final true-peak limiter. Auto headroom learns one
gain cut per output for peaks added by EQ, convolution and upsampling, and
attenuation applied ahead of the virtual DAC covers that cut.

### Analysis

The live nonlinear residual shows what the path adds to the music after
removing its small-signal linear response. Test-tone analysis reports THD,
THD+N, the GedLee metric, harmonic spectra, level and frequency sweeps, and
loaded gain and impedance. Aliasing is measured and shown separately from
harmonic distortion.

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

Compare any individual stage or build a custom side B with its own settings.
Levels match analytically against a K-weighted reference, or **Match to this
track** measures both sides on the playing track. Blind ABX, A/B
identification, and preference tests report a binomial p-value and include a
SHA-256 commitment so results can be verified afterward.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/blind-test-dark.webp">
    <img src="docs/images/blind-test-light.webp" alt="A/B comparison with EQ on in A and off in B, a 6.10 dB analytic cut on B, Auto headroom and a 16-trial ABX setup" width="760">
  </picture>
</p>

## System-wide processing

On Linux, the engine opens your DAC directly over ALSA and drives the PipeWire
graph from the DAC clock, processing audio in 64-bit float. It follows the source sample rate
whenever your hardware supports it, shows the active rate path in the status
bar, and applies changes live.

| Area | Capabilities |
| --- | --- |
| **Two outputs** | A system-wide DSP output for all audio or selected apps, plus Audivane Direct for bit-perfect playback at unity gain (0 dB) when format and rate match. |
| **Parametric EQ** | L+R, L and R sections; peak, shelf, pass, band-pass, notch and all-pass bands; bass, treble and tilt; AutoEQ and Equalizer APO import; target and measurement overlays. |
| **Convolution** | WAV impulse responses or FIR matrices for room correction and crossovers, with a response plot, boost cap and clip warnings. |
| **Output** | True-peak limiting, TPDF and noise-shaped dither, and 16-, 24-, or 32-bit output. |
| **Additional stages** | DC blocker, stereo image, pitch shift and varispeed. |
| **Extra DACs** | On Linux, follower DACs (three by default, adjustable) with clock-drift tracking and their own filters and volume settings. |
| **Presets** | Whole-chain presets and per-page presets. |
| **Desktop integration** | System tray, global volume keys, on-screen display and start at login. |
| **Overload protection** | Switches to a lighter playback plan under sustained CPU load and reports the fallback. |
| **Monitoring** | Peak meters, pre/post spectrum, active streams and DSP load in the status bar. |

### Room correction and followers

On Linux, **Device > Advanced > Maximum extra outputs** controls how many
saved followers can run alongside the main DAC. The default is three. Run
`avdsp ctl follower limit` to check it or `avdsp ctl follower limit 0` for
main only. The first N devices count, even when muted or unplugged. The rest
are parked with their settings saved and return muted when space opens up.
Check levels before enabling them. More devices use memory and CPU and can
cause dropouts. The CLI may suggest a lower limit based on estimated CPU use.

Load a WAV impulse response or a FIR matrix on the Convolution page. A room
calibration bundle installs main-speaker and subwoofer filters together with
their time alignment. Disabling the bundle bypasses the main calibration
filters and mutes the followers calibrated by that bundle. Loading a chain
preset preserves the active room calibration. A/B compares the main output
while followers keep playing their loaded calibration. Bundles come from a
room calibration tool that is still in development. FIR convolution with your
own filters works today.

## Install

Audivane DSP targets x86-64 Linux with PipeWire and WirePlumber, with an
experimental Windows 11 x64 build in 0.14. Release artifacts and `SHA256SUMS`
are published on
[GitHub Releases](https://github.com/audivane/dsp/releases/latest).

### Linux

The AppImage installs per user without root. It requires glibc 2.39 or newer
and the host's GTK 3, WebKitGTK 4.1, ALSA, PipeWire and D-Bus libraries.

```sh
curl -fLO https://github.com/audivane/dsp/releases/download/0.14.0/Audivane-DSP-0.14.0-x86_64.AppImage
chmod +x Audivane-DSP-0.14.0-x86_64.AppImage && ./Audivane-DSP-0.14.0-x86_64.AppImage
```

Opening the AppImage offers **Set up and start**, which installs the engine,
desktop app and `avdsp` CLI under `~/.local`, adds an application menu entry
and starts the user service. Pass `--uninstall` to remove the user install, or
add `--purge` to delete its settings as well.

Alternatively, install the distribution package:

```sh
# Arch Linux
curl -fLO https://github.com/audivane/dsp/releases/download/0.14.0/audivane-dsp-0.14.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./audivane-dsp-0.14.0-1-x86_64.pkg.tar.zst

# Ubuntu 24.04+ / Debian 13+
curl -fLO https://github.com/audivane/dsp/releases/download/0.14.0/audivane-dsp_0.14.0-1_amd64.deb
sudo apt install ./audivane-dsp_0.14.0-1_amd64.deb

# Fedora 40+
sudo dnf install https://github.com/audivane/dsp/releases/download/0.14.0/audivane-dsp-0.14.0-1.x86_64.rpm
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

### Update on Linux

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

### Windows (experimental)

Download `Audivane-DSP-<version>-x64-setup.exe` for Windows 11 x64 from the
release, check it against `SHA256SUMS`, and run it. Setup installs for your
user account and asks for administrator access once, to register its audio
outputs. It starts the engine at sign-in and the app in the tray. Open
**Audivane DSP** and choose your DAC: the engine plays to it in WASAPI
exclusive mode, with all DSP.

Setup installs one of two modes:

- **Player mode** (installed unless Windows Test Mode is on). 64-bit players that let you
  pick an output driver list **Audivane DSP** (processed) and
  **Audivane Direct** (bypass). 32-bit players do not see them. Windows
  sounds and other apps keep using your normal Windows output.
- **System-wide mode** (optional). Adds the Audivane test audio driver, with
  Windows sound outputs and per-app routing. In this build it requires
  Windows Test Mode, which lowers Windows driver protection. Setup never
  turns it on; with Test Mode off it installs Player mode and lists the
  steps in its installation details.

Audivane plays one source at a time. Choose another active source on the
Device page or stop the first source and wait 1.5 seconds for the switch.

Unsigned builds can trigger SmartScreen or Microsoft Defender. Do not turn
off Defender or other security features for Audivane. If Defender blocks or
quarantines an Audivane file, stop and
[report it](https://github.com/audivane/dsp/issues) with the Protection
history entry.

Run a newer setup to upgrade in place; settings, presets and your DAC choice
are kept. Uninstall from Windows Settings, and check **Delete the application
data** to remove settings as well.

## Build from source

See [DEV.md](DEV.md#build-from-source) for build dependencies and commands to
compile the engine, CLI and desktop app. The source also supports a
Windows 11 x64 build with WASAPI exclusive output and the Audivane DSP
and Direct virtual endpoints. See the
[Windows build and installer notes](packaging/windows/README.md).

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

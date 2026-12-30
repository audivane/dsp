<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/audivane-logo-dark.svg">
    <img src="assets/brand/audivane-logo.svg" alt="Audivane" height="56">
  </picture>
</p>

<h3 align="center">System-wide audio DSP, inspectable upsampling filters, real-time amp circuits, and live stem mixing.</h3>

<p align="center">
  64-bit float processing on Linux with PipeWire, with experimental Windows 11 x64 support and an in-browser engine.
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
    <img src="docs/images/app-light.webp" alt="Parametric EQ with left and right response curves over the spectrum and editable bands below" width="860">
  </picture>
</p>

Audivane DSP runs parametric EQ, FIR convolution, measured SOFA headphone
crossfeed, live stem separation, codec simulation, and loudness-matched blind
tests in 64-bit float. Release 0.15.0 ships with bundled **Audivane Stems 1.0**
models and connects to the **Audivane Labs 0.2.0** Linux preview (**Roomcal**
and **Speaker Lab**). See [the 0.15.0 release notes](CHANGELOG.md#0150).
Screenshots use simulated playback in the browser mock.

## Upsampling

Upsample by integer steps up to ×64, convert between rate families (such as
44.1 to 48 kHz), or downsample (such as 192 to 48 kHz), at output rates up to
3.072 MHz with FIR filters of 1 to 8.4M taps. Long filters use partitioned
FFTs to spread work across playback blocks, and the app shows each filter's
estimated CPU cost, memory, and delay before playback starts.

- **Recommended** upsamples to the highest power-of-two multiple of the source
  rate your DAC supports, up to 768 kHz, with a passband flat to 20 kHz and a
  stopband starting at Nyquist.
- **Presets** come in linear, minimum, or intermediate phase.
- **Custom** lets you build a filter from scratch or edit any preset using
  windowed sinc, equiripple, least-squares, or tunable multi-stage cascade
  designs, with changes heard live.
- **Inspect** plots frequency response, transition band, impulse response, and
  CPU cost for each source rate.
- **Per-rate fallback** switches to a lighter filter at any source rate that
  exceeds CPU or build limits and explains why.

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
| Cascades | Multi-stage ×2 and ×3 filters using FIR, FFT, elliptic, or inverse Chebyshev stages. |
| Interpolators, block FFT | Near-zero CPU and delay, or a brick-wall response per block. |
| NOS | Zero-order hold that repeats each sample at integer ratios. |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/upsampling-dark.webp">
    <img src="docs/images/upsampling-light.webp" alt="Upsampling with a 65,536-tap linear-phase Kaiser filter at ×4, Stop at Nyquist selected, showing cost by source rate along with transition and impulse plots" width="860">
  </picture>
</p>

## Circuit Lab

Circuit Lab (formerly Harmonics) simulates amplifier circuits in 64-bit float
while audio plays. Chain a virtual DAC, tape, preamps, power amps, and a
speaker or headphone load, starting from 23 stock systems, 11 built-in
reference circuit decks, or Blank. Each device drives the input impedance of
the next.

- **Physical** solves the schematic live in double precision. Built-in models
  cover single-ended and push-pull triodes (including cathodyne driver and
  dual-mono supplies), a push-pull pentode, a tube line stage and OTL headphone
  amp, a class A MOSFET follower, and Reference and Vintage class AB feedback
  amps. Every component in the interactive schematic editor can be edited live.
  At Standard rate, the Reference class AB amp's small-signal gain stays within
  0.0043 dB and its phase within 0.097° of ngspice across four reactive loads,
  and its fourth harmonic at clipping stays within 0.4 dB with a 1.5x work cap.
- **Custom SPICE-style decks** import `.cir`, `.net`, and `.sp` decks with
  triode, pentode, BJT, MOSFET, JFET, and output transformer models, or start
  from 11 built-in reference decks spanning lightweight live stages (J113 line
  stage, single-ended Class A MOSFET preamp and power amp, SRPP tube preamp,
  OTL headphone amp, single-ended triode power amp, and 1969 Class A BJT amp)
  up to heavier Expert and Quick fit designs (complementary Class A FET, Class
  AB Lin-topology, symmetrical Class AB, and complementary JFET-BJT headphone
  amps). Oversized decks can be fitted offline with **Quick fit**, or run live
  using opt-in **Expert** sparse circuit playback (under **Device → Advanced**)
  with admission checks and sustained-overload protection.
- **Parametric** runs a lighter model fitted to the circuit, with editable
  harmonic curves, power-supply sag, a transformer or tape core, and an output
  network. Stock parametric models are fitted on recorded music from 75 to 105 dB
  SPL. After editing a circuit or changing the load, **Refit from circuit**
  measures it with test tones in the background and updates the parametric model.
- **Solver rate** runs from 88.2 to 768 kHz, or in Auto mode, which steps down
  if CPU load stays high. Class AB amps and custom circuits require Standard or
  higher.
- **Load** includes nine built-in speaker and headphone loads, a flat resistor,
  or an imported impedance curve from REW, ZMA, or CSV.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/harmonics-dark.webp">
    <img src="docs/images/harmonics-light.webp" alt="Circuit Lab with the power amp selected, its schematic and component controls" width="860">
  </picture>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/custom-circuit-dark.webp">
    <img src="docs/images/custom-circuit-light.webp" alt="Custom circuit editor showing an amplifier schematic and editable component values" width="860">
  </picture><br><sub>Interactive custom circuit editor with an imported SPICE-style OTL headphone amp deck.</sub>
</p>

### Volume and peak protection

Master volume runs in software. On Linux, **Device → Volume** also offers
hardware mixer sliders for supported sound cards. With Circuit Lab active, the
volume control can sit at the virtual DAC, at a passive pot, at an amplifier's
input pot, or after the path, so raising the level drives later devices harder.
The volume slider marks where the playing amp begins to clip, and optional amp
protection limits peaks ahead of the amp.

DSP playback includes a final true-peak limiter with optional zero-delay
bypass. Auto headroom learns one gain cut per output for peaks added by EQ,
convolution, and upsampling, and attenuation ahead of the virtual DAC covers
that cut.

### Analysis

The live nonlinear residual shows what the path adds to the music after
removing its small-signal linear response. Test-tone analysis reports THD,
THD+N, the GedLee metric, harmonic spectra, level and frequency sweeps, and
loaded gain and impedance. Aliasing is measured and shown separately from
harmonic distortion, and device editors show transformer parameters alongside
transfer curves, supply sag, and tape hysteresis plots.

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

## Stems

**Audivane Stems 1.0** runs on your CPU before the other DSP stages.
New setups use six stems (drums, bass, vocals, guitar, piano and other).
The four-stem layout folds guitar and piano into other. Every stem has its own gain (−24 to
+6 dB), mute, solo, up to four EQ bands, stereo width, pan, crossfeed, and a
stereo-linked peak compressor. The residual (material outside the stems) has
its own gain and mute. With all controls neutral, the output matches the
delayed source bit for bit.

In the [browser player](https://audivane.app/dsp/), open **Stems** to mix
six sources before Codec. It downloads and caches just the model you select.
For slower devices, choose **Export only**. [Player → Preprocess](docs/desktop-files.md#render-in-the-browser-player)
can save the processed mix or an individual dry stem as a stereo WAV.

The full package includes all three **Audivane Stems 1.0** tiers. The minimal
Linux package lets you import them separately. Each tier supports four and
six stems at full precision.

| Model | Alignment delay at 44.1 kHz | Notes |
| --- | ---: | --- |
| **Small** | 2.9 ms (128 frames) | Lowest CPU use and lowest latency. Default choice on first enable. |
| **Medium** | 2.9 ms (128 frames) | Higher separation quality at the same alignment delay. |
| **Quality** | 23.2 ms (1,024 frames) | Uses 7 future hops of lookahead before resampling, host queue, and output buffer. |

If the machine falls behind, the runtime guard adds worker time or turns the
stage off and fades back to the delayed source (or silence, if **Fallback →
Silence** is chosen). Choosing a larger processing block gives heavy models
more time per cycle.

You can also import one native tier folder containing `model.json`,
`weights.bin`, and `SHA256SUMS` (or an ONNX model folder) through the Stems
model menu (**Import folder…**), `avdsp ctl stems import <folder>`, or the web
UI. See [the Stems control-plane guide](docs/control-plane/stems.md) for model
verification, delay accounting, and CLI commands.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/stems-dark.webp">
    <img src="docs/images/stems-light.webp" alt="Drums, Bass, Vocals, Guitar, Piano, Other and Residual strips with the Vocals EQ open" width="860">
  </picture>
</p>

## Stereo image

- **Crossfeed** provides four published designs or custom cutoff and level
  settings at matched loudness.
- **Binaural (measured)** loads speaker-to-ear impulse responses from a SOFA
  file, a four-channel WAV (`LL, LR, RL, RR`), or a HeSuVi or Impulcifer WAV,
  with independent left and right ear trims.
- **Width & mono bass** scales stereo width from mono to 2× across the full
  band or above a bass corner, with optional mono bass and a side-channel
  (`L - R`) curve. Each step wider raises typical stereo content by about
  0.6 dB.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/stereo-image-dark.webp">
    <img src="docs/images/stereo-image-light.webp" alt="Stereo image with Binaural (measured) selected, an example SOFA file, speaker angles, stereo width and separate left and right ear trims" width="760">
  </picture>
</p>

## Pitch, speed and tempo

- **Pitch shift** shifts up to one octave up or down in cents, semitones, or
  concert tuning (such as 440 to 432 Hz), with optional formant preservation,
  on-demand tuning detection against A = 440 Hz, and 120 or 240 ms of latency.
- **Varispeed** adjusts speed and pitch together from 0.5× to 1.5×. Enabling
  **Keep pitch** changes tempo only, at source rates up to 96 kHz.

## Live codec

**Stages → Codec** runs a live encode-and-decode round trip before Pitch on a
fixed 48 kHz stereo chain with one main output and no followers (browser
playback requires a 48 kHz track). Downstream upsampling still applies.

- **Inline codecs** (Linux, Windows, and browser): **PCM16** (0 ms), **aptX**
  at 384 kbps (1.96 ms), **aptX HD** at 576 kbps (1.96 ms), **SBC** at 96 to
  320 kbps (4.19 ms), **LDAC** at 330, 660, or 990 kbps (5.33 ms), **Opus** at
  32 to 256 kbps (7.5 ms), and **LC3** at 32 to 320 kbps (12.5 ms).
- **Worker codecs** (Linux bundle, no system FFmpeg needed; requires a
  processing block of 2,048 frames or less): **MP2**, **AAC**, **Ogg Vorbis**,
  and **MP3**. At the 256-frame default block at 48 kHz, MP2 adds 53.33 ms, AAC
  80 ms, Vorbis 96 ms, and MP3 117.33 to 186.67 ms depending on bitrate. At a
  1,024-frame period, those delays are 80 ms (MP2), 106.67 ms (AAC), 122.67 ms
  (Vorbis), and 144 to 213.33 ms (MP3).

These figures exclude device buffers, other DSP stages, and real wireless
links; radio transmission and packet loss are not simulated. Choose **Compare
in B** on the Codec page to compare two live codecs in **A/B compare** with
automatic delay alignment. See
[codec delays and routing](docs/control-plane/chain.md#live-codec).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/codec-dark.webp">
    <img src="docs/images/codec-light.webp" alt="Live Codec settings for a comparison in DSP" width="860">
  </picture>
</p>

## Files, A/B and blind tests

In the desktop sidebar, **Files** opens a local audio file (up to two hours, 8
to 192 kHz) to stream through the system output or export through Chain A as
32-bit float WAV, 24-bit WAV, or 24-bit FLAC (with optional TPDF dither, Trim
from 0 to −60 dB, and **Include tail**).

- **Original** exports the unmodified source. **DSP chain** includes EQ,
  convolution, and other portable stages. **DSP + destination** also includes
  enabled Roomcal calibration or measured binaural processing.
- Turn off Stems and Varispeed before exporting DSP. A fitted or physical
  virtual speaker requires a 48 kHz source, and a model with neutral Roomcal
  built in needs **DSP + destination** with separate Roomcal off.
- **Codec → File preprocessing** appends up to two offline codec stages after
  the chosen DSP mode and writes 48 kHz stereo WAV or FLAC. Turn off the live
  codec first so the signal is not encoded twice.
- **A/B compare → File passage** shares the same open file and selection (0.5
  to 30 seconds) for prepared codec and DSP comparisons, residual difference
  auditioning, saveable recipes, and blind ABX tests. Linux packages bundle the
  audio tools so offline codecs and file tests work without system FFmpeg. See
  [file listening and codec comparisons](docs/desktop-files.md).
- **Browser player**: in the web engine, **Player → Add files** streams local
  tracks through browser DSP and **Preprocess** exports 32-bit float stereo WAV
  up to 256 MiB (about 110 MiB for five minutes of stereo at 48 kHz without
  upsampling).

Live **A/B compare** compares stages or a custom side B (including two live
codecs or two fitted virtual speakers) with automatic delay alignment. Levels
match analytically against a K-weighted reference, or **Match to this track**
measures both sides on the playing audio. Blind ABX, A/B identification, and
preference tests report a binomial p-value and a SHA-256 commitment so results
can be verified afterward.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/blind-test-dark.webp">
    <img src="docs/images/blind-test-light.webp" alt="A/B comparison with EQ on in A and off in B, level matching and blind test controls" width="760">
  </picture>
</p>

## Visualizer

Open **Visualizer** to inspect live playback:

- **Spectrum and spectrogram**: view **Input**, **Output**, or **Both** from
  20 Hz to 20 kHz, with fractional-octave smoothing, **Peak** hold, **Freeze**
  (pauses the plot while playback continues), and **Reset**. **Settings** sets
  attack (10 to 100 ms), release (100 to 1,000 ms), display range (60, 90, or
  120 dB), and spectrogram history (Off, 3, 6, or 12 seconds), independently of
  the EQ graph.
- **Levels and stereo**: left/right Peak and RMS meters in dBFS, a stereo
  scope, phase correlation (−1 to +1), and side energy (0% to 100%).
- **Circuit Lab test tone**: when Circuit Lab is active, a silent in-memory
  tone measures THD, THD+N (20 Hz to 20 kHz), and harmonic orders (H2 to H9) at
  the frequency and drive you choose.

The Visualizer is hidden during blind tests.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/visualizer-dark.webp">
    <img src="docs/images/visualizer-light.webp" alt="Visualizer with spectrum, spectrogram, output meters and stereo scope" width="860">
  </picture>
</p>

## Audivane Labs 0.2.0 (Linux preview)

**Audivane Labs 0.2.0** adds two companion desktop apps on Linux that share an
export library with Audivane DSP:

- **Roomcal** measures speaker responses around the listening seat (stereo with
  or without a separately routed subwoofer), designs 48 kHz room calibration
  bundles (including **Neutral for Speaker Lab** when a virtual speaker
  supplies the target curve), and loads them into **DSP → Convolution → Room
  calibration**. It also captures ear measurements (requiring two simultaneous
  48 kHz microphone channels, plus an electrical timing input on the same clock
  for directional takes) and saves measured binaural responses to **DSP →
  Stereo image → Binaural**.
- **Speaker Lab** models speaker cabinets, ports, crossovers, and coupled
  amplifier-driver behavior. Exported fitted models load into **DSP → Virtual
  speaker** for live 48 kHz stereo playback (one main output, no followers,
  measured binaural off), with Drive, Trim, driver level controls, an in-memory
  magnitude, phase, and `L - R` phase plot, and live A/B comparison. For a
  full-track coupled simulation at 192 or 384 kHz, save an offline physical
  model and select it under **Virtual speaker → File preprocessing** (or load a
  native or physical model manually in the browser player).

## Tune playback latency

Open **Device → Advanced**:

- **Processing block** sets how many frames the engine processes per cycle
  (default 256 frames at 48 kHz; choices from 128 to 4,096). On Linux, each
  option shows estimated total delay during playback and estimated output queue
  time while idle. Hover over latency in the status bar to see what the device
  accepted.
- **Main queue** (Linux only) chooses **Standard** (3 periods, default) for
  more headroom under heavy effects or **Low latency** (2 periods). Choose both
  settings before clicking **Apply** to reopen the output once. If audio drops
  out or Varispeed caps at 1×, pick a larger block. **Use default** restores
  256 frames at 48 kHz and Standard queue. Upgrades preserve saved settings.

## System-wide processing

On Linux, the engine opens your DAC directly over ALSA and drives the PipeWire
graph from the DAC clock, processing audio in 64-bit float. It follows the
source sample rate whenever hardware supports it, shows the active rate path in
the status bar, and applies edits live.

| Area | Capabilities |
| --- | --- |
| **Two outputs** | A system-wide DSP output for all audio or selected apps, plus Audivane Direct for bit-perfect playback at unity gain (0 dB) when format and rate match. |
| **Parametric EQ** | L+R, L and R sections; peak, shelf, pass, band-pass, notch, and all-pass bands; bass, treble, and tilt; AutoEQ and Equalizer APO import; target and measurement overlays. |
| **Convolution** | WAV impulse responses or FIR matrices for room correction and crossovers, with a response plot, boost cap, and clip warnings. |
| **Output** | True-peak limiting (with optional zero-delay bypass), TPDF and noise-shaped dither, and 16-, 24-, or 32-bit output. |
| **Remote control** | Phone and browser remote control (`audivane-web`) over your local network with QR pairing and remote filter, bundle, and stem model uploads. |
| **Extra DACs** | Follower DACs (three by default, adjustable) with clock-drift tracking and their own filters and volume settings. |
| **Presets** | Whole-chain presets and per-page presets. |
| **Desktop integration** | System tray, global volume keys, on-screen display, and start at login. |
| **Overload protection** | Switches to a lighter playback plan under sustained CPU load and reports the fallback. |

### Room correction and followers

**Device → Advanced → Maximum extra outputs** sets how many saved followers can
run alongside the main DAC (default 3). Run `avdsp ctl follower limit` to check
it or `avdsp ctl follower limit 0` for main only. The first N devices count,
even when muted or unplugged; the rest are parked with their settings saved and
return muted when space opens up. Check levels before unmuting them.

Load a WAV impulse response or FIR matrix on the Convolution page, or load a
room calibration bundle from **Roomcal**. A calibration bundle installs
main-speaker and subwoofer filters together with their time alignment.
Disabling the bundle bypasses main calibration filters and mutes followers
calibrated by that bundle. Loading a chain preset keeps the active room
calibration. A/B compares the main output while followers continue playing
their loaded calibration.

## Platform limits

| Area | Linux (x86-64) | Windows 11 (x64, experimental) | Browser (WebAssembly) |
| --- | --- | --- | --- |
| **Audio output** | Direct ALSA `hw:` DAC driving PipeWire | WASAPI exclusive DAC; Player mode (64-bit players) or System-wide mode (requires Windows Test Mode) | In-page `AudioWorklet` for local tracks |
| **Extra DACs** | Supported (default limit 3) | Supported over WASAPI exclusive | Single output only |
| **Hardware mixer & Main queue** | Supported | Not available | Not available |
| **Live codecs** | All 11 (7 inline + bundled MP2, AAC, Vorbis, MP3 workers) | 7 inline codecs (PCM16, aptX, aptX HD, SBC, LDAC, Opus, LC3) | 7 inline codecs at 48 kHz |
| **Offline Files & passage ABX** | Bundled audio tools; WAV/FLAC export up to ~4 GiB float | Requires local FFmpeg on `PATH` for codec tools | 32-bit float WAV export up to 256 MiB |
| **Audivane Stems 1.0** | Bundled Small, Medium, Quality + folder import | Bundled Small, Medium, Quality + folder import | Local playback when staged |
| **Audivane Labs 0.2.0** | Preview (Roomcal, Speaker Lab, shared library) | Not available; load exported files manually | Load exported speaker files manually |

macOS, DSD output, raw 32-bit integer input paths, and GPU DSP filtering are
not supported.

## Install

Audivane DSP targets x86-64 Linux with PipeWire and WirePlumber, with an
experimental Windows 11 x64 build. Release binaries are compiled for baseline
x86-64 and select AVX2 and FMA paths at runtime when supported, falling back to
portable x86-64 otherwise. Release artifacts and `SHA256SUMS` are published on
[GitHub Releases](https://github.com/audivane/dsp/releases/latest).

### Linux

The AppImage installs per user without root. It requires glibc 2.39 or newer
and the host's GTK 3, WebKitGTK 4.1, ALSA, PipeWire, and D-Bus libraries.

```sh
curl -fLO https://github.com/audivane/dsp/releases/download/0.15.0/Audivane-DSP-0.15.0-x86_64.AppImage
chmod +x Audivane-DSP-0.15.0-x86_64.AppImage && ./Audivane-DSP-0.15.0-x86_64.AppImage
```

Opening the AppImage offers **Set up and start**, which installs the engine,
desktop app, and `avdsp` CLI under `~/.local`, adds an application menu entry,
and starts the user service. Pass `--uninstall` to remove the user install, or
add `--purge` to delete its settings as well.

Alternatively, install the distribution package:

```sh
# Arch Linux
curl -fLO https://github.com/audivane/dsp/releases/download/0.15.0/audivane-dsp-0.15.0-1-x86_64.pkg.tar.zst
sudo pacman -U ./audivane-dsp-0.15.0-1-x86_64.pkg.tar.zst

# Ubuntu 24.04+ / Debian 13+
curl -fLO https://github.com/audivane/dsp/releases/download/0.15.0/audivane-dsp_0.15.0-1_amd64.deb
sudo apt install ./audivane-dsp_0.15.0-1_amd64.deb

# Fedora 40+
sudo dnf install https://github.com/audivane/dsp/releases/download/0.15.0/audivane-dsp-0.15.0-1.x86_64.rpm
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
selection, routing, and troubleshooting.

### Update on Linux

```sh
avdsp upgrade            # inspect the latest release, confirm, then update
avdsp upgrade --check    # exit 0 when up to date, 10 when an update exists
```

Upgrade 0.14 in place to the full 0.15 package before switching to minimal.
Removing 0.14 first can delete settings and presets. Back up
`~/.config/audivane-dsp/` before switching editions.

Run `avdsp upgrade` as your normal user on packaged installs. It keeps your
current edition (full or minimal), downloads the matching package into `~/.cache/audivane-dsp/upgrade`, verifies it against
`SHA256SUMS`, installs it via `sudo`, and confirms the installed version. Pass
`--yes` to skip confirmation or `--version <tag>` to install a specific
release. Package upgrades restart running user engine services, and the desktop
app relaunches into the new version or shows a **Restart** button if it cannot.

To update an AppImage install, run the newer AppImage file. Running an older
AppImage opens the installed version unless `--install` is passed.

### Windows (experimental)

Download `Audivane-DSP-<version>-x64-setup.exe` for Windows 11 x64 from the
release, check it against `SHA256SUMS`, and run it. Setup installs for your
user account and asks for administrator access once to register its audio
outputs. It starts the engine at sign-in and the app in the tray. Open
**Audivane DSP** and choose your DAC: the engine plays to it in WASAPI
exclusive mode with all DSP.

Setup installs one of two modes:

- **Player mode** (installed unless Windows Test Mode is on). 64-bit players
  that let you pick an output driver list **Audivane DSP** (processed) and
  **Audivane Direct** (bypass). 32-bit players do not see them. Windows sounds
  and other apps keep using your normal Windows output.
- **System-wide mode** (optional). Adds the Audivane test audio driver with
  Windows sound outputs and per-app routing. In this build it requires Windows
  Test Mode, which lowers Windows driver protection. Setup never turns it on;
  with Test Mode off it installs Player mode and lists the steps in its
  installation details.

Audivane plays one source at a time. Choose another active source on the Device
page or stop the first source and wait 1.5 seconds for the switch.

**Sample rates.** The Device page lists the rates each source can play on your
DAC. Shared Windows apps reach Audivane at the Windows mix rate (44.1 or
48 kHz, set on the Device page in System-wide mode; a change can interrupt
other apps), whatever the file's rate. A player on Audivane DSP or Audivane
Direct can send the file's own rate. For example, a 44.1 kHz song in a 48 kHz
Windows mix reaches a capable DAC at 192 kHz with ×4 upsampling, and at
176.4 kHz from a player. Audivane Direct from a player plays native DAC rates
only. For Direct from Windows apps, **When the DAC lacks the rate** chooses
between conversion and native only.

**Extra DACs.** Under **Also play on** on the Device page, add a second DAC
(such as a subwoofer DAC) in either mode. It starts muted. You can adjust its
volume, delay, and EQ. Audivane holds active DACs exclusively, even while
muted, so other apps cannot use them until you remove them or release the DACs.
If a DAC is busy, unplugged, or cannot play the current rate, the main DAC
keeps playing and the page shows why. From the command line, `avdsp ctl
devices` lists endpoint IDs, and `avdsp ctl follower add '<endpoint ID>'` adds
one (an ALSA device such as `hw:CARD=USB,DEV=0` on Linux).

Unsigned builds can trigger SmartScreen or Microsoft Defender. Do not turn off
Defender or other security features for Audivane. If Defender blocks or
quarantines an Audivane file, stop and
[report it](https://github.com/audivane/dsp/issues) with the Protection history
entry.

Run a newer setup to upgrade in place; settings, presets, and your DAC choice
are kept. Uninstall from Windows Settings, and check **Delete the application
data** to remove settings as well.

## Build from source

See [DEV.md](DEV.md#build-from-source) for build dependencies and commands to
compile the engine, CLI, and desktop app. The source also supports a Windows 11
x64 build with WASAPI exclusive output and the Audivane DSP and Direct virtual
endpoints. See the
[Windows build and installer notes](packaging/windows/README.md).

## Repository

| Path | Contents |
| --- | --- |
| `crates/` | Engine, DSP, I/O, protocol, and CLI ([crate map](DEV.md#layout)) |
| `app/` | Desktop app (Tauri 2 and React) |
| `packaging/` | systemd user unit, release packaging scripts (`.deb`, `.rpm`, Arch, AppImage), `PKGBUILD`, and Windows installer |
| `windows/` | Windows virtual audio driver ([driver](windows/driver/README.md), MS-PL) and its test tool |
| `docs/` | [Architecture](docs/architecture.md), [control plane](docs/control-plane.md), [desktop files](docs/desktop-files.md), and [PipeWire driver](docs/pipewire-driver.md) |
| `tests/` | Manual loopback rig scripts and NumPy/SciPy reference checks ([tests/README.md](tests/README.md)) |
| `tools/` | Build, verification, and fitting scripts |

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

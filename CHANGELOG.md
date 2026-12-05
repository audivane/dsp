# Changelog

## 0.12.0

706 commits in the private repository since 0.11.2.

### Highlights

- **Harmonics: build a system.** The signal path shows the virtual DAC,
  recording, amplifier and load slots, with an editor for each device.
  Start from a stock system or build a path from Blank. The amp sees the
  next device's input impedance, including your speaker or headphone
  load. Choose a built-in load or import a measured REW, ZMA or CSV
  impedance curve.
- **Circuit and Approximation.** Run tube, MOSFET or class AB feedback
  circuits with editable parts, or use a lighter fitted model. Devices
  can carry both and switch between them. Refit an approximation after
  changing the circuit or load and see how closely it follows the
  circuit over the volume range. The stock systems include new circuit
  variants and updated transformer, tape and loaded amplifier models.
- **Volume inside Harmonics.** Place the knob at the source, at a passive
  pot, at an amplifier's input pot or after the path. Turning it up
  drives the devices after it harder. Tape in the Recording slot runs
  at the recording's level. The amp gain switch adds 0, 3 or 6 dB, and
  the volume slider marks where a full-scale signal starts clipping
  the amp. Optional amp protection limits peaks before the amp.
- **Harmonics Analysis.** On the music, see input level, the nonlinear
  residual after removing the small-signal response, and its history.
  Test signals show the loaded response, impedance, harmonic spectrum
  and sweeps by frequency and level. Aliasing is reported separately
  from harmonic distortion.
- **Measured crossfeed for headphones.** Load a SOFA or HeSuVi/Impulcifer
  WAV in Stereo image. SOFA lets you choose the speaker angles. Adjust
  each ear's level after choosing the response.
- **Class AB amp: accurate at clip when the CPU keeps up.** The class AB
  circuit gets 1.5 times more solver work than before, which brings its
  distortion at the clip point in line with an offline circuit simulator
  (H4 was about 16 dB too high). Each stereo channel solves on its own
  CPU core, so clipping one channel no longer slows the other. If the
  amp makes an output fall behind,
  that output steps back to the previous work limit and shows "Class AB
  solver work reduced". It returns after 3 seconds without trouble, and
  waits longer if it keeps falling behind. Offline renders, analysis,
  A/B and fitting always use the higher limit.

### Harmonics in detail

The curve layers introduced in 0.11 now form the Approximation model.
Devices connect at line or speaker jacks. A load box brings a speaker
output back to line level.

- **Circuit models, new in 0.12.** A nodal circuit solver runs each amp
  in double precision at its own solver rate, with polyphase resampling
  around it. Models:
  - single-ended triode amp, with fixed or cathode bias, a solid-state
    or tube rectifier and CLC supply, or direct coupling;
  - push-pull triode amp, with matched or mismatched tubes;
  - push-pull pentode amp, with a solid-state or tube rectifier;
  - tube line stage with an optional cathode follower, also used for the
    OTL headphone amp and the tube output stage;
  - zero-feedback class A MOSFET follower;
  - class AB solid-state power amp: a bipolar output stage inside a
    global feedback loop, with high injection, junction charge and
    storage time in its transistors, which recovers from rail clipping.
- **Supplies and transformers are part of the circuit.** Rectifiers,
  reservoir capacitors and chokes make the B+ sag with the music, and
  devices on one chassis share their rails. Output transformers
  saturate toward the bass. Swapping a tube (high-mu, medium-mu or a
  low-mu power triode) brings the operating point for its role, checked
  against its plate voltage and dissipation limits.
- **Editing a circuit.** A circuit comes fully wired from its topology.
  Edit part values beside the circuit diagram, add or remove optional
  parts such as a cathode bypass or a follower, and set pot values and
  tapers. Edits apply while the music plays.
- **Solver rates and CPU.** Low, Standard, High, Highest or Match
  output. Auto starts at Standard and steps down on eligible circuits
  under sustained load. Each circuit has a minimum rate. Independent
  circuit lines solve in parallel on worker threads, and a hard cap on
  solver work per block keeps heavy clipping from stalling playback.
  Each circuit counts its clipped and fallback samples.
- **Circuit to Approximation fitting.** The 0.11 layers live on as the
  Approximation, a lighter model built from the same parts: signed H2 to
  H9 curves, frequency shaping, supply sag and bias shift, a transformer
  or tape core, plus a new output network. The fitter turns a circuit
  into these layers: it measures the loaded circuit at the input voltage
  it is wired for, across the drive range, and fits the curves, their
  frequency shaping and the core, and fits the output network to the
  loaded complex response. Stock systems that carry both models ship
  with a fit for their circuit.
  Refit a device after editing its circuit or changing its load.
  The in-app fit measures the circuit with test tones in the background
  and reports how closely it follows the circuit across the volume
  range. Every stock fit now comes from an in-house method that trains
  it end to end on recorded music against its circuit, scored with a
  masking model, with test tones as a check.
- **Loads.** Nine built-in loads (bookshelf, sealed, floorstanding and
  full-range speakers, an electrostatic panel, dynamic and planar
  headphones, multi-driver in-ear monitors) or a flat resistor, or
  import a measured REW, ZMA or CSV impedance curve. The amp's output
  impedance and transformer or output filter shape the response into it.
- **Stock systems.** 18 systems, up from 9, from class A and class AB
  solid-state amps through single-ended, push-pull, OTL and mixed tube
  chains to class D and mastering tape. Every part stays editable, and a
  saved copy of a stock system can be reset to the calibrated stock.

### Changed

- **Volume is software only.** The engine leaves the DAC's mixer and
  playback switch alone. Old volume modes migrate to a software setting
  and ceiling based on the previous listening level. If the mixer was
  already turned down, playback can be lower after the upgrade.
- **Peak protection.** The final output limiter runs during DSP playback.
  Old Limiter Off settings become Limit, and the amp-specific switch for
  skipping the final limiter is gone. Fixed output headroom is gone too.
  With Auto headroom, each output learns one cut from playback that
  stays through edits and comparisons. Turning down a digital volume
  ahead of the virtual DAC can cover that cut.
- **A/B levels.** Auto headroom shares the cut learned from the music
  across both sides. Level matching still turns down the louder side.
  If a side has its volume in a Harmonics path, that level match acts
  at its knob and changes how hard the amp is driven. A track-based
  measurement cannot lock if the final limiter was reducing level.
- **Saved Harmonics settings.** Older configurations and presets are
  converted to device paths where possible. Parallel layers now run in
  series. The old Drive follows volume switch and the separate Volume
  device give way to the knob position. Old Cap volume settings become
  amp limiting. Old solver tiers below a circuit's minimum become Auto.
- **Loads and presets.** Switching systems keeps the last load for that
  jack level, except for full systems that bring their own load. The
  engine measures the new load's level against Harmonics off in the
  background and ramps in the small-signal correction during playback.
- **Recommended systems order.** The list starts with the class A and
  class AB solid-state amps, then single-ended and push-pull tube amps,
  mixed tube and solid-state chains and headphone amps. The class D amp,
  Mastering tape and Mastered on tape, played on tubes close the list.

### Fixed

- The service can save the failsafe mute record and follower clocks in its
  state directory.
- The rate picker accounts for active followers and recognises different
  ALSA names for the same device. A failed follower open keeps its last
  probe, and a follower muted by room calibration stops restricting the
  listed rates.
- Compatible width edits in measured crossfeed keep the convolution
  history, so moving the width control avoids starting the response over.

### Known limitations

- Harmonics plays one series path per output, from one source to one
  load.
- Circuit models cost more CPU than approximations. The class AB circuit
  needs at least the Standard solver and two fast CPU cores: with
  128-frame buffers, a steady tone at its clip point can still run late
  on weaker machines. Larger buffers avoid it. Heavy clipping can trigger
  solver fallback, shown in the circuit's counter.
- Driven hard into clipping with loud treble, the class AB circuit
  distorts less than the real circuit: the solver cannot follow how
  long the amp stays stuck at the rail, so it falls back to a cleaner
  output for those samples.
- Measured crossfeed leaves headphone compensation to you, for example
  with EQ.
- A/B switches the main output only.

### Coming next

- **Multi-output Harmonics.** One system spread across several DACs,
  with crossovers and an amp and load per output, to model setups such
  as bi-amping or separate amps for the mains and a sub.
- **More approximations fitted on music.** Extend the end-to-end music
  fitting (differentiable DSP) from the class A and class AB amps to
  every system, with extra blocks where a circuit needs them, at
  approximation CPU cost.
- **More circuit models.** New amp topologies, and circuit versions of
  the devices that only have an approximation today, such as class D
  and tape.
- **Lighter circuits.** Lower solver cost for the class AB circuit at
  small buffers, so it keeps full accuracy on more CPUs.

## 0.11.2

- Room calibration: a switch. The loaded calibration can be turned off and
  on without unloading it, from its row on the Convolution page, the
  sidebar or `avdsp ctl bundle enable off|on` (`bundle_enable` on the
  control socket). Off, the main speakers play without it and the
  followers it calibrates (a sub) are muted; a follower keeps its filter
  loaded, so a sub never plays full range. The sidebar's Convolution
  button no longer pretends to switch a loaded calibration, and its
  per-filter buttons switch the right filter when a calibration is
  loaded.
- Harmonics: during an A/B comparison where only one side has a
  harmonics stage, the live view keeps showing what that stage adds while
  the other side plays, and says which side it shows.
- Pitch: Reset to 0 in the Tuning (Hz) view stays in that view.
- Output: the noise-shaping note and its rate warning line up under the
  controls at every window width.
- Stereo image: marker labels on the response graph no longer overlap.

## 0.11.1

- Engine: A/B level matching no longer misjudges a pair where only one
  side has harmonics and the two sides use different upsampling filters.
  The side without harmonics read 3 dB quieter than it was (the output
  headroom counted against it), so the louder side was turned down by
  about 3 dB too much.
- Engine: the automatic A/B headroom only makes room for what B needs
  beyond A's own peaks. Chain A already plays at its natural gain (the
  output headroom and the limiter handle its peaks), so turning A/B on no
  longer turns A down when B peaks no higher, as when B only switches
  the DC block or harmonics off.
- App: finer volume and balance. Alt with the arrow keys or the wheel
  moves 0.01 dB, typed values keep two decimals, and the readout shows
  them. The volume-key step offers 0.1 dB.

## 0.11.0

### Highlights

- **Harmonics, rebuilt**: the stage is now a stack of layers, each one
  editable, added together or run one after the other.
  - **Harmonic layers**: H2 to H9, each with its own level and sign, a
    switch that inverts every even order at once (which half-wave is
    flattened, as when one inverting stage follows another), drive (where
    a full-scale sine sits on the curve) and amount.
  - **Against frequency**: harmonic levels can rise or shelve toward the
    bass or the treble, with selectable shelf slopes and per-order
    overrides for matching a measured device. By default the bass rise
    applies to the odd orders only, as core saturation adds mostly odd
    harmonics.
  - **Dynamics**: supply sag (attack, release and depth: loud passages
    turn the drive down) and bias shift (attack, release and depth:
    sustained loud passages move the operating point and the even/odd
    balance). Every sag layer shares one supply.
  - **Transformer and tape layers**: core saturation that rises toward the
    bass, and tape hysteresis with loop width, saturation character and
    asymmetry. Tape presets are fitted to measured tape.
  - **Presets**: 15 layer presets (triode, pentode, single-ended,
    push-pull, differential pair, high-feedback solid state, output
    transformer, four tapes) and 9 whole-system presets (single-ended
    triode amp, push-pull amps, tube preamp into a solid-state power amp,
    mastered on tape then played on tubes, and more). Everything stays
    editable.
  - **Graphs and readouts**: transfer curve, waveforms, distortion spectrum
    with a line per layer, THD and each order against level and against
    frequency, sag and bias over a test signal, THD, THD+N, H2 to H15 and
    the GedLee metric. Orders that fold back above half the output rate are
    measured, shown as aliasing and left out of THD.
  - **Live view**: what the stage adds to the music playing now: a
    spectrum of the added distortion, per-order and even/odd split, the
    added level and the sag over the last minutes, and markers that show
    where the music sits on each test-signal graph. A stage's distortion on
    music is usually not its full-scale 1 kHz THD figure.
- **Upsampling**:
  - Long filters run on **non-uniform partitioned convolution**: 8M taps
    at ×16 from 44.1 kHz went from about 110 % to about 6 % of a core on
    the test machine, and the 44.1 kHz family now costs about what 48 kHz
    does.
  - **Passband end in Hz**: a Custom design can end its passband at a
    frequency (for example 20 kHz at every source rate) instead of a
    fraction of Nyquist. The Recommended filter is pinned at 20 kHz.
  - **New designs**: the DPSS window, equiripple and least-squares optimal
    designs, and an apodizing preset (`craven_apod`).
  - **NOS**: a zero-order-hold (sample and hold) preset at integer ratios.
  - **Faster builds**: long Kaiser and DPSS kernels build and check several
    times faster (an 8M-tap check at ×16: about 20 s → 6–8 s), long builds
    show a notice instead of timing out, and edits made during a build are
    kept.
  - **Fallbacks per rate**: a design that is too heavy, or does not build,
    at one source rate plays there as a lighter filter (Recommended first),
    while every rate where it fits plays it. Refusals say why in plain
    words and offer a checked one-click fix.
- **Blind tests**: ABX, blind A/B ("which is B?") and preference tests in
  the A/B view. Trials (fixed before the start), feedback at the end or
  after each trial (practice), keyboard answers, a binomial p-value and 95 % interval,
  and a SHA-256 commitment revealed at the end so a run can be checked;
  the export holds the whole run. Live readouts that could give the answer
  away are hidden during a run.
- **A/B**: a Custom side B combines several changes at once (stages,
  filter, NOS as "upsampling off"), and custom Bs can be saved. A Custom
  filter design can be pinned as side B. The page has a compact switcher,
  one side B editor and two columns.
- **Stereo image**: the crossfeed page is now Stereo image, with a width
  control (side gain), including a shape that leaves the bass alone.
- **FIR matrix convolution**: a convolution can be a matrix of filters
  (each output the sum of every input through its own filter), for
  crossovers and multi-way correction. Set in the config or the CLI; the
  app shows matrix items read-only.
- **Presets per page**: each page has its own preset menu (with "New
  (blank)"), global presets can save or load only some parts, and an
  AutoEQ/APO import can bring in only the EQ.
- **PEQ**: Bass and Treble sliders (two fixed shelves) on the PEQ page.
- **AppImage**: one file with the app, the engine and `avdsp`, for any
  recent x86_64 distribution, without root (WebKitGTK 4.1 comes from the
  distribution). Its first run offers **Set up and start**, which installs
  for your user under `~/.local` with the engine's user service and a menu
  entry. Opening a newer AppImage updates that install, restarts the engine
  and relaunches a running app; `--uninstall` removes it (`--purge` also
  the settings). With a system package installed, the package wins.

### Also new

- App: after a package upgrade the app relaunches itself into the new
  version (it waits while its window has the focus). No need to quit the
  tray process by hand.
- Convolution: the page plots the convolution's frequency response and
  shows its own latency. A boost cap (12 dB by default, 0 to 24), and
  warnings for gain below a subsonic limit (20 Hz by default) and for a
  risk of clipping.
- Multiple DACs: identical DACs are told apart by USB serial number, or by
  USB port when they have none, and outputs follow their DAC across
  replugs and reboots (if two identical DACs without serials both moved,
  the app asks which is which). Multichannel devices: the left/right pair
  can be any channel pair. Followers can follow the main volume (relative
  level, mute and balance), run on a 5 ms period, start aligned within the
  first second after a pause, restart or fresh start, and their alignment
  shrinks to what they need while the music is quiet. Alignment steps
  land at every DAC at once.
- The main output's per-channel stages run on one thread per channel (on
  by default), so a heavy chain spreads over cores.
- Live spectra start at 10 Hz; the PEQ spectrum runs each tap to its own
  Nyquist (at most 100 kHz).
- EQ: a new band goes in the widest free gap; the band popup opens the band
  drawn on top.
- Sliders no longer jump back while a slow edit (such as a convolution
  gain) is applied.
- Hardware volume, tested on real mixers: writes round down to a card
  step, a mute step is not taken as the hardware floor, and switching to
  software volume sets the DAC mixer to 0 dB (`--hardware-db none` keeps
  the old level).
- `avdsp ctl status` counts the EQ bands switched on.
- Room calibration bundles (made by a measurement tool) can be loaded on
  the Convolution page, with a level per part. The built-in measurement
  comes in 0.12.

### Changes and fixes

- **Every stage plays at its natural gain.** Turning a stage on no longer
  turns the volume down to stay below full scale; the limiter and the
  output headroom handle peaks. The crossfeed level setting (`matched`,
  `peak_safe`) and the harmonics make-up routing are gone.
- The Light skin is neutral white instead of warm paper, matching the
  website. System now follows Graphite in dark mode (was Midnight).
- The interface font is now Geist.
- Fix: a convolution IR used at a rate other than its file's played at the
  wrong level (scaled by the rate ratio: a 48 kHz IR at 96 kHz was 6 dB
  too loud). It now keeps its gain at every rate.
- Fix: when a stream ends, the chain's tail (a long filter or room IR)
  plays out under a short fade instead of being cut, and volume changes
  apply during it.
- Fix: editing EQ with a convolution loaded no longer glitches; the new EQ
  takes over in place with a bounded fade.
- Fix: the A/B pickers, A/B under the overload fallback (it now reports
  A/B off), and the volume mode switch.
- Slow read-only calls (design checks, plots) no longer hold up the
  engine's other answers.

### Upgrading from 0.10.x

- `avdsp upgrade` installs 0.11.0; the app relaunches itself afterwards.
- Settings carry over. A 0.10 harmonics setting becomes one harmonic layer
  with the same levels, the old crossfeed level is dropped, and the file
  is written back once (the engine log says what changed).
- Because stages no longer cut the level for safety, a chain with
  harmonics or crossfeed on can play slightly louder than in 0.10. The
  limiter and output headroom keep it below full scale.
- A convolution IR whose file rate differs from the playback rate now
  plays at its true gain, which can be quieter (or louder) than before.

## 0.10.1

- Engine: a DAC that is listed but not ready yet when the engine starts
  (at boot, a USB DAC can show up before it accepts connections) no longer
  stops the engine. It starts without the DAC, says why, and retries until
  the DAC opens. Before, the service failed, Audivane's outputs never
  appeared and the desktop could switch to another device until the engine
  was restarted by hand.
- Engine, App: the "Engine accepts" rate chips on the Device page follow the
  DAC in use. A rate it cannot play with the current settings stays allowed
  but is drawn inactive instead of lit, and every chip can be switched back
  on (only the last allowed rate is locked). Before, after a move to a DAC
  with fewer rates, the higher rates stayed lit and could not be re-enabled
  once switched off.
- Engine, App: the Upsampling preview shows what the DAC really gets at each
  source rate. A rate the DAC cannot take at the chosen setting is marked:
  PipeWire converts it first, so the page says so instead of plotting a
  filter that would not run, and a source rate that lands at 1:1 says
  upsampling does nothing there. When "Best for DAC" would do better, the
  page offers it in one click. The cost table follows the same rates.
- App: the PEQ filter-type buttons no longer look as if two were selected
  after clicking around (the keyboard focus ring is drawn inside the
  button).

## 0.10.0

### Highlights

- **Upsampling filters**: 66 presets in families (Gaussian, flat-top,
  Chebyshev, Kaiser, half-band, Lanczos, Nuttall, Hann, short leaky,
  cascades, short interpolators, block FFT), a Recommended filter, and a
  Custom editor over the whole filter design (window, length, cutoff or
  band, linear, minimum or intermediate phase), with live plots and a cost
  table.
- **Any output rate**: fractional ratios (44.1 → 48 kHz) and decimation
  (192 → 48 kHz) with the same filters, integer ratios up to ×64 and output
  rates up to 3.072 MHz, and automatic filter lengths measured against an
  error budget or the output bit depth.
- **New stages**: DC blocker, tilt EQ (bass, treble or both), headphone
  crossfeed, harmonics, tempo-preserving pitch shift and varispeed, and a
  true-peak limiter with automatic headroom.
- **Output**: nine new dither and noise-shaping modes, and one fixed output
  headroom (3 dB by default) against inter-sample overs.
- **A/B compare**: side B as a change to any stage or the filter, quick
  compare from every stage page, level matching that never boosts (analytic
  or measured on the track), and output compare with two quantizers.
- **Also play on**: up to three more DACs play the same music, drift
  tracked and aligned to the main output.
- **Volume**: software, hardware or hybrid volume, a hard ceiling, a guard
  against sudden jumps from apps or the desktop, per-app volume, and the
  desktop's slider driving the engine.
- **Desktop app**: tray volume popup, volume keys with an on-screen display,
  start at login hidden in the tray, and a much lighter idle footprint.
- **Robustness**: a chain that runs over real time falls back to a lighter
  one step by step instead of crackling; an unplugged DAC leaves the music
  where it was.

### Upgrading from 0.9.x

- `avdsp upgrade` installs 0.10.0 like any update.
- Settings carry over (EQ, convolution, devices, presets, routing). The old
  upsampler fields are not read: if upsampling was on, it keeps its rate and
  runs the Recommended filter; pick a preset or a Custom design to change
  it. An A/B setup from 0.9.x is dropped (the engine log says so).
- Removing the package now stops the engine and deletes every user's
  Audivane DSP settings.

## 0.9.4

- Fix: the engine no longer fails to start when its output device is
  missing (DAC unplugged, or the card renumbered after a reboot). It starts,
  answers the app, says which device is missing, and switches to the real
  engine as soon as the device appears or another output is picked. The app
  shows this in a banner with a "Choose output" button. Before, systemd
  restarted the failing service until it gave up and the app only said the
  engine was not answering.
- Fix: unplugging the DAC while it plays no longer leaves the engine
  stuck. Before, its audio thread stopped for good: picking another output
  opened the device but played nothing, and "Release DAC" timed out. Now
  the engine restarts, waits for the DAC (or plays the output you pick), and
  takes the DAC back when it is plugged in again.
- Fix: devices are saved by card id (`hw:CARD=<id>,DEV=<n>`) instead of the
  card number, which changes with boot order. A numeric device in an existing
  config is converted at start-up while the device is present.
- Fix: in system-wide routing, unplugging the DAC no longer leaves the
  session on a silent `auto_null` sink: Audivane hands the default back while
  its sink is gone, and takes it again when the DAC returns.
- The Device and Output views (and `avdsp ctl status`) show how many bits
  the DAC really converts in the format in use, e.g. "S32 · 24-bit" for a
  laptop's built-in codec, and the Output view suggests the matching dither
  target with a one-click button. HD-Audio codecs are read from their own
  report, since recent kernels claim all 32 bits for them.
- When the engine does not start at all, the app shows the engine's own
  error instead of pointing to `journalctl`, and "Start engine" also clears
  systemd's restart limit.
- `avdsp ctl status` says `passthrough: bit-perfect` / `not bit-perfect` /
  `nothing is playing` instead of `intact` / `broken`, with a hint for
  volume. Volume percentages (CLI and app) use the cubic scale of desktop
  volume sliders.

## 0.9.3

- Fix: the status bar now uses the live engine input rate for `IN`, so the
  displayed input rate × upsampling ratio matches the DAC output rate.
  Previously it used the first connected app’s rate, which could show
  `48k → ×4 → 384k` while a 96 kHz track was playing alongside a 48 kHz
  browser stream. Audio processing was unaffected.

## 0.9.2

- `avdsp upgrade`: updates a packaged install in place. It reads the latest
  release from GitHub, shows "installed X → latest Y" and the release notes,
  asks, downloads the package for your distribution plus `SHA256SUMS`, checks
  the SHA-256, installs the local file with `sudo pacman -U` / `apt install` /
  `dnf install`, restarts the engine if it was running and confirms it runs
  the new version. `--check` only reports (exit 10 when an update exists),
  `--yes` skips the question, `--version <tag>` installs a given release
  (reinstall or downgrade). It refuses to run as root and does not touch a
  source build.
- Fix: upgrading the package left the old engine running until the next
  login or a manual restart. On upgrade (not on first install) the package
  now reloads every running systemd user manager and restarts
  `audivane-dsp.service` where it was running, and says for which users;
  without systemd (containers) it only prints the note. Arch packages now
  print a note on upgrade at all.
- App: when the engine runs a newer version than the app (the app was open
  during an upgrade), a banner says "Audivane DSP was updated to X. Restart
  the app to finish." with a **Restart** button that relaunches the app. When
  the engine is the older one, the banner offers **Restart engine** instead.
- Fix: starting `audivane-dsp` by hand while the service already runs failed
  with "device reservation denied for card N: current owner refused release".
  It now stops before touching the device: "Audivane DSP is already running
  (systemctl --user status audivane-dsp)."
- App, Device page: the sample rates are now buttons for all ten engine
  rates (44.1k to 768k). Click one to allow or block it; 352.8k and up stay
  off by default and can be turned on (e.g. so DXD reaches the DAC without
  resampling; upsampling then uses a smaller ratio). A dot marks the default
  rate; right-click (or Shift+F10) a rate for "Use as default". Blocking the
  default moves it to the nearest allowed rate of the same family, the last
  allowed rate cannot be blocked, rates the device cannot play are greyed
  ("Not supported by this device"), and the rate playing now is outlined.
- Engine: a config whose `default_rate` is not among `allowed_rates` is
  corrected (nearest allowed rate, same family first) instead of rejected,
  and the list is kept sorted. New `avdsp ctl rates [--enable HZ…]
  [--disable HZ…] [--default HZ]`.
- App, Upsampling page: the source-rate tabs are labelled "Preview at" (only
  a view, nothing changes in the engine) and list the rates the engine
  actually runs at on this device, so enabled high rates appear and blocked
  ones disappear. Previewing another rate than the one playing shows
  "Playing: 48k", which switches back to following playback.
- App: the Kaiser β presets say what they are: "β 10 · Steep", "β 14 ·
  Standard", "β 17 · Deep", "β 20 · Deeper", "β 24 · Deepest" (were
  Steeper/Standard/Deeper/Deepest/Extreme), with a one-line hint on the trade
  between transition steepness and stopband depth.

## 0.9.1

- Fix: on a fresh install the engine could not save its settings
  ("Read-only file system") because the service sandbox did not make the
  not-yet-existing `~/.config/audivane-dsp` writable.
- Arch install instructions download the package first; `pacman -U <url>`
  demands a `.sig`, which the release does not ship.
- Fix: devices that only play some rates (e.g. a 48 kHz-only USB speaker)
  failed to open with "no supported sample format found". The engine now
  probes what the device accepts (rates × formats, significant bits) when it
  opens it, offers PipeWire only the rates the device can play (so 44.1 kHz
  apps are resampled into a 48 kHz graph), and falls back to a smaller
  upsampling ratio, never to a device rate that does not match the graph.
  ALSA errors now say which parameter the device rejected and what it
  supports.
- Fix: dither targeted "Dither to" even when the device only took a narrower
  format, so an S16 device got 24-bit dither truncated to 16 bits. Dither is
  now capped at the negotiated format (S16 → 16 bits).
- Fix: on a device that fell back to a smaller upsampling ratio, every
  config change (e.g. a new filter length) reopened the device.
- Status reports the device's capabilities, the effective sample rates and
  default rate, and the effective dither depth (`avdsp ctl status` shows
  them).
- App: DAC formats the device never takes are greyed out, and "In use"
  explains a fallback (e.g. "S32 not available at 192 kHz"); "Dither to"
  says when it is capped by the DAC format; the Device page lists the sample
  rates and which ones are resampled; the Upsampling page says when the device
  forced a smaller ratio and no longer flashes to 44.1 kHz while the device
  reopens.
- Fix: at an 88.2, 176.4 or 352.8 kHz graph (an 88.2 kHz file, or a device
  that only plays 88.2 kHz) almost half of the output was silence while
  status said "playing, 0 xruns". The engine sized the DAC period from a
  linearly scaled quantum (1881 frames at 88.2 kHz) while PipeWire ran a
  power-of-two one (1024), and fired the extra graph cycle back to back,
  faster than the player could deliver. The period now matches the quantum
  PipeWire runs at every rate, and when the two still differ (a forced or
  lower-latency quantum) the extra cycles are spread out and buffered, never
  zero-filled. Present since 0.9.0, on any device.
- Fix: on a device that only plays some rates upsampled (e.g. a 96 kHz-only
  DAC whose 48 kHz graph the DSP sink plays x2), a 48 kHz app on Audivane
  Direct failed to open the device and left the engine in Error, even after
  the app went back to Audivane DSP. Direct never upsamples, so it now runs
  the graph at a rate the device plays natively and PipeWire resamples the
  app (status and the app say it is not bit-perfect); with no native rate at
  all Direct reports a clear error. A failed open now retries as soon as the
  route or rate changes, so going back to a playable path recovers.
- Fix: with several playable rates, the sinks' EnumFormat carried no rate at
  all; it now lists them (default first), also after a device switch.
- Fix: an unusable device blamed the sample rates and said it supported "no
  usable rate; no usable format". Errors now name the real problem with what
  the device does take: "needs 2 channels; device supports 1", or "supports
  32000 Hz only, which the engine doesn't run at".
- Fix: after switching to a device that could not be used, status still
  showed the previous device's capabilities, rates, format and dither depth.
  It now shows the new device's capabilities and no negotiated format, dither
  depth or effective rates while the output is closed.
- App: filter lengths 32k, 128k and 512k, and a Kaiser β 24 ("Extreme",
  linear phase only) preset.
- Routing: "System default" is gone from system-wide routing, where it only
  sent the stream back to Audivane DSP. In per-app routing it is now
  "Not through Audivane (<your normal output>)".

## 0.9.0

First public release of Audivane DSP (beta).

- System-wide processing engine for PipeWire: opens the DAC directly over ALSA,
  drives the PipeWire graph from the DAC's clock and processes in 64-bit float.
- Two outputs: *Audivane DSP* (processed) and *Audivane Direct* (bit-perfect).
- Parametric EQ with L+R, L and R sections, AutoEQ / Equalizer APO import and
  target overlays; convolution with WAV impulse responses; upsampling up to
  768 kHz with 16k–4M tap filters, linear or minimum phase.
- Follows the source sample rate. When apps play at different rates, the
  engine keeps the current rate (configurable: highest rate or the default
  rate), with a short dwell between switches.
- TPDF or noise-shaped dither; hardware or digital volume and balance.
- A/B comparison with A-weighted level matching.
- System-wide or per-app routing, live stream list, meters and spectrum.
- Desktop app (Tauri) with tray, presets and Midnight, Graphite and Light
  themes; `avdsp` CLI for control and offline processing.
- Packages for Arch, Ubuntu 24.04+ / Debian 13+ and Fedora 40+.

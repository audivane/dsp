# Changelog

## 0.15.0

### Highlights

- **Browser Stems:** Mix six stems before Codec in the local player.
  Small, Medium and Quality download on demand. Use Export only to process
  a whole track offline and save a dry stem or the processed mix as WAV.
- **Audivane Stems 1.0 (bundled):** live 4-stem and 6-stem separation (drums,
  bass, vocals, other, plus guitar and piano) running locally on CPU before all
  other stages, with per-stem gain, mute, solo, 4-band EQ, stereo width, pan,
  crossfeed, peak compression, and a separate residual control. Packages bundle
  **Small**, **Medium** (128-frame alignment, 2.9 ms at 44.1 kHz), and
  **Quality** (7 future hops, 1,024-frame alignment, 23.2 ms). Also imports a
  single native tier folder (`model.json`, `weights.bin`, `SHA256SUMS`) or an
  ONNX model folder through the existing importer (`Import folder…`, `avdsp ctl
  stems import`, or the web UI).
- **Audivane Labs 0.2.0 integration (Linux preview):** desktop app launch and
  shared library discovery for **Roomcal** and **Speaker Lab**.
  - **Virtual speaker:** load fitted Speaker Lab models for live 48 kHz stereo
    playback (one main output, no followers, measured binaural off) with Drive,
    Trim, driver level controls, an in-memory magnitude, phase, and `L - R`
    phase response plot, and live A/B comparison. Render full-track coupled
    physical speaker designs at 192 or 384 kHz under **Virtual speaker → File
    preprocessing** (desktop and browser).
  - **Roomcal:** models that include neutral Roomcal correction check against
    separate room calibration to prevent double correction, and measured ear
    responses saved from Roomcal appear directly in **Stereo image →
    Binaural**.
- **Desktop Files and offline export:** open local tracks (up to 2 hours, 8 to
  192 kHz) in **Files** to stream, seek, and loop, or export whole tracks
  through Chain A as 32-bit float WAV, 24-bit WAV, or 24-bit FLAC with optional
  TPDF dither, trim (0 to −60 dB), tail retention, and **Original**, **DSP
  chain**, or **DSP + destination** modes.
- **Live Codec (`Stages → Codec`) and passage ABX:** live 48 kHz stereo codec
  round trip before Pitch (one main output, no followers) with inline PCM16,
  aptX, aptX HD, SBC, LDAC, Opus, and LC3 on all targets, plus bundled MP2,
  AAC, Ogg Vorbis, and MP3 workers on Linux (no system FFmpeg needed; requires
  a processing block of 2,048 frames or less). Compare two live codecs in **A/B
  compare** with automatic delay alignment, append up to two offline codec
  stages under **Codec → File preprocessing**, or run prepared 0.5 to 30 second
  codec and DSP blind ABX tests under **A/B compare → File passage** with
  saveable recipes and difference auditioning.
- **Visualizer:** dedicated view with **Input**, **Output**, or **Both** FFT
  spectrum (20 Hz to 20 kHz), scrolling spectrogram, fractional-octave
  smoothing, **Peak** hold, **Freeze**, **Reset**, and independent **Settings**
  (attack, release, display range, and spectrogram history). Includes Peak/RMS
  output meters, stereo scope, phase correlation, side energy, and silent
  in-memory Circuit Lab THD, THD+N, and H2 to H9 tone measurements. Hidden
  during blind tests.
- **Playback latency controls:** **Device → Advanced** adds **Main queue**
  depth on Linux (**Standard** 3 periods or **Low latency** 2 periods) beside
  **Processing block**, showing estimated total playback delay and idle queue
  time for each block size and applying both in one reopen.
- **Circuit Lab (formerly Harmonics):** renamed to Circuit Lab and expanded to
  23 stock systems (adding Vintage Class AB, cathodyne push-pull triode,
  dual-mono rectified SET and pentode supplies, and Tube preamp with Vintage
  Class AB) and 11 built-in reference decks. Import SPICE-style decks (`.cir`,
  `.net`, `.sp`) with triode, pentode, BJT, MOSFET, JFET, and output
  transformer models; edit parts live in the schematic editor; fit large
  designs offline with **Quick fit**; or enable opt-in **Expert** sparse
  circuit playback (under **Device → Advanced**) with admission checks and
  sustained-overload suspension.
- **Phone and browser remote control (`audivane-web`):** control Audivane DSP
  from a phone or another computer on your local network via **Device → Phone
  and other computers** (or `avdsp web setup`, `check`, `fix`, and `off`), with
  QR pairing, remote filter, bundle, and stem model uploads, responsive layouts
  down to 480 px, Windows crash recovery via `audivane-dsp-supervisor.exe
  --web`, and owner-only `web-devices.json`.
- **Tunable Cascade upsampling filters:** build custom multi-stage cascades in
  **Upsampling → Custom** with per-stage controls, live plots, and CPU pricing.
- **Pitch and Stereo Image additions:** formant preservation and on-demand
  tuning detection against A = 440 Hz in Pitch (using the pure-Rust Signalsmith
  Stretch port on every target), plus mono bass and a side-channel (`L - R`)
  curve in Stereo Image.
- **Zero-delay limiter bypass:** optionally bypass the final true-peak limiter
  with zero delay, with verified limiter standby after failed overdrive probes.
- **Managed-storage file snapshots:** external IR, binaural/SOFA, and room
  calibration files are copied into managed storage so moving or deleting the
  original files does not break playback.
- **Synchronized extra outputs on Windows (experimental):** run follower DACs
  over WASAPI exclusive mode with physical endpoint binding, clock-drift
  tracking, and live-apply per-app routing.
- **In-page browser engine (WebAssembly):** run the engine in a browser with
  `AudioWorklet` output, `wasm32` SIMD128 hot loops, a local file player (WAV,
  FLAC, AIFF, ALAC, MP3, AAC, Ogg Vorbis, Opus, Matroska/WebM), 32-bit float
  WAV preprocessing up to 256 MiB, and manual loading of native or physical
  virtual speaker exports.

### Performance, Reliability & Changes

- **Faster DSP hot paths:** AVX2 limiter interpolation, FMA table-sinc
  upsampling, AVX2 clip packing, and multi-core stereo rendering for fitted
  power stages, fixed-bias SET, push-pull pentode, and independent stereo A/B
  sides.
- **Automatic worker panic recovery:** panicked processing lanes, stage
  overlap workers, and load-calibration workers rebuild automatically instead
  of leaving playback silent.
- **ALSA reopen resilience:** transient ALSA open errors (such as a sleeping
  USB DAC returning `EPIPE`) retry on a fresh handle with backoff instead of
  sticking in an error state.
- **A/B, codec, and calibration stability:** aligned fractional A/B codec
  delays on the input grid, guarded single-chain transitions, preserved matched
  levels during overload fallbacks, kept calibration notes and warnings visible
  after edits, paced Visualizer repaints cleanly, and prevented RPC clients
  from resending partly written calls.
- **Circuit Lab editing and calibration:** separated drive from output
  compensation on loaded stereo chains, retired the separate Harmonics Listen
  overlay, preserved listener loads across custom amp edits and stock headphone
  presets, and kept Edit panel writes bound to their active system and device.
- **Removed:** retired standalone DC blocking across the engine, UI, and
  control plane.
- **Platform notes:** bundled live/offline codec tools (MP2, AAC, Vorbis, MP3,
  and embedded FFmpeg/ffprobe/LDAC helper), Main queue depth, hardware mixer
  sliders, and the Audivane Labs 0.2.0 preview are Linux-only. Windows uses the
  7 inline live codecs and local FFmpeg on `PATH` for desktop file codec tools.

## 0.14.0

Includes 378 commits in the private development repository since 0.13.0.

### Highlights

- **Experimental Windows 11 x64 build:** one installer sets up the engine,
  desktop app and `avdsp`. The engine plays to your DAC in WASAPI exclusive
  mode, and compatible 64-bit players can choose `Audivane DSP` or
  `Audivane Direct` as their output even without the virtual audio driver.
  Optional system-wide virtual outputs and per-app routing require Windows
  Test Mode in this build.
- **Harmonics Listen** lets you audition a Harmonics setup with temporary
  control offsets, visual markers, and non-blocking placement warnings.
- **Per-output EQ editing** in the desktop app, with clearer separation between
  following Main EQ and editing Main directly, a labeled Main EQ power toggle,
  and separate EQ curves shown against the Main spectrum.
- **Inspect Main and A/B EQ without switching playback**, with no layout jump
  when switching which side you view.
- **Preset load preview** shows which stages, page edits, and inherited EQ
  settings a global preset will change before you apply it.
- **Controls stay responsive during rebuilds:** preset loads, resets, A/B
  rebuilds, upsampling filter edits, and full configuration changes run in the
  background so volume, balance, mute, and A/B switching stay live. Changes to
  levels carry over, and each extra DAC keeps its own controls.
- **Harmonics distortion noise floor:** draws an analyzer-style noise floor
  band, including the playing track's dithered floor when its bit depth is
  known. Readouts and sweeps keep showing the previous result while updating
  instead of going blank.
- **App zoom and fine wheel controls:** zoom with `Ctrl+=`, `Ctrl+-`, `Ctrl+0`,
  or `Ctrl+wheel` (80 to 150%, saved across restarts and under Device >
  Window). `Shift+wheel` makes fine adjustments on sliders and number fields,
  Linux moves one step per wheel notch, and the Harmonics signal path, top bar,
  and harmonic sign controls now fit small windows.
- **Maximum extra outputs (Linux):** set how many extra DACs can run alongside
  your main DAC in Device > Advanced or with `avdsp ctl follower limit N`
  (default 3). Lowering the limit parks extra DACs with their settings saved,
  discards pending level edits, and returns them muted when space opens up. The UI also shows which devices
  follow Main mute, explains why an output is silent, and updates CPU advice
  as settings change.
- **Keep DACs awake (Linux):** sends digital silence to the main DAC and extra
  DACs between tracks so they do not sleep or click on start.

### Performance

- **Harmonics uses 30 to 50% less CPU**, especially at high sample rates and in
  presets with a shared power supply. Sound is unchanged.
- **Multi-core circuit simulation:** cathode-bias single-ended and push-pull
  tube amps now run the right channel on a second CPU core, finishing each
  audio block up to ~40% faster (sound unchanged). These amps and the Class AB
  amp use the second core even when EQ, room correction, and upsampling are
  off.
- **AVX2 circuit speedup:** the Class AB amp and the tube preamp with
  solid-state power amp use about a third less CPU on AVX2 processors. Sound is
  unchanged.
- **Lower convolution CPU:** measured crossfeed and room correction with
  cross-channel filters spend about half as much CPU on convolution in stereo,
  and about a third as much with four channels.
- **Faster upsampling filter builds:** long filters and minimum- or
  intermediate-phase filters build and plot faster, a filter you just previewed
  applies without rebuilding, and overlapping filter builds share work.
- **Lower-latency room calibration:** strips shared leading silence from
  impulse responses on load and uses a fixed 128-frame convolution block.
  Playback admission keeps 5% CPU headroom and budgets peak convolution and
  state-transfer work together.
- **Lighter UI rendering:** live plots and meters draw at 30 fps with cached EQ
  grids and curves, and Harmonics analysis reuses unchanged sweep grids between
  slider edits.

### Playback, Harmonics & Room Calibration

- Harmonics warns when your setup is likely to exceed your CPU budget (naming
  the heaviest stage) and crossfades settings one at a time if running both
  would overload the CPU. Inactive Match circuits no longer block approximation
  playback.
- Under CPU overload, A/B tries every lighter fallback pair before giving up
  level matching and headroom, keeps fallback levels steady while showing which
  side was reduced, and keeps limiter measurements accurate during A/B matching.
- Room calibration durability: reconnecting a calibrated extra DAC restores its
  identity, following, filters and Follow main volume setting. Reloading a
  bundle works even if two identical DACs swap ALSA names. Replacing a 0.13.0
  bundle keeps each DAC's filters on the right device, and if recovery fails
  it leaves the installed bundle in place and gives a reason. Calibration
  loads between tracks or during DAC switches check the DAC's actual callback
  size, and reloading retries a chain rejected during playback even when the
  file is unchanged.
- Equalizer APO import now accepts per-ear and tone-only files and selects the
  populated EQ section automatically.
- Extra DAC alignment keeps its lower delay after shrinking during silence and
  holds sync across setting edits, device switches, and reconnects.
- Hardware volume checks that the target DAC still matches before changing its
  mixer, marks unassigned outputs unavailable, shows your requested level while
  the mixer catches up, and steps cleanly with arrow keys on coarse mixers.
- **Windows port:** added the player output DLL (`Audivane DSP` and
  `Audivane Direct`) for both the limited and full tiers, virtual outputs that
  hold timing across planned reopens for up to 10 seconds, installer driver
  management that keeps Windows routing and output roles intact across updates
  and reinstalls, local per-machine driver signing, and tier selection in
  setup.

### Fixes & Miscellaneous

- If playback failed to start because a measured crossfeed file was missing, it
  now starts as soon as you turn crossfeed off, pick another file, or restore
  the missing file.
- Linux PipeWire and ALSA fixes: releasing a DAC during reconnect restores its
  original clock settings; stopping playback during a reopen no longer sends
  duplicate resume notices; PipeWire restarts clear stale rate changes cleanly;
  extra DACs retry alternate buffer layouts if ALSA rejects the first one; and
  crossfades finish cleanly even if the old chain stops rendering.
- Harmonics fixes: changing settings after a missed CPU deadline avoids a
  thump; stock systems keep their calibration link across restarts; upgrading
  keeps each extra DAC's own Harmonics setup; picking a stock curve sets input
  gain automatically and cancels cleanly if closed; and added load-dependent
  distortion support for the fixed-bias single-ended triode approximation (not
  yet enabled on the stock preset).
- UI fixes: dropdown menus use opaque theme backgrounds, EQ overlay offsets
  stay legible and save `Shift+wheel` edits in 0.1 dB steps, and Varispeed's
  Reset to 1× button stays steady while the applied speed catches up.
- CLI and diagnostics: `avdsp` measurement playback adds `--expect-output-pair`
  to verify physical outputs before starting, exits cleanly when piped to
  commands like `head`, ignores empty socket environment overrides, and checks
  later filter sidelobes accurately when locating stopband start.
- Pre-0.12 Harmonics settings and presets are skipped with a warning instead of
  converted (preset files stay untouched on disk), and retired crossfeed level
  settings are dropped with a warning.

## 0.13.0

Includes 122 commits in the private development repository since 0.12.0.

- The Audivane wave is now the app's mark everywhere: the top bar, the engine
  setup screen, the window and tray icon and the desktop icon, the same mark
  as ABX and audivane.app. The top bar shows "Audivane DSP" in Newsreader
  beside it.
- The Graphite skin is retired. If you used it, the app switches to Dark on
  first start and saves that choice.
- Midnight is renamed Dark and uses the audivane.app dark palette (the site's
  ground, dot grid, see-through tinted cards, paper text and cobalt accent).
  It is the default skin, and a saved Midnight choice opens as Dark. Light now
  matches the site's cool light mode with the same see-through cards. System
  follows the desktop theme using Dark or Light.
- Device > Volume has a hardware volume slider for each sound card the main
  output or a follower plays on. It sets the card's own mixer level in the
  card's steps. If the card has no usable control, the slider is disabled and
  shows why. `avdsp ctl hw-volume` shows or sets the same levels.
- Audivane DSP survives a PipeWire restart. Both PipeWire connections
  reconnect without restarting the engine, and the DAC stays stopped while
  PipeWire is down. The status bar and `avdsp ctl status` show "Waiting for
  PipeWire" until playback can resume.
- Unused input pots on Harmonics preamps and power amps no longer draw a short
  wire inside the slot border.
- Updated stock Harmonics Approximations for the Class AB solid-state power
  amp, all four single-ended triode amps, both push-pull tube power amps, both
  push-pull triode amps, the tube preamp with solid-state power amp, and
  "Mastered on tape, played on tubes". The mismatched push-pull triode's
  Approximation is now within 0.02 dB of bypass on low-level signals.
- Circuit-fitted Harmonics Approximations now include an input high-pass
  matching their circuit's sub-bass roll-off, reducing DC drift. Transformer
  output networks block DC, and the peak-bound calculation accounts for the
  added filter.
- Unfitted single-curve Approximations now clip when driven past the curve's
  edge (such as the stock Class D amp at Gain +3 and +6 dB) instead of becoming
  cleaner. Picking a stock curve in the device editor sets its input gain so a
  full-scale signal reaches the curve's edge at Gain 0, without changing the
  circuit's input gain or saved stock-system calibration.
- Followers can offload stereo DSP to a dedicated real-time worker thread when
  a CPU core is free. CPU checks still assume single-thread execution and use
  only the rates and formats each follower DAC can open.
- Followers retry other rates after a filter is refused and re-read the DAC's
  capabilities after a failed open. Reloading room calibration that only
  affects followers no longer interrupts the main output.
- When a filter edit cannot be applied in place, the main output (and followers
  for compatible edits) can prepare the replacement fractional filter in the
  background before switching. Above 90% estimated audio load, the engine fades
  out before building the new chain.
- Fractional playback can pair a long FFT filter with a short rational
  resampler stage, letting longer saved filters play across sample-rate
  families and enabling fractional PCM output up to 3.072 MHz (44.1 kHz to
  1.536 or 3.072 MHz, and 88.2 kHz to 3.072 MHz), including with A/B and a
  follower. The signal path shows the intermediate rate, and the design check
  and live status report the extra delay.
- Measurement clients can reserve, inspect, stop or revoke runs by ID (or by
  client label and nonce if a reservation reply is lost), check whether a
  stopped run has drained, require a specific main output or calibration
  revision, and set a digital output ceiling during bypass or active
  measurements.
- Work on a Windows port has started in source, including WASAPI exclusive
  output, a tray app, a virtual audio driver and an unsigned installer build;
  release packages remain Linux only.

## 0.12.0

Includes 706 commits in the private development repository since 0.11.2.

### Highlights

- **Harmonics signal path.** Build a series path from a virtual DAC through
  recording, amplifier and load slots, starting from one of 18 stock systems
  (up from 9) or from Blank. Each device drives the input impedance of the
  next, into one of nine built-in loads, a flat resistor, or an imported REW,
  ZMA or CSV impedance curve.
- **Circuit and Approximation modes.** Run double-precision nodal circuit
  solvers for tube, MOSFET and class AB feedback amps with editable parts, or
  switch to a lighter fitted Approximation. Devices can hold both models and
  refit the Approximation in the background after circuit or load edits.
- **Volume inside Harmonics.** Place the software volume knob at the virtual
  DAC, at a passive pot, at an amp's input pot or after the path so turning it
  up drives subsequent devices harder. Tape in the Recording slot runs at the
  recording's level, the amp gain switch adds 0, +3 or +6 dB, the volume slider
  marks where a full-scale signal clips the amp, and optional amp protection
  limits peaks before the amp.
- **Harmonics Analysis.** Live analysis shows input level, the nonlinear
  residual with the small-signal linear response removed, and history traces.
  Test signals report loaded response, impedance, harmonic spectrum and sweeps
  by frequency and level, counting aliasing separately from harmonic
  distortion.
- **Measured headphone crossfeed.** Load speaker-to-ear responses from a SOFA
  file (with selectable speaker angles) or a HeSuVi or Impulcifer WAV in Stereo
  image, with separate left and right ear trims.
- **Class AB clipping accuracy and load shedding.** The class AB circuit
  receives 1.5× more solver work per block, bringing H4 at the clip point down
  by about 16 dB. Each stereo channel solves on its own CPU core so clipping
  one channel does not slow the other. If an output falls behind, it steps back
  to the lower work limit and displays "Class AB solver work reduced", stepping
  back up after 3 seconds without overruns (or longer on repeated falls).
  Offline renders, analysis, A/B and fitting always use the higher limit.

### Harmonics in detail

Devices connect at line or speaker jacks, and a load box brings a speaker
output back to line level.

- **Circuit models.** A double-precision nodal solver runs each circuit at its
  configured solver rate with polyphase resampling around it. Supported
  topologies are:
  - single-ended triode (fixed or cathode bias, solid-state or tube rectifier
    with CLC supply, or direct coupling);
  - push-pull triode (matched or mismatched tubes);
  - push-pull pentode (solid-state or tube rectifier);
  - tube line stage with optional cathode follower (also used for the OTL
    headphone amp and tube output stage);
  - zero-feedback class A MOSFET follower;
  - class AB solid-state power amp with a bipolar output stage inside a global
    feedback loop, modelling high injection, junction charge and storage time
    for rail-clipping recovery.
- **Supplies, transformers and tube swaps.** Rectifiers, reservoir capacitors
  and chokes produce supply sag with the music, shared across devices on the
  same chassis. Output transformers saturate toward the bass. Swapping between
  high-mu, medium-mu and low-mu power triodes sets an operating point checked
  against plate voltage and dissipation limits. Optional parts such as cathode
  bypass capacitors, followers, pot values and tapers edit live during
  playback.
- **Solver rates and CPU.** Rates include Low, Standard, High, Highest and
  Match output, plus Auto (starting at Standard and stepping down on eligible
  circuits under sustained load, respecting each circuit's minimum).
  Independent circuit paths solve in parallel on worker threads, a per-block
  work cap prevents heavy clipping from stalling playback, and each circuit
  tracks clipped and fallback samples.
- **Approximations and fitting.** The 0.11 layers (signed H2 to H9 curves,
  frequency shaping, supply sag, bias shift, transformer or tape core) join a
  new loaded output network to form the Approximation model. Stock systems ship
  with music-fitted Approximations, and saved copies of stock systems can be
  reset to stock defaults. Editing a circuit or load allows re-fitting from
  test tones in the background, reporting agreement with the circuit across
  volume levels.

### Changed

- **Software-only master volume.** The engine leaves the DAC hardware mixer and
  playback switch untouched. Previous volume modes migrate to a software level
  and ceiling matching the prior listening level; if the hardware mixer was
  already attenuated, playback may be lower after upgrading.
- **Peak protection.** The final true-peak limiter always runs during DSP
  playback. Previous Limiter Off settings migrate to Limit, the amp-specific
  final-limiter bypass is removed, and fixed output headroom is replaced by
  Auto headroom (one learned cut per output, retained across edits and A/B
  switches, covered by digital volume placed ahead of the virtual DAC).
- **A/B levels.** Auto headroom shares the learned cut across both A/B sides.
  Level matching still attenuates the louder side; when a side's volume sits
  inside a Harmonics path, the match applies at that knob and changes drive.
  Track-based level measurement does not lock while the final limiter reduces
  gain.
- **Saved Harmonics configs.** Previous configurations and presets migrate to
  device paths where possible. Parallel layers convert to series, Drive follows
  volume and the standalone Volume device map to volume knob placement, Cap
  volume becomes amp protection limiting, and solver tiers below a circuit's
  minimum become Auto.
- **Loads and stock order.** Switching systems preserves the last load for that
  jack level except on full systems that define their own load. The engine
  measures the new load's small-signal gain in the background and ramps the
  correction in during playback. Stock systems are ordered from class A and
  class AB solid-state amps through single-ended, push-pull, mixed tube and
  headphone amps to class D and tape.

### Fixed

- The systemd service can now save its failsafe mute record and follower clock
  state in its state directory.
- The rate picker accounts for active followers and recognises alternate ALSA
  names for the same device. A failed follower open retains its last capability
  probe, and followers muted by room calibration no longer restrict listed
  rates.
- Compatible stereo-width edits during measured crossfeed preserve convolution
  history instead of resetting the filter state.

### Known limitations

- Harmonics plays one series path per output, from one source to one load.
- Circuit models use more CPU than Approximations. The class AB circuit
  requires at least the Standard solver and two fast CPU cores; at 128-frame
  buffers, a steady tone at clipping can still overrun on slower CPUs, whereas
  larger buffers prevent it. Heavy clipping can trigger solver fallback, shown
  in the circuit's fallback counter.
- Driven hard into clipping with loud treble, the class AB circuit produces
  less distortion than the hardware circuit because the solver falls back when
  it cannot track long rail-sticking intervals.
- Measured crossfeed does not include headphone compensation; apply headphone
  EQ separately.
- A/B comparison switches the main output only.

### Planned

- **Multi-output Harmonics:** one system spanning multiple DACs with crossovers
  and an amp and load per output for bi-amping or main-plus-subwoofer setups.
- **Expanded music-fitted Approximations:** extend music-trained fits across
  all stock systems with additional model blocks where circuits require them.
- **Additional circuit models:** new amp topologies and circuit solvers for
  devices that currently ship only as Approximations, such as class D and tape.
- **Lower circuit CPU cost:** reduce class AB solver cost at small buffer
  sizes.

## 0.11.2

- **Room calibration toggle.** A loaded room calibration can be toggled off and
  on without unloading it from the Convolution page, the sidebar or
  `avdsp ctl bundle enable off|on` (`bundle_enable` over IPC). When off, main
  speakers play unfiltered and calibrated followers (such as a subwoofer) are
  muted while keeping their filters loaded so they never play full range. Fixed
  the sidebar Convolution button and per-filter toggles when a calibration is
  loaded.
- **Harmonics live view during A/B.** When only one A/B side includes
  Harmonics, the live view continues displaying that side's contribution while
  the other side plays and labels which side is shown.
- **Pitch.** Reset to 0 in the Tuning (Hz) view stays in that view.
- **Output.** Aligned the noise-shaping note and rate warning under the
  controls at all window widths.
- **Stereo image.** Prevented marker labels on the response graph from
  overlapping.

## 0.11.1

- **A/B level matching with Harmonics.** Fixed a 3 dB level-matching error when
  only one A/B side had Harmonics and the two sides used different upsampling
  filters, caused by output headroom counting against the side without
  Harmonics.
- **A/B automatic headroom.** Automatic A/B headroom now only adds headroom
  that side B requires beyond side A's peaks, so turning A/B on no longer
  attenuates side A when side B peaks no higher.
- **Finer volume and balance steps.** Alt with arrow keys or mouse wheel steps
  by 0.01 dB, typed values retain two decimal places in the readout, and the
  volume-key step setting offers 0.1 dB.

## 0.11.0

### Highlights

- **Rebuilt Harmonics stage.** Replaced the single-stage harmonics control with
  a stack of editable layers run in parallel or series:
  - **Harmonic layers:** H2 to H9 with individual level and sign, a switch to
    invert all even orders together, drive and amount controls.
  - **Frequency shaping:** bass or treble rise and shelving with selectable
    slopes and per-order overrides (bass rise defaults to odd orders).
  - **Dynamics:** shared power-supply sag and bias shift with attack, release
    and depth controls.
  - **Transformer and tape layers:** bass-weighted core saturation and tape
    hysteresis with loop width, saturation character and asymmetry, including
    presets fitted to measured tape.
  - **Presets:** 15 layer presets and 9 whole-system presets, all editable.
  - **Graphs and live view:** transfer curve, waveforms, per-layer distortion
    spectrum, sweeps against level and frequency, sag and bias traces, THD,
    THD+N, H2 to H15, the GedLee metric and separate aliasing readouts, plus a
    live music view showing added distortion, order breakdown, history and
    music-level markers on the test-signal graphs (a stage's distortion on
    music is usually not its full-scale 1 kHz THD figure).
- **Upsampling improvements.**
  - Long filters switched to **non-uniform partitioned convolution**, cutting
    8M-tap ×16 CPU load at 44.1 kHz from about 110% to about 6% of a core and
    bringing the 44.1 kHz family in line with 48 kHz.
  - Custom designs can specify **passband end in Hz** (such as 20 kHz across
    every source rate); Recommended pins its passband at 20 kHz.
  - Added the **DPSS window**, **equiripple** and **least-squares** optimal
    designs, the **`craven_apod`** apodizing preset and **NOS** (zero-order
    hold at integer ratios).
  - Sped up long Kaiser and DPSS kernel builds (an 8M-tap check at ×16 dropped
    from about 20 s to between 6 and 8 s), added build progress notices instead
    of timeouts, and preserved edits made during a build.
  - Added **per-rate fallbacks**: designs that fail or exceed CPU limits at one
    source rate fall back to a lighter filter at that rate (Recommended first)
    while running everywhere else, with plain refusal messages and one-click
    fixes.
- **Blind tests.** Added ABX, blind A/B identification and preference tests in
  the A/B view with fixed trial counts, optional per-trial practice feedback,
  keyboard answers, binomial p-value and 95% confidence interval, SHA-256
  commitments, full JSON export, and hidden live readouts during active runs.
- **Custom side B.** Side B can combine multiple stage and filter changes
  (including NOS as upsampling off), save custom B setups and pin a Custom
  filter design, inside a two-column A/B layout.
- **Stereo image.** Renamed Crossfeed to Stereo image and added a stereo width
  (side gain) control, including a high-pass mode that leaves bass untouched.
- **FIR matrix convolution.** Added multi-input, multi-output FIR matrix
  convolution for crossovers and multi-way correction via config and CLI (shown
  read-only in the app).
- **Per-page presets and partial global presets.** Every stage page gained its
  own preset menu with "New (blank)", global presets can save or load selected
  parts, and AutoEQ/APO imports can load EQ alone.
- **PEQ tone controls.** Added fixed Bass and Treble shelf sliders on the PEQ
  page.
- **AppImage.** Shipped a single-file x86-64 AppImage containing the app,
  engine and `avdsp` CLI (using host WebKitGTK 4.1) with per-user setup under
  `~/.local`, automatic updates when opening a newer AppImage, and
  `--uninstall` / `--purge` removal. System packages take precedence when both
  are installed.

### Also new

- The desktop app automatically relaunches into the new binary after a package
  upgrade once its window loses focus.
- The Convolution page plots frequency response, shows latency, enforces a
  configurable boost cap (12 dB default, 0 to 24 dB) and warns on subsonic gain
  (below 20 Hz by default) or clipping risk.
- Multiple identical DACs are distinguished by USB serial number (or USB port
  if absent) so outputs survive replugs and reboots; multichannel devices can
  output on any channel pair. Followers can follow main volume (relative level,
  mute and balance), run on a 5 ms period, align within the first second after
  start or resume, and tighten alignment margins during low-level passages.
- Main-output per-channel stages run on one worker thread per channel by
  default.
- Live spectra extend down to 10 Hz, and the PEQ spectrum extends to each tap's
  Nyquist (up to 100 kHz).
- New EQ bands insert into the widest frequency gap, and clicking overlapping
  bands opens the topmost band.
- Sliders no longer snap back while slow edits (such as convolution gain) are
  in flight.
- Hardware mixer writes round down to card steps, skip mute steps when reading
  the hardware floor, and set the DAC mixer to 0 dB when switching to software
  volume (`--hardware-db none` preserves the prior level).
- `avdsp ctl status` reports the count of enabled EQ bands.
- Convolution can load room calibration bundles with per-part level trims.

### Changes and fixes

- **Natural stage gain.** Stages no longer reduce volume to guarantee headroom;
  peaks are handled by the limiter and output headroom. Removed the crossfeed
  level mode (`matched`, `peak_safe`) and harmonics make-up routing.
- Switched the Light skin to neutral white, made System follow Graphite in dark
  mode, and adopted Geist for interface text.
- Fixed convolution gain scaling when an IR's file sample rate differed from
  the playback rate (for example, a 48 kHz IR at 96 kHz previously played 6 dB
  too loud).
- Playing streams now drain the chain tail under a short fade at EOF instead of
  cutting off abruptly, while continuing to apply volume changes during the
  tail.
- Editing EQ with an active convolution now swaps in place with a bounded fade
  without glitches.
- Fixed A/B pickers, A/B state reporting under overload fallback, and volume
  mode switching.
- Slow read-only IPC calls (design checks and plots) no longer block other
  daemon replies.

### Upgrading from 0.10.x

- Run `avdsp upgrade` to install 0.11.0; the desktop app relaunches
  automatically.
- Existing settings migrate automatically: 0.10 harmonics settings become a
  single harmonic layer, old crossfeed level fields are dropped, and the config
  file is rewritten once with changes logged.
- Chains with Harmonics or Crossfeed may play slightly louder than in 0.10
  because stages no longer apply automatic safety cuts.
- Convolution IRs whose file rate differs from the playback rate now play at
  their true gain, which may be higher or lower than before.

## 0.10.1

- **Missing DAC at startup.** If a listed DAC is not yet ready to open at boot,
  the engine now starts in a waiting state, reports why, and retries until the
  DAC opens instead of letting the service fail.
- **Device rate chips.** The "Engine accepts" rate chips follow the active DAC:
  unsupported rates remain selectable in config but appear inactive, and every
  chip except the last enabled rate can be toggled back on.
- **Accurate Upsampling preview.** The Upsampling preview and cost table now
  mark rates the DAC cannot play under the current target (explaining when
  PipeWire resamples first or when a rate lands at 1:1) and offer a one-click
  switch to "Best for DAC" when applicable.
- **PEQ button focus.** Kept keyboard focus rings inside PEQ filter-type
  buttons so two buttons do not appear selected at once.

## 0.10.0

### Highlights

- **Upsampling filters.** Added 66 filter presets across 12 families (Gaussian,
  flat-top, Chebyshev, Kaiser, half-band, Lanczos, Nuttall, Hann, short leaky,
  cascades, short interpolators and block FFT), a Recommended filter, and a
  Custom filter editor with live plots and per-rate cost tables.
- **Fractional rates and decimation.** Supported fractional conversions (44.1
  to 48 kHz), decimation (192 to 48 kHz), integer ratios up to ×64, output
  rates up to 3.072 MHz, and automatic filter lengths sized to an error budget
  or output bit depth.
- **New DSP stages.** Added DC blocker, tilt EQ, headphone crossfeed,
  harmonics, tempo-preserving pitch shift, varispeed, and a true-peak limiter
  with automatic headroom.
- **Output dither and headroom.** Added nine dither and noise-shaping modes and
  a configurable output headroom cut (3 dB default) for inter-sample peaks.
- **A/B comparison.** Added stage and filter A/B switching, quick compare
  buttons on every stage page, never-boost K-weighted level matching (analytic
  or track-measured), and dual-quantizer output comparison.
- **Follower DACs.** Added "Also play on" support for up to three additional
  DACs with drift tracking and time alignment to the main output.
- **Volume controls.** Added software, hardware and hybrid volume modes, a hard
  volume ceiling, a volume guard against sudden rises, per-app stream volume
  and desktop-slider integration.
- **Desktop app.** Added a tray volume popup, global volume keys with on-screen
  display, start-at-login hidden in tray, and lower idle memory usage.
- **Overload and hot-plug recovery.** Added staged overload fallbacks and
  uninterrupted waiting when a DAC is unplugged.

### Upgrading from 0.9.x

- Run `avdsp upgrade` to install 0.10.0.
- EQ, convolution, device, preset and routing settings carry over. Legacy
  upsampler fields are ignored: enabled upsampling keeps its rate target with
  the Recommended filter, and 0.9.x A/B setups are cleared and logged.
- Uninstalling a distribution package now stops the engine and removes every
  user's Audivane DSP settings.

## 0.9.4

- **Missing DAC at startup.** The engine starts even when its configured DAC is
  unplugged or renumbered, reports the missing device in an app banner with
  "Choose output", and resumes as soon as the device returns or another output
  is selected.
- **Unplug recovery.** Unplugging the DAC during playback now restarts the
  engine into its waiting state instead of stalling the audio thread, and
  restores playback once the DAC reconnects.
- **Stable device IDs.** Saved devices now use ALSA card IDs
  (`hw:CARD=<id>,DEV=<n>`) rather than card numbers, migrating numeric configs
  at startup when the device is present.
- **System-wide unplug fallback.** Unplugging the DAC in system-wide mode hands
  the PipeWire default sink back instead of leaving streams on `auto_null`, and
  reclaims it when the DAC returns.
- **Significant bit depth.** Device, Output and `avdsp ctl status` now report
  effective DAC precision (for example, S32 with 24 significant bits on
  HD-Audio codecs, read from the codec report because recent kernels claim all
  32 bits for them) and offer a one-click dither depth match.
- **Startup errors.** When the engine fails to start, the app displays the
  engine's own error message instead of pointing to `journalctl`, and "Start
  engine" clears systemd's restart limit.
- **Status and cubic volume.** `avdsp ctl status` reports
  `passthrough: bit-perfect`, `not bit-perfect` or `nothing is playing` instead
  of `intact` or `broken`, with a volume hint. Volume percentages in the CLI
  and app match desktop sliders' cubic scale.

## 0.9.3

- Fixed the status bar `IN` rate readout to use the live engine input rate
  rather than the first connected app's rate (which could show
  `48k → ×4 → 384k` while a 96 kHz track played alongside a 48 kHz browser
  stream), so the displayed rate path matches the DAC output rate. Audio
  processing was unaffected.

## 0.9.2

- **`avdsp upgrade`.** Added in-place upgrades for packaged installs: fetches
  the latest GitHub release, prints version and release notes, downloads the
  distribution package and `SHA256SUMS`, verifies the checksum, installs via
  `sudo pacman -U`, `apt install` or `dnf install`, restarts running user
  engines and verifies the new version. Supports `--check` (exit 10 when an
  update is available), `--yes` and `--version <tag>`; refuses to run as root
  or overwrite source builds.
- **Automatic engine restart on package upgrade.** Package upgrades now reload
  running systemd user managers and restart active `audivane-dsp.service`
  instances, printing restarted users (and printing upgrade notes on Arch).
- **Version-mismatch banner.** When the engine and desktop app versions differ
  after an upgrade, the app displays a banner with **Restart** or **Restart
  engine**.
- **Duplicate daemon check.** Running `audivane-dsp` manually while the service
  is active now exits cleanly with a message instead of failing with a D-Bus
  device reservation error.
- **Device sample-rate chips.** Added toggle buttons on the Device page for all
  ten engine rates (44.1 to 768 kHz), with 352.8 kHz and above off by default,
  right-click or Shift+F10 to set the default rate, greyed unsupported rates,
  and an outline on the active rate. Added `avdsp ctl rates [--enable HZ...]
  [--disable HZ...] [--default HZ]`, and auto-corrected configs whose
  `default_rate` is not in `allowed_rates`.
- **Upsampling preview tabs.** Labelled source-rate tabs "Preview at", listed
  only rates the engine runs on the active device, and added a button (such as
  "Playing: 48k") to return to the playing rate.
- **Kaiser β labels.** Renamed Kaiser β presets to show their numeric β values
  (β 10 Steep, β 14 Standard, β 17 Deep, β 20 Deeper, β 24 Deepest) with a
  one-line note on transition width versus stopband depth.

## 0.9.1

- Fixed fresh-install config writes failing with "Read-only file system" when
  `~/.config/audivane-dsp` did not yet exist under the systemd service sandbox.
- Updated Arch install instructions to download the package locally before
  running `pacman -U`, because `pacman -U <url>` requires a `.sig` file.
- Probed supported `(rate, format)` pairs and significant bit depth on device
  open, publishing only playable rates to PipeWire, falling back to smaller
  upsampling ratios instead of mismatched device rates, and reporting exact
  ALSA parameter rejections.
- Capped dither bit depth to the negotiated DAC format (for example 16-bit on
  an S16 device) instead of truncating 24-bit dither.
- Stopped reopening the device on every config edit when running at a capped
  upsampling ratio.
- Exposed device capabilities, effective rates, default rate and effective
  dither depth in status and `avdsp ctl status`; updated Device, Output and
  Upsampling views to grey unsupported formats, explain fallbacks (such as
  "S32 not available at 192 kHz") and stop flashing 44.1 kHz during reopens.
- Fixed half-silent output at 88.2, 176.4 and 352.8 kHz graphs (present since
  0.9.0, while status reported "playing, 0 xruns"): the engine had sized the
  ALSA period from a linearly scaled quantum (1881 frames at 88.2 kHz) while
  PipeWire ran a power-of-two quantum (1024) and fired the extra graph cycle
  back to back. The period now matches PipeWire's power-of-two quantum and
  paces extra graph cycles with ring buffering rather than zero-filling.
- Fixed Direct playback leaving the engine in Error on DACs that only played a
  rate upsampled: Direct now runs at a native rate (reporting not bit-perfect)
  or reports a clear error if none exists, and failed opens retry on route or
  rate changes.
- Fixed sink `EnumFormat` omitting rates when multiple rates were playable,
  including after a device switch.
- Improved unusable-device errors to report the exact channel or sample-rate
  mismatch (such as "needs 2 channels; device supports 1" or "supports 32000 Hz
  only, which the engine doesn't run at"), and cleared stale capabilities,
  negotiated format, dither depth and effective rates while the output is
  closed.
- Added 32k, 128k and 512k filter lengths and a linear-phase Kaiser β 24
  preset.
- Removed the redundant "System default" option in system-wide routing and
  renamed it to "Not through Audivane (<your normal output>)" in per-app
  routing.

## 0.9.0

This is the first public beta release of Audivane DSP.

- System-wide PipeWire processing engine that opens the DAC directly over ALSA,
  drives PipeWire from the DAC clock and processes audio in 64-bit float.
- Two outputs: Audivane DSP (processed) and Audivane Direct (bit-perfect).
- Parametric EQ with L+R, L and R sections, AutoEQ and Equalizer APO import and
  target overlays; WAV impulse-response convolution; linear- and minimum-phase
  upsampling up to 768 kHz with 16k to 4M tap filters.
- Automatic source sample-rate following with configurable conflict policy
  (keep current, highest or default rate) and a dwell timer between switches.
- TPDF and noise-shaped dither, hardware or digital volume and balance.
- A/B comparison with A-weighted level matching.
- System-wide and per-app routing, live stream list, meters and spectrum.
- Tauri desktop app with tray, presets and Midnight, Graphite and Light themes,
  plus the `avdsp` CLI for daemon control and offline processing.
- Distribution packages for Arch, Ubuntu 24.04+ / Debian 13+ and Fedora 40+.

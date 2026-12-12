# Harmonics

[Daemon control plane](../control-plane.md) · [Chain wire shapes](chain.md#chain-wire-shapes-eq--convolution)

- **Harmonic distortion (`ChainConfig.harmonics`, `set_harmonics`):** after
  the upsampler. The engine compiles the device graph for playback and
  analysis. `HarmonicsConfig` has `devices`, directed `edges`, `enabled` and
  `dc_block`. `null` or `enabled: false`
  bypasses playback. Each edge names a source device and output jack and a
  destination device and input jack. The engine follows the edges to
  determine signal order. Changing array order leaves that wiring intact.

  `source`, `amplifier`, `load_box`, `crossover`, and `load` are
  device kinds. The `volume_position` field places the knob in or after the
  path. Each device has a stable ID, a channel span `{first, count}`, and
  named input and output jacks. A stereo chassis has a
  single span with two channels. Separate monoblocks have separate spans.
  Jacks are `line` or `speaker`. Headphone outputs use speaker level. An
  input jack owns its impedance. A source's output jack sets the open-circuit
  voltage and source impedance at the digital full-scale reference.

  Playback supports one complete source-to-load path with a common channel
  span and one terminal load section. The graph format
  also describes parallel speaker sections, multiple channels and
  crossover bands. The playback planner reports these layouts as
  unsupported. The callback works from the compiled path.

  **Layers.** `ChebyshevLayer` (signed terms H2..=H9, a static curve):
  `levels_db` has 8 entries, `null` is that order off and −120 dB is a level,
  not off. At drive 0 dB and amount 1 the levels are exact for a full-scale
  sine and a sign is that harmonic's phase against a cosine input.
  `invert_even` flips every even order. With `HarmonicsTilt` each order's
  term goes through its own filter `G_k`, so harmonic `k` of a 0 dBFS sine
  at `f` reads `h_k + 20 log10
  |G_k(k f)|` dBc and the levels hold at 1 kHz; the low shelf is odd-only
  unless `low_even`, and a flat tilt is the same as none and does not mark a
  preset layer modified. An odd order's term also carries the curve's
  compression, so a full-scale fundamental's level moves a little with
  frequency (`gain_db`). Sag (`HarmonicsSag`) is rail compression: an
  envelope of the effective grid swing (the drive times `|x|`, so it follows
  the drive and the drive follow) lowers the supply rail `s` by up to
  `depth_db` at full output, and the curve becomes `s c(x/s)`: the
  small-signal gain holds, loud passages come out a little quieter and more
  distorted (the curve is driven harder; past its edge the fitted curve
  continues for now). `supply` names the supply (`solid_state`,
  `solid_state_choke`, `tube_rectifier`, `tube_rectifier_choke` fill in
  typical values; `regulated` is no sag whatever the depth); `screen`
  (`HarmonicsScreen`: `depth_db`, `attack_ms`, `release_ms`) adds a pentode's
  screen supply. Its detector follows the squared swing and its rail
  multiplies the layer's plate rail. On a layer that follows the load, the
  plate envelope follows the current that the load draws (a load above the
  tap's sags less). Bias (`HarmonicsBias`) moves the operating point, so only the
  even/odd balance shifts, never the small-signal level, and its reach is
  cut where it would raise the peak bound more than 1 dB over the curve's
  under its rail alone (`bias_limited`); `kind` is `cathode` (default: an
  envelope of the grid swing moves it, and it follows the rail) or `fixed`
  (only the sag moves it, by `depth` at the full sag); `topology` is
  `single_ended` (default: the shift adds even harmonics) or `push_pull` (a
  balanced pair shifts both halves together, so the shift moves only the odd
  harmonics; the curve's even terms, the pair's mismatch, are read unshifted
  at the same rail, so sag still moves them). Own sag and bias depths scale
  with `amount`. Each plate has its own feed by default. Set
  `shared_supply: { "donor_layer": 1, "rc_ms": 100 }` on a Chebyshev layer
  to take its B+ from another Chebyshev layer with its own supply.
  `donor_layer` is the zero-based index in config order, and `rc_ms` is the
  decoupling time constant (0.1 to 10000 ms). The tap reads the donor's
  plate voltage after its current detector and before its screen drop,
  filters the voltage with a one-pole RC, and applies it from the next
  output sample. Either signal order works. Each channel has its own
  reservoir and RC state. The receiver uses this voltage at the donor's
  scaled depth and keeps its local screen and cathode bias. Its fixed bias
  follows the tapped plate voltage. A donor at zero plate sag supplies
  steady B+. A disabled or zero-amount donor lets the receiver use its
  own supply until the donor is active. When editing the layer list, remap
  donor indices and clear taps whose donor is removed.
  Each of these RC taps represents one isolated branch from the main
  reservoir. During live edits, identifiable taps on the same donor retain
  their charge. Newly connected and ambiguous taps begin at idle.
  The live `sag_db` (plate and screen together) and `bias` are what each
  layer plays. Settled sweeps, the full-stage spectrum and A/B matching
  run the linked chain. An `after` trace retains downstream supply
  donors, and a standalone `layer` trace uses the layer's own supply.
  Long RC values lengthen the simulation used for settled readouts.
  A tilt on a dynamic layer applies under load too.
  `load_law.exponent` (−1..=1) marks the layer as the stage that drives the
  load and acts only with an enabled `output_stage` (else the layer is bit for
  bit unchanged): harmonic `k` of a quiet tone moves by about `k × exponent`
  dB per dB of load, optional `load_law.low_exponent` (−1..=1, defaults to
  `exponent`) sets the slope below nominal impedance (smoothly blended across
  `|Z| = 1`, e.g. for a triode into its transformer's primary inductance), the
  linear path is not driven, excursions past the preset's full swing into low
  loads compress smoothly rather than hard-clamping, and the layer runs on its
  own with a looser peak bound (closed-form readouts without sag or bias, and
  no live split). The optional `load_law.reference: "flat_nominal"` measures
  the driven impedance relative to the same output network terminated in its
  nominal resistor. For a clipping layer this drives only the distortion
  residual, keeping the usual drive into the clip knee. The emphasis is
  fitted at the playback rate and adds no buffer delay. Two zero exponents
  or an already nominal resistive termination bypass its emphasis.
  Any configured supply gain still applies. Omission uses the original
  nominal resistance reference. Stock presets omit the field. The wire
  definition is `HarmonicsLoadLaw` in
  [`harmonics/load.rs`](../../crates/protocol/src/harmonics/load.rs).
  `load_law.oversample` (optional, default false) runs the
  load core's distortion and envelope detectors at 4× below 240 kHz,
  with the direct signal and subsequent output response at the playback
  rate. The FIR adds 78 playback frames, including to the aligned direct
  path and live tap. At 240 kHz and above, the load runs at playback rate
  to keep A/B callback cost down. The fitted pentodes' tested audible folds
  at 240 kHz stayed below −116 dBc on both loads.
  Crossover and shared plate links use the existing load path. A
  layer driven into clipping by its configured drive or volume range
  uses the clip core's own oversampling. The A/B peak estimate includes
  the additional reach of the interpolation and return filters. Automatic
  headroom uses measured playback peaks.
  `load_law.supply_gain` (optional, 0..=1) gives the fractional gain loss
  per fractional drop of the effective supply, including the screen.
  The two PP pentode systems use 0.76. Loss is applied to the load layer
  and its driven clip path while the rail is low. The quiet gain at the
  idle rail stays the same.
  `load_law.primary_cutoff` (optional, 0..=1) couples the estimated
  transformer magnetizing current into a single-ended stage's cutoff
  curve. The clip core uses the reflected load and primary inductance to
  advance cutoff on heavy bass swings.

  **Drive past 0 dB and clipping.** `drive_db` runs −40..=+24. Above 0 dB
  the layer is driven past its curve's edge and clips the way its device
  does: `clip` (`HarmonicsClip`; absent: a generic soft clip) gives each
  half its curve past the edge (`positive`/`negative`, each `ClipSide`:
  `headroom` 0..=8 in input units, `knee` 1..=32, `conduct` 0..=1 the grid
  divider's slope once the grid conducts, `onset` 0.001..=1 its knee,
  `conduct_from` where conduction starts), `device` (`generic`, `triode`,
  `pentode`, `solid_state`, `class_d`: defaults per device), `blocking`
  (`charge_ms`, `recover_ms`, 0.01..=10000: a coupling capacitor charged by
  grid current, which shifts the bias after a loud burst; optional `curves`
  (`BlockingCurves`): the device's curve around the shifted operating point,
  `shifts` 1..=16 rising in (0, 8] swings toward cutoff, `span` (0, 16] the
  tables' input range, `deltas` one table per shift, 5..=1025 equal-length
  points, each the change from the curve at rest; `load_follow` 0..=1 and
  `load_ms` 0..=10000 let the output transformer's current pull that point
  back; a balanced push-pull pair charges one capacitor per half) and
  `recovery_ms`
  (a solid-state stage's sticking). The output is the curve over the drive,
  so the volume after the stage restores the level: the gain compresses as
  the amp's does. The stage oversamples such a layer to at least 352.8 kHz
  (8x at 44.1/48 kHz, 4x at 88.2/96, 2x at 176.4/192, none above) and runs
  late by a few samples (`latency_frames`, the stage delays its other parts
  to match). A clipping layer takes the stage's whole input, however far
  past full scale, so at `amount` 1 its output holds at the device's limit
  and at `amount` a the input passes at `1 − a` (finite samples are clamped
  to ±1e6). Sag, bias and a load law go on past the edge: the curve plays
  on the sag's rail and the bias's operating point, and a load-following
  layer clips where its load sets it (a lower load clips earlier and lower,
  by the law's midband emphasis). The drive follow stops at 0 dB on every
  layer that does not clip.
  `crossover` (`HarmonicsCrossover`: `class` `a`|`ab` (default)|`b`, `law`
  `three_halves` (tubes, default)|`square` (MOSFETs)|`exponential`
  (bipolar), `idle` 0..=8 the standing current over the overlap, AB needs it
  above 0, `feedback_db` 0..=80 and `loop_hz` 1..=200000 the loop gain
  around the stage) adds the crossover distortion of a push-pull pair: worst
  at low levels, lowered by the feedback where the loop gain is high; class A
  adds none. The clipping readout (`HarmonicsReadout.clipping`, one entry per
  clipping or crossover layer: `layer`, `onset_dbfs` where it starts,
  `oversampling`, `latency_frames`) reports them. In a wired path it also
  lists each approximation layer at drive 0 dB or below that plays the
  clip core (a current fit, or an unfitted curve the wiring drives past its
  edge), with its onset at the curve's edge (`-drive_db`).

  A Layers chain can include a connected `rectified_set` block
  (`{ "kind": "rectified_set", "model": { ... } }`). Its `model` uses
  the SE triode circuit fields for the driver, driver load, interstage
  coupling, power tube, drive, rectifier and transformer. `drive_v` is
  the calibrated 1 kHz swing at the power grid for full-scale input.
  The supply supports tube and silicon rectifiers, CLC or choke input,
  optional mains frequency, winding and choke resistance, capacitance
  and choke inductance. Omitting `mains_hz` gives an averaged source.
  A resistor-loaded driver sets its plate resistor and idle decoupled rail
  voltage. The feed resistor follows from the voltage drop at quiescent
  current, with the same 10 µF decoupler as Circuit.
  The block uses the stage's selected speaker impedance and includes the
  output transformer and loaded response.
  Feed-forward layers can precede or follow the block. Any legacy RC tap
  stays on the same side of the block as its donor. Volume follows the
  block as a unit and the solver uses the standard rate family. The driver
  and power stage both use the previous B+ and return their signed
  branch current. The B+ filter can overshoot its idle voltage during
  recovery.

  `FluxLayer`: core saturation in one of two forms. Without `transformer`
  it is the record-head (current-driven) form, as the `tape` flux preset: a
  low shelf, an odd `tanh` saturator with anti-aliasing and the exact
  inverse shelf, so small signals pass flat; H3 rises about 12 dB/oct below
  the corner and 2 dB per dB of level, with no DC and no linear part. With
  `transformer` (`TransformerCore`: `material`, one of
  `non_oriented_steel`, `grain_oriented_steel` (default), `nickel50`,
  `nickel80`, `amorphous`, `nanocrystalline`; `magnetization` is
  `material` (default) or `smooth` (the tanh magnetisation of the
  push-pull triode reference); `gap` 0..=100, the air gap's
  reluctance over the iron's; `dc_bias` -0.9..=0.9 of the knee, the standing
  flux of a single-ended stage, signed against the signal (a tube's plate
  current rises as the winding's drive falls, so a single-ended stage's is
  negative and the core's H2 opposes the tube's; the shipped cores use
  -0.3); `hysteresis` 0..=4, a scale on the
  material's low-level Rayleigh loops, default 1) it is a voltage-driven
  transformer core: the flux is the source voltage's integral through the
  source impedance, `corner_hz` is the primary inductance's corner against
  it (below it the flux stops rising), and the layer adds the magnetising
  current's drop across the source impedance (`x − R_s i(Φ)`), so the
  output stage's divider and load then scale the distortion by
  `R_s ∥ Z(f)` as the circuit does (into a speaker's impedance peaks too:
  a linked core's flux follows the loaded primary, its response to the
  core's own current included). Linked, the layer's small-signal response
  is 1 (the stage applies the primary inductance); unlinked it is a
  winding of its own, its output the primary voltage: `-3 dB` at
  `corner_hz`, no DC, with or without the stage's DC blocker. The flux and
  the path are held to limits a steady signal up to 1.5 times full scale
  never reaches; with the drive following the volume they are those of the
  drive applied, and a volume drop never amplifies the flux the core
  stored.
  A biased core makes mostly H2 (rising 12 dB/oct toward the bass, 1 dB per
  dB); a balanced one odd orders, Rayleigh's 1 dB per dB at low level, and
  past the knee the core runs into hard saturation (no cap on the level).
  Both forms calibrate from `target_h3_db` at `calibration_hz` for a sine at
  `calibration_level_db` (optional, -40..=30 dBFS, default 0), on total
  harmonic distortion when `calibration_thd` (optional), when the chain
  builds; `target_h3_db` is -120..=-3 dBc. `follow_output` links the layer
  to the output stage's transformer: with an enabled `output_stage` that has
  `low_hz`, the fields derive from it through `audivane_protocol::flux_link`
  (engine, readouts, spectrum and CLI share it; `power_ratio` is the core
  size; optional `headroom_db`, 0..=30, says how far 0 dBFS sits below rated
  power). A record-head layer's derived H3 drops 2 dB per dB of headroom; a
  transformer layer turns at the stage's core corner, calibrates on THD at
  `power_ratio × f_open` and `headroom_db` above full scale, and with
  feedback reads less by the feedback's cut in the source impedance. Changing
  `low_hz` rebuilds the layer like any other harmonics change.

  `HysteresisLayer`: tape magnetic hysteresis (Jiles-Atherton). The drive
  is calibrated on the symmetric core from `target_h3_db` (-120..=-10) at
  `calibration_hz`, then `asymmetry` (a DC offset of the core's field) goes
  on and adds H2 and the other even orders; above 0.16 × the output rate it
  is calibrated at 0.16 × the rate. `bass_eq` is a record/playback pair
  around the core, so only the distortion rises toward the bass, and its
  5 Hz high-pass on the residual removes remanent and even-order DC in
  silence. The core runs oversampled (16× at 44.1/48 kHz, 8× at 88.2/96,
  4× at 176.4/192, 2× at 352.8/384, none from 705.6 kHz), each core sample
  the residual's mean over its step, between linear-phase filters, so
  nothing folds into the audio band (the aliasing readout stays at -64 dBc
  or lower on the tape presets from 44.1 to 384 kHz, -69 or lower on all
  but the 7.5 ips one). The filters and the
  playback gap (centred on the widest gap the rate holds, so every tape
  layer at a rate shares one latency) delay the layer: the stage's latency
  (`latency_frames`) is 58 frames at 44.1 kHz, 35 at 48, 19/20 at
  88.2/96, 23/24 at 176.4/192, 31/33 at 352.8/384 and 87/90 at 705.6/768,
  and the stage delays its other layers and direct path to match (in
  series each tape layer adds its own). The live tap's input is delayed by
  the same frames (cleared on a reset). Readouts of a stage with tape
  simulate at the output rate.

  `machine` (optional; `null` or `enabled: false` = an ideal machine,
  flat record and playback): the tape machine around the core.
  `speed_ips` (3.75, 7.5, 15, 30) and `eq` (`nab`, `iec`, `aes`; AES only
  and always at 30 ips) set the record and playback time constants (NAB
  50/3180 us at 15 and 7.5 ips, IEC 35 us at 15 and 70 us at 7.5, 90/3180
  us at 3.75, AES 17.5 us). The treble reaches the core at its playback
  level (NAB's bass boost drives the bass into it), so H3 stays about flat
  with frequency as on real decks; short wavelengths saturate after the
  core, each on its own level: a level-dependent loss of the band just
  below the loud content's frequency (it follows that frequency), which
  peaks a tone's output at its saturation output level (SOL) and holds it
  down past that, while a tone an octave and more below keeps within a dB
  (a -2 dBFS 10 kHz tone moves a -14 dBFS 1 or 2 kHz one by under 1 dB). `sol_gap_db` (-3..=16) is the
  formulation's SOL at 10 kHz below its 1 kHz MOL (3 % H3) at 15 ips IEC
  (long play 1.5, high output 2.5, mastering 4.5, from datasheets); the
  engine fits the loss's ceiling so a level sweep meets both, and other
  speeds and curves follow by wavelength and the standard's flux (the
  datasheets' 15 ips NAB gaps within a dB, 7.5 ips within about 1.5,
  30 ips about 2 dB cleaner). `bias_db` (-3..=6, 0 = the standard alignment) is extra
  over-bias at the alignment wavelength (10 kHz at 15 ips): treble falls
  that much there and twice that higher up, and the loop narrows by
  `2^(-bias/3)` (under-bias: treble up, a wider loop, more distortion).
  `head_bump_db` (0..=6) at `head_bump_hz` (5..=300, default 3.33 Hz per
  ips) is the playback head's bass ripple, and `gap_um` (0..=10) its gap
  loss (`sin x / x`). Bias, head bump and gap shape the music as well as
  the distortion.

  **Peak bound.** The stage plays at its natural gain: `peak_gain_db`
  (`20·log10 B`) reports its certified bound `B` for any input within full
  scale, composed through the chain (a single layer's own), and the A/B
  `headroom_bound_db` readout counts it. Peaks
  over full scale are the limiter's to catch, and
  strong tilts on loud levels raise the bound a lot. A standalone bank
  passes input past full scale at unity slope. Clipping cores process
  overs through their own curves. A wired approximation with no current
  fit whose only active part is a Chebyshev curve at drive at most 0 dB
  reads that curve and then its clip curve past full scale, as a chain
  layer does. When the device's certified input reach for a full-scale
  Source (the knob, trim and pot fully open, the gain switch and input
  gains applied) passes the curve's own edge `1 / d` by more than
  0.01 dB, it plays the fitted clip core instead, with its latency
  (39 frames at 48 kHz). A Gain or input gain change that crosses that
  edge rebuilds the path.

  **Amplifier models.** An amplifier keeps an editable `circuit` and an
  editable `approximation` where available. `active_model` selects its
  playback implementation. The selected model is checked against the
  graph's playback bounds. Manual alternatives are also checked before an
  edit applies. Circuit-derived approximations are certified at their fit
  references and checked against the current graph when selected.
  A fitted amplifier contains its own ordered curve parts. A speaker-level
  fitting also owns one `output_network` with its nominal tap impedance,
  transformer corners and optional feedback or resonance. The output jack's
  impedance sets the network's source resistance. A fitted PP supply
  derives sag from its editable supply parts on the control thread. Circuit
  output networks are built directly into the circuit models. A network
  that blocks DC (a transformer primary, or feedback with its own bass
  roll-off) is realised with a zero at DC.
  An optional `approximation.input_gain_db` (within the input gain range,
  omitted when absent) replaces the device's `input_gain_db` while the
  approximation plays; the circuit and its fits keep the device's own.
  The app sets it when a stock approximation is picked, so a full-scale
  Source reaches the curve's edge. Recording devices have none.

  **Input high-pass.** An optional `approximation.input_high_pass`
  (`{corners_hz: [f64]}`, at most 4 corners of 0.01 to 50 Hz) is the
  circuit's sub-sonic coupling at the device input: coupling capacitors, a
  DC servo, or a transformer's low corner where the output network has
  none. Each corner is a first-order high-pass `s / (s + 2π f_c)` after the
  input trim and before the curves, so DC never reaches them, as in the
  circuit. A circuit fit measures the corners against the finished
  model's own low end from 0.5 to 20 Hz and keeps at least one (0.05 Hz
  where the output network already carries the circuit's roll-off). An
  empty list filters nothing; absent means not measured and filters
  nothing. The filter's certified gain (its L1 norm, just under 2 for one
  corner) is part of `peak_gain_db` and of the input reach that decides
  whether an unfitted curve plays its clip core. A live rebuild carries
  each device's filter state channel by channel, so a settled offset stays
  settled: paired by device id within the same loaded `system` (wherever
  the device sits in the rebuilt path, and whether Harmonics runs whole or
  per channel), when the corners are the same in number and each within 1%
  (a refit of the same circuit). A preset switch, a larger corner change,
  a device with no playing filter, a probe or a fresh build starts at
  rest, as the circuits do. The corners are not
  part of a downstream fit's `source_hash`. When the field is absent, the
  approximation has no input high-pass.

  **Circuit-derived fits.** An optional `approximation.circuit_fit` stores
  the versioned `source_hash`, a signed voltage `gain`, the approximated
  midband `source_ohm` and measured `limitations`. Optional `circuit_name`
  and `load_name` record the circuit and effective termination at fit time.
  Optional `core_note` records whether a transformer core was tried and
  why it was retained or omitted. `edited` defaults to false and is omitted
  when false. An edit clears measured accuracy and both volume claims
  and sets `edited`. A refit replaces those measurements. These calibration
  values apply when the approximation plays. The circuit still uses its
  own parts. The fingerprint covers circuit parts, the device calibration
  and its graph termination, including line series resistance. A `v3-`
  fingerprint also covers the path and gain settings that set the device's
  input drive. A manual
  approximation without fit metadata keeps the output jack's source
  resistance and its original gain. Existing files load with the metadata
  absent. Catalog fits are generated by `tools/fit-harmonics-catalog.py`
  using the same playback planner used to render the fitted models. Fits
  with `v2-` or `v3-` fingerprints exercise the clip curve at physical input
  voltage, including when the input jack's nominal peak is below the knee.
  The version marks older measurements out of date.

  Optional `circuit_fit.accuracy` records the worst H2 through H5
  `magnitude_db` and `phase_deg` errors at 1 kHz, -6 and 0 dBFS, for
  circuit harmonics at or above -60 dBc. The errors are omitted when no
  settled harmonics qualify. `settled` indicates that both renderers
  settled at both levels, and `reason` explains a missed target or an
  unsettled measurement. The editor shows Close when both levels settle
  and qualifying errors stay within 1 dB and 15 degrees, and Rough
  otherwise. Existing fits can omit the summary. Refitting writes it,
  and editing the fitted parameters clears it.

  `circuit_fit.across_volume_clean` (default false, left out when false)
  covers the quiet end of the volume span through nominal jack level
  (0 dBFS), ending earlier if the circuit's measured 0.5 dB compression
  crossing or full wired input reach comes first. Measurements use the
  device's input jack at 1 kHz. The quiet end is at least 30 dB below
  full wired drive. `circuit_fit.across_volume_overdrive` covers the clean
  endpoint through full wired input reach, including the pre-clip knee
  above nominal. It is absent if the clean range already reaches the top.
  Both checks include their endpoints. Each sampled level
  must settle on both paths, with fundamental gain within 0.5 dB and
  H2 through H5 at or above -60 dBc within 1 dB. An absent or unsettled
  measurement leaves that range unverified. The reader accepts
  `across_volume` as an alias for `across_volume_clean`.

  `harmonics_fit_sources` takes `{config}` and returns fingerprints
  keyed by device ID. `harmonics_fit_start` takes `{config, device_id}`
  and returns a job ID. Starting a new fit cancels the previous job.
  `harmonics_fit_poll` takes `{job}` and returns the current phase, a
  completed approximation with residuals, or a failure message.
  `harmonics_fit_cancel` takes `{job}` and cancels a fit when the editor closes.
  `harmonics_fit_apply` takes `{job}`, rechecks the current device and
  load fingerprint, the previous approximation and the current graph's
  playback headroom, and commits the
  fitted parameters through the normal validation and persistence path.
  The device keeps its selected playback model.

  `harmonics_stock_curve_gain {config, device_id}` returns the approximation's
  input gain in dB for one Chebyshev curve. It builds the path up to the
  selected device with the volume fully open and the amp gain at unity.
  The calculation includes the connected jack impedances, series resistors,
  trims and any preceding devices. It uses the curve's own drive to find
  its edge, then rounds the correction down to 0.01 dB within the supported
  gain range. The app saves the result as `approximation.input_gain_db`.
  This call leaves the live config untouched.

  **Loading and voltage.** A device drives the impedance of the connected
  input jack. An intermediate line circuit therefore sees a line
  termination. Its loaded output voltage is the next device's drive.
  An optional line edge `series_ohm` raises the load seen by the previous
  device and divides voltage at the next input. A speaker-level output can
  feed a line input through a visible `load_box` with a resistive or
  reactive input termination and an editable output pad. The pad's
  Thevenin resistance participates in the divider into the line input.
  A terminal speaker or headphone has one input per section. Each section
  references its jack and may have a frequency response. The supported
  single-section stage normalizes against that same response driven by an
  ideal amplifier. The load's interaction with the amplifier remains in
  the result. The terminal load's input `nominal_peak_v` is the voltage
  that plays at digital full scale. The compiled path checks its output
  reach before playback (refused past +60 dBFS: a nonsense calibration).

  **Calibration rules.** Stock calibration is checked by a test
  (`harmonics::calibration` in dsp-core). The Source is at
  line level (2.83 V peak at full scale), each device at the drive it was
  designed for through its `input_gain_db` (a recording device's jacks
  scale with the Source instead). The power amp (the last amplifier that is
  not a recording device) clips (0.5 dB of compression, both channels
  driven) at 0 dB on the knob at Gain 0 with a full-scale Source, its
  `input_gain_db` (its sensitivity) placing the clip (a path that never
  compresses there, a line stage, keeps its gain; the class D's curve
  edge sits past full scale, so it clips at about +3.37 dB on the knob). The stock
  push-pull pentode approximations keep their circuit-matched clip at
  about +2.01 dB (solid-state rectifier) and +0.92 dB (tube rectifier).
  The load's reference is set for unity level against Harmonics off on small
  signals on the system's own load. Full scale follows that small-signal
  level, not the worst case: an amp driven past its clip peaks above it
  (3 to 6 dB for soft clippers at Gain 0), which the output limiter keeps
  under the ceiling.

  **Source point.** The path starts at a virtual DAC with its own full
  scale: samples clip at ±1 there, as a real DAC's output does. With the
  limiter in `auto_headroom` it applies the output's virtual DAC headroom
  (see "Limiter": one need per output, which the Source point raises from
  its input peaks in 0.5 dB steps, up to a 12 dB cut). With need `N` it is
  a cut at the virtual DAC, which never clips:
  - volume `digital`: the knob sits before the virtual DAC and covers the
    need as far as it goes; at `v` dB the cut heard is `max(0, N + v)`, on
    the knob's one ramp (a step down never plays above both ends);
  - volume `pot`, `device` or `after_harmonics`: the cut is `N` whatever
    the volume (hot tracks play that much quieter), and the volume is
    never raised to make up for it. An A/B pair with such a side cuts both
    sides by the same `N` (a plain or digital side too), so the match
    holds.
  A rising need never plays louder. Its headroom fills `LimiterStatus`
  (`headroom_db` the cut heard, the whole need with the volume after the
  Source point; `learned_db` the need).

  **Recording devices.** A tape (an approximation with a hysteresis layer
  and no circuit) is part of the record: it sits only in the Recording slot,
  right after the Source (or another recording device); validation refuses
  one anywhere else. It plays before the Source point, at the Source's
  drive, and never follows the volume, wherever the volume sits.

  **Volume position (`volume_position`).** Where the master volume (the
  knob) sits, `{"kind": ...}`:
  - `digital` (default, left out): clean digital attenuation at the Source
    point, before the virtual DAC's full scale, so it drives every device
    (an amp distorts more as it goes up and clips at high settings);
  - `pot` (`{"kind": "pot", "ohm"?, "taper"?}`): a passive pot right after
    the virtual DAC, before the first device (a real pot, below; `ohm`
    default 100000, `taper` `log` (default) or `linear`);
  - `device` with `device` naming an amplifier (not a recording device): that
    device's own pot, at its input. Devices before it hold their drive;
  - `after_harmonics`: the devices run at a fixed drive (their trims, the
    Source knob at 0 dB) and the volume turns down after the path, as on a
    chain without Harmonics (the Source point's headroom stays a cut at the
    Source).
  Every amplifier carries its own pot as a fixed trim, `trim_db`
  (`-60..=0`, default 0: fully open, left out), at its input; the device the
  volume sits at takes the knob there instead. The knob's gain ramps over
  10 ms. Without Harmonics every position is the chain's digital volume.

  **Real pots.** The passive pot and every amplifier's own pot (`pot:
  {ohm, taper?}`, default 100 kΩ log, left out at the default; `ohm` within
  1 kΩ to 1 MΩ) are real pots. The wiper sits where the divider, loaded by
  the next device's input resistance, gives exactly the attenuation the
  knob (or the trim) asks for, so the level is the knob's. The pot's
  output resistance there (its upper part in parallel with the lower part
  and the load) works into the next device's input capacitance (a tube's
  grid with its Miller capacitance at about 0.7 mu of gain, or 100 pF for
  a solid-state or unknown input) plus 100 pF of interconnect: a one-pole
  low-pass, so a pot part way down loses a little treble, most near
  -6 dB, none fully open or fully down. `taper` maps the attenuation to
  the knob's rotation for display (a log pot is 15 % of its track at half
  rotation); it does not change the sound. A trim (`trim_db` below 0)
  plays on the device's own pot the same way, held at its setting.

  **Amp protection (`amp_protection`):** `off` (default, left out) or
  `limiter` (a config with the dropped `cap_volume` reads as `limiter`).
  When the stage is built with protection on, a copy of the path is
  probed with a full-scale 1 kHz sine at the Source while the knob steps up
  from -36 dB to +2 dB: the knob level where the fundamental compresses
  0.5 dB is the amp's clip, and protection acts from 1 dB below it
  (`HarmonicsReadout.amp_protection_db`; left out when that is not below
  0 dB, then protection does nothing). `limiter` runs a linked
  look-ahead peak limiter (2 ms, its latency; 50 ms release) right after the
  knob at the level a full-scale sine has there at that knob. Each channel
  lane of a split stage limits on its own. The stock systems whose circuit
  amp follows the volume set their Source so a full-scale sine reaches the
  rails near 0 dB on the knob. The same probe gives the clip point
  (`HarmonicsReadout.amp_clip_db`, and the volume slider's marker
  `VolumeStatus.amp_clip_db`) with protection off too, measured on request:
  it never holds the volume.

  **Amp gain (`amp_gain`):** the amp's gain switch, `unity` (default, left
  out), `plus3` or `plus6`: that much fixed gain right after the knob (after
  the Source has clipped at the virtual DAC's full scale, and after
  protection), so the path plays louder at the same knob position and the
  amp clips earlier on the knob (a stock amp at about -3 or -6 dB).
  Protection is measured through it, so it follows the selected gain. The
  protection probe renders the path as it plays (the Source clipping); past
  the knob's top it raises the gain after the knob instead, so the virtual
  DAC's clip never counts as the amp's. With protection on, the readout's
  `amp_clip_db` is the measured knob level at which a full-scale sine
  reaches the amp's clip (above 0 dB: it does not clip on the knob); the
  app words the gain's clip point from it only. An adjacent regulated tube voltage
  stage and regulated SET or servo MOSFET follower can share a nodal solve
  when connected directly with no knob or trim between them. The
  SET's `input_network` supplies its input coupling and capacitances. The
  receiving jack supplies the grid-leak resistance for that connection.

  **Single-ended triode bias.** With `grid.coupling: "direct"`, the driver
  plate connects to the power grid through its stopper. The power cathode
  uses a raised DC reference. It includes the fixed bias offset in fixed
  mode, or lets the cathode resistor develop that offset in cathode mode.
  The solver raises B+ to maintain the requested plate-to-cathode voltage.
  A current-source driver has a 10 MΩ DC path from its plate to B+.
  The build rejects driver points where the shunt alone supplies more than
  the requested idle current. A resistor-loaded driver needs enough voltage
  between B+ and its own rail for the minimum 1 Ω feed resistor at idle.
  The build also reports cutoff and excess plate-to-cathode voltage or
  dissipation by stage.

  **Stereo chassis.** Native push-pull circuits and unregulated SET and
  tube line circuits advance one B+ rail from both channels' accepted
  currents on the common solver clock. An unregulated MOSFET follower or
  class AB feedback amplifier shares both power rails. A chassis with one
  channel carrying signal still includes the idle channel's standing draw.
  Fitted PP uses a common plate envelope driven by both curves' demand.
  Regulated models use ideal rails. A pipeline keeps a shared stage together
  when selecting channel workers.

  **Circuit rates.** Circuit families include single-ended triode,
  push-pull triode, push-pull pentode, bipolar class AB, MOSFET follower,
  and tube line or OTL headphone stages. Their part fields and ranges are in
  `crates/protocol/src/circuit/`. Each circuit chooses a `solver_rate`.
  `standard` follows the 176.4/192 kHz family, `low` selects 88.2/96 kHz,
  `high` 352.8/384 kHz, and `highest` 705.6/768 kHz. `output` solves at the
  DAC rate. `auto` starts at Standard and may reduce eligible standalone
  line circuits under sustained playback pressure. Rate conversion requires
  a supported integer ratio. Solver iteration budgets and bounded fallback
  remain active at all rates.

  **Solver floor.** A circuit can have a minimum tier
  (`CircuitModel::min_solver_rate`, the one rule; the app mirrors it):
  `ss_feedback` needs `standard`, every other family `low`. `auto` never
  goes below a circuit's floor. A fixed tier below it, or an `output` rate
  below the floor tier's rate, is refused (`INVALID_PARAMS`, naming the
  circuit, the tier and both rates, and suggesting the fitted
  Approximation). An optimized daemon also times one channel of a
  floor-bound circuit (one lane's work) at the tier asked for, on a clean
  multitone, once per harmonics graph and output rate (at most about
  200 ms of rendering: it stops at the first run clearly over real time).
  Above real time, a user edit that brings the circuit in (or moves it to
  another tier or output rate) is refused with the tier and the measured
  share: at the floor it suggests the fitted Approximation, above it a
  lower tier or `auto`. Nothing else is refused or waits for the timing: a
  chain that lands without an edit (startup, a rate change), an overload
  fallback step or its end, and an edit that leaves the circuit as it
  plays all play it as set; the timing runs off the audio thread when not
  known yet, and `Status.circuit_floor` then carries the same finding
  (`action: circuit_floor`), so audio never switches silently. Debug
  builds skip the timing. A marginal machine plays it and gets the runtime
  notice ("DSP overload").

  **Class AB feedback.** The `ss_feedback` circuit has a line input and
  a speaker output. Its physical parts include the input coupling and
  bias network, differential tail source, voltage amplifier current source
  and Miller capacitor, Vbe multiplier, complementary driver and power
  followers, emitter resistors, global feedback divider, Zobel, and
  damped output inductor. The rectified supply models a center-tapped
  secondary with a bridge and a reservoir per rail. `secondary_rms_v` is
  per half of the secondary, and `reservoir_mf` is per rail. Capacitance,
  current and inductance fields carry their units in the wire names. The
  stock standalone and tube-preamp systems select `auto` (Standard, its
  floor). Its transistors follow a Gummel-Poon law: high injection (IKF),
  SPICE depletion charge with the forward-bias knee, and storage (TR).
  The active circuit's input load follows
  `input_bias_ohm`. The editor shows the derived impedance as read-only,
  and upstream fit fingerprints use it as the termination. An
  approximation uses its stored jack impedance.
  Non-convergence restarts the reactive and load states at zero drive
  and fades the output to silence over 1 ms. The solver ramps the drive
  and checks for stable output before fading playback back in. The
  rectifier keeps its phase and charge and sees quiescent draw when
  the signal state resets.

  In stereo, each class AB lane solves on its own, and the right lane
  runs on the channel-worker pool when available. The lanes share the
  rectifier through 16-sample blocks on the solver's sample grid: within
  a block each lane's supply sees its own current and the other lane's
  mean current over the previous block, and at the block's end the
  reservoir replays both lanes' currents in order. The blocks do not
  move with the callback size, and the output is the same with the
  worker, without it or with a late one. The near-rail borrowing
  allowance still resets every callback, so where it binds the output
  can depend on the callback size. Identical channels share one
  solve.

  **Solver work cap.** Every circuit lane has a hard cap on its solver work,
  whatever the drive. At a fixed cap, work is counted on the solver's sample
  grid independently of the callback size. Most circuits may use at most 8
  device evaluations per solver sample over any 128 consecutive solver
  samples, plus one admitted solve that can overrun the share. The Class AB
  amp counts a near-rail solve's evaluations with 2 extra units. Its default
  Extended cap allows 9 units per solver sample over any 128 samples, plus
  one admitted solve, with a sustained rate of 5.625 and a bucket of 3,840
  units. The Reduced cap allows 6 over the same span with the same one-solve
  allowance, a sustained rate of 3.75 and a bucket of 2,560 units. The cap
  changes at a render boundary and carries forward work history and bucket
  debt. The solver rate, gain and circuit state carry through the change.
  Offline rendering, analysis, A/B and Approximation fitting use a fixed
  Extended cap on playback-capped paths. Explicitly uncapped probes remain
  uncapped.

  **Overload budget.** The budget reads the amp's drive against its own
  measured clip and acts on drive sustained 1.25 dB over it (a tone engages
  from about 3.25 dB over the clip). The realism bar is music 2 dB over the
  clip at Standard. The stock class AB amp may fall back on short musical
  peaks at this level. Steady
  full-scale tones fit the cap up to just under the clip (100 Hz 1 dB under
  it, 1 kHz 2 dB under) and may fall back past it. Fallback shows in the
  circuit's fallback count.

  **Known limitation.** Full-power treble near the clip (a full-scale
  6 kHz tone) can exceed the ordinary per-sample credit at any gain and
  skip samples; music does not reach it.

  **Presets and readouts.** `harmonics_systems` returns
  `{id, name, gear, sound, carries_load?, config}` for each stock system.
  Loading one is `set_harmonics` with its stored `config`, except that the
  listener's load (their speakers or headphones) stays: the app remembers
  the last load used at each jack level (speaker, line) and puts the one
  of the system's level on its load, with the system's load input nominal
  (its calibration); a line-level preset keeps its line load and leaves
  the speaker load for the next speaker amp.
  `carries_load: true` marks a full-system preset (the headphone systems)
  whose load comes with it. The app sets the config's `system` to the
  preset's id when it loads one (part edits keep it; comparing a config
  with a preset ignores it).

  **Output calibration follows the load.** A system's output calibration
  (its load's input reference, the calibration rules above) holds unity
  against Harmonics off on its own load. The engine measures each playing
  side's level against Harmonics off with the load in use (the K-weighted
  level of a quiet pink reference, without a loudness gate, so a lossy
  load cannot drop it), at the stage's rate, and the playing chain takes
  it back out as a live gain at the end of the Harmonics path, so the
  system plays at unity into any load. It measures when the system
  (`system`, else the wiring), the load or the rate changes, never on a
  part edit (a part edit changes the level as on a real amp): it measures
  the system as loaded (the stock system `system` names, else the config
  as it first played) with the load in use, off the audio thread, one
  measurement at a time, each side's latest request only (a newer one
  replaces it and cancels it if it runs; a result no side wants any more
  is dropped), and remembers the last 64 results. A value belongs to what
  it was measured for (system, load, rate). During playback, a new
  uncached path can wait while the previous calibrated path keeps playing.
  New edits replace the waiting path. A cached path can start its
  handover immediately. After a failed measurement or five seconds of
  waiting, the replacement uses 0 dB correction on sides with no
  result. Any later result reaches only the chains built for its key,
  with no rebuild. A correction ramps in dB over 500 ms when it raises
  the level and 100 ms when it lowers it. Target corrections stay within
  +-30 dB.
  Same-system load edits use the ordinary chain crossfade when the
  paths are latency-aligned and can warm up in parallel. When both loads
  calibrate to unity, there is no extra level transition. If a correction
  is capped, the incoming side starts from the residual level predicted
  by the outgoing side's live correction and the two keyed measurements.
  On an A/B pair this accounts for each side's match trim. The starting
  gain can lie outside the target cap to preserve the reference level.
  A load released without a result starts at a conservative correction of
  at most -20 dB and ramps toward 0 dB. A later result retargets the same
  gain. Both A/B sides advance their own correction on the mix clock,
  including the unselected side. A superseding request freezes the old
  correction while its replacement waits. System or preset changes use
  the normal DAC-headroom transition. Unequal latency or limited processor
  budget can call for the ordinary short fade out and in.
  `Status.load_calibration` reports each requested side's correction
  (`load_calibration_db`, 0 while pending or if unmeasurable) and whether
  its measurement is pending (`load_calibration_pending`).
  `Status.load_calibration_held_generation` identifies the config edit
  waiting for a result and is omitted once its chain is queued for
  handover. A side can still be pending after the hold times out.
  The readout and spectrum for the requested system use its keyed
  correction. An A/B pair uses each side's own calibration. Analytic
  matching adds A's calibration and subtracts B's from the built offset.
  Measured matching retains each side's calibration in the meter and
  removes the physical trim that reached the mix on that frame. Both
  calibrations advance on the mix clock. If an analytic update changes
  the physical trims as well, their ramps are scheduled to reach the mix
  together. The clip marker
  (`amp_clip_db`) is measured as before (the calibration moves the output
  level, not the drive). `harmonics_presets` provides
  fitted curve parts. `harmonics_circuit_presets` returns
  `{id, name, description, circuit}` for each reference circuit. The
  `circuit` is a `HarmonicsCircuitModel`, ready to use as an amplifier's
  circuit implementation. It contains `model`, optional `solver_rate`
  and optional `input_network`. A tube swap brings the new tube's
  operating point for its role from
  [the tube point catalog](../../crates/protocol/catalog/harmonics_tube_points.json)
  (protocol: `se_tube_point`, `line_tube_point`, `with_tube`): the app
  sends the swapped tube together with that point (a SET driver or power
  stage: `plate_v`, `bias_v` and, with cathode parts, its cathode
  resistor; a line stage's gain triode: `plate_ohm` and `cathode_ohm`).
  No new field: an operating point that cuts a tube off is still refused
  with that reason. The amplifier device and graph define
  the active model, jacks and connections. CLI commands live under
  `avdsp ctl harmonics`.

  `harmonics_readout {config?, sweep?, sweep_freq_hz?, sweep_level_dbfs?}`
  measures the loaded playback path and reports peak gain, level against
  Harmonics off (`level_vs_off_db`: the loudness change on pink noise played
  30 dB down with the volume fully up, the volume taken out; what the A/B
  match counts), distortion, and optional sweeps. The level probe uses the
  same output rate as the other measurements. Fitted sag and bias are applied for the
  `under_load` sweep. Circuit tones run with their physical supplies.
  Device diagnostics use the device array index. `harmonics_spectrum
  {config?, freq_hz, level_dbfs, traces?}` runs the same path. The default
  `stage` trace measures the whole wiring. A `device` trace names the
  device ID and may set `isolated` to drive that device at its input
  reference with its routed load attached. The analyser works off the audio
  thread. All lines share the same coherent tone and FFT spacing
  (`bin_hz`, about 0.7 Hz at common output rates, with shorter frames on
  tape paths). Each line's `levels_db` and `levels_lo_db` are the highest
  and lowest bin over each plotted point's span. With `range_hz: [low,
  high]` the call returns `HarmonicsSpectrumBins` instead: each line's
  per-bin levels over that range (DC left out, at most 8192 bins from the
  low end, the first at `first_bin * bin_hz`), drawn as the plotted points
  take them (the same noise draw per bin), for a zoomed plot. It reads the
  analyser's cache only and never simulates: a line no longer cached is
  `null` and the plotted points stand. The app asks after zoom or pan
  settles, once a plotted point would span more than a bin. Circuits, tape paths,
  slow input filters and modeled supply or bias dynamics use a 7-term
  Blackman-Harris window (`windowed`) after subtracting the frame's mean.
  The window is also used when the measured frame-boundary leakage exceeds
  a fixed −200 dBr threshold. Neither choice depends on the word or dither.
  Slow filter poles get a smooth onset and bounded extra settling before
  the rectangular measurements are made. The plotted
  noise is one fixed-seed draw per bin (four power averages). The dashed
  line, `floor_db`, is its mean power per FFT bin in dBr, including the
  window's noise bandwidth when used. Halving the bin width lowers the
  floor by 3 dB at the same window and word settings. The noise includes
  the output word and, below its own Nyquist, the source's TPDF-dithered
  word when `word.source_bits` is set (`word.source_rate_hz` is the stream's
  rate). Both come from the one
  stream on the active sink, as `Status::source_bits` does: the depth from
  MPRIS `native_bits` when the playing player's bus name matches that
  stream's binary or app name, else from an integer format of at most 24
  bits. THD+N counts both words. The live tap reads the complete path before the digital volume
  at the chain's end.

  **Live view.** `harmonics_live` → `HarmonicsLive` (fields and states in
  `ipc/harmonics/live.rs`): what the harmonics stage of the side playing (A, or B during an
  A/B comparison; when only the side not heard has a stage, that side's,
  since both sides run) does to the music playing now. `state` is `playing`
  normally, else `waiting`, `idle`, `off`, `silent` or `hidden` (see
  `HarmonicsLiveState`). The latest frame wins: clients poll it a few times a
  second and compare `seq`. Each call keeps the analysis on for 3 s
  (`HARMONICS_LIVE_HOLD_MS`); while nobody calls nothing is analysed, and the
  first call after a pause answers `waiting`. `hidden` means a blind test
  runs, so nothing is analysed; setting or clearing the mask drops what the
  analysis holds, and the first call after it starts afresh from `waiting`
  with `seq` 0. Both Layers and Circuit tap the whole Harmonics device
  path from its input (before the virtual Source) to its loaded output,
  before output headroom, the volume after Harmonics and limiting. The
  mono sum is taken at the output rate. Inside the tap: the Source voltage
  and its clip, the learned Source cut, device trims, the knob where it
  sits in the path (digital at the Source or a pot, with an A/B side's
  level offset when that side carries the knob) and, on a single chain,
  the load calibration at the path's end. An A/B pair applies its load
  calibration at the mix, outside the tap. Each block taps
  one side only, and a side or path change restarts the window. Every
  `interval_ms` (200 ms, doubled while one analysis takes over a quarter of
  it, up to 1.6 s; only the newest window counts) one Hann window is
  analysed. The headline numbers cover about the last second of music.
  `added_db` and `added_pct` measure the output difference relative to a
  gain-matched copy of the latency-aligned input. The difference includes
  frequency-dependent gain, phase changes, hum and distortion. Test-tone
  THD measures the harmonic bins relative to the fundamental.
  `nonlinear_db` measures the AC residual relative to a quiet linear
  prediction for that same window. An off-thread impulse measurement of
  the applied path, at the level the tapped stage played (with A/B on, its
  side's level offset included when the side carries the knob) and at its
  learned Source cut, supplies the prediction's magnitude and phase; the
  prediction is scaled by the load calibration the tap carries (1 on an
  A/B side). None of these gains reads as nonlinear. The response and the measured
  output both pass the same 10 Hz high-pass (2nd order) first, so an amp's
  sub-audio settling (a DC servo, a large feedback capacitor) neither
  blocks the response nor reads as distortion. The
  residual includes distortion, level-dependent gain and hum above 10 Hz.
  The field is absent until a matching response and a continuous input
  window at settled settings are available (a knob, Source cut or load
  calibration ramp anywhere in the window suppresses it); a response that
  exceeds the probe's settling budget is measured again after 2 s.
  `nonlinear_spectrum` is the same residual by frequency on the music's log
  grid in absolute dBFS. `added` retains the full output difference spectrum.
  `level_change_db` is the output's gain fitted on the input over the
  quiet prediction's gain fitted the same way (same windows, same
  estimator), through about the last second: a linear path reads 0 dB at
  any volume, compression and sag read below. It is absent when the newest
  window has no prediction. `linear_gain_db` is the layers' nominal
  small-signal gain. `drive_vs_sweep_db` is the tapped drive against the
  readout sweeps' (the master knob alone when it sits inside the path, 0 dB
  when the volume plays after Harmonics): an A/B side's in-path level
  offset less the learned Source cut. Away from 0, an estimate read off the
  sweeps at the music's level (the app's live Gm) does not apply.
  `parts` splits the added content by order or parity
  where the static curve can be evaluated, else reports the total with a note
  for memory-bearing layers or a loaded output filter. Several even orders share the stage's one DC
  blocker, so their split is an estimate just after a level change in deep
  bass while their total stays exact. `BAD_STATE` without the audio
  engine. CLI: `avdsp ctl harmonics`; its `--help` has the layer, tilt, sag,
  bias, output, load and volume position options.

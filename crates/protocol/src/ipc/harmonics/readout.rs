//! Harmonic readouts: spectrum, aliasing, clipping and drive.

use super::*;

/// The result of [`Call::HarmonicsReadout`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsReadout {
    /// When present, the small-signal gain is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub small_signal_failure: Option<String>,
    /// When present, the reference level is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub level_failure: Option<String>,
    /// Output rate the stage was built at, Hz.
    pub rate_hz: f64,
    /// Internal solver rate of the built circuit, Hz. Present in Circuit mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub solver_rate_hz: Option<f64>,
    /// Level against Harmonics off, dB, with the volume taken out: the
    /// stage's loudness change on music (BS.1770 on pink noise) in its
    /// small-signal range. What A/B level matching counts for the stage.
    pub level_vs_off_db: f64,
    /// Certified worst-case peak gain for inputs within full scale, dB:
    /// how far over 0 dBFS the stage can take a full-scale input (the stage
    /// plays at its natural level; the limiter and the output headroom
    /// handle what goes over).
    pub peak_gain_db: f64,
    /// Gain for small signals, dB.
    pub small_signal_gain_db: f64,
    /// Aliasing measured at `rate_hz`: what a 0 dBFS tone near 20 kHz
    /// folds back into the audio band through the whole stage.
    pub aliasing: HarmonicsAliasing,
    /// Layers that are not band-limited and alias significantly into the
    /// audio band at `rate_hz` (tape hysteresis below 4×, 176.4 kHz), with
    /// the rate each needs (empty, and left out, when none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<HarmonicsCleanRate>>", optional))]
    pub below_clean_rate: Vec<HarmonicsCleanRate>,
    /// Layers whose bias shift was cut short of its depth, so the bound
    /// keeps the peak gain within 1 dB of the static curve's (strong
    /// high-order curves; empty, and left out, when none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<HarmonicsBiasLimit>>", optional))]
    pub bias_limited: Vec<HarmonicsBiasLimit>,
    /// Layers driven past their edge (a drive above 0 dB): where they start
    /// to clip and how they are oversampled at `rate_hz` (empty, and left
    /// out, when none). The sweeps reach past the edge from that level up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<HarmonicsClipping>>", optional))]
    pub clipping: Vec<HarmonicsClipping>,
    /// Sine readouts: 1 kHz and 40 Hz at 0 and −18 dBFS. With sag or bias
    /// on, these, `sweep` and `freq_sweep` are the static curves (envelopes
    /// at rest, as a quiet passage or the onset of a loud one hears them).
    pub points: Vec<HarmonicsReadoutPoint>,
    /// With `sweep`: 1 kHz then 40 Hz, each at −40..=0 dBFS in 2 dB steps
    /// (empty, and left out, otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<HarmonicsReadoutPoint>>", optional)
    )]
    pub sweep: Vec<HarmonicsReadoutPoint>,
    /// With `sweep`: harmonics against frequency, steady state in closed
    /// form at `rate_hz` (simulated with a hysteresis layer): 0 then
    /// −18 dBFS, each at the 31 third-octave frequencies from 20 Hz to
    /// 20 kHz, or every third of them (octave steps) with a hysteresis layer
    /// (empty, and left out, otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<HarmonicsReadoutPoint>>", optional)
    )]
    pub freq_sweep: Vec<HarmonicsReadoutPoint>,
    /// With `sweep` and a layer with sag or bias on: the level sweep under
    /// load, simulated with the envelopes settled on each steady sine (the
    /// same tones as `sweep`, or every other level with slow layers; empty,
    /// and left out, otherwise).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<Vec<HarmonicsReadoutPoint>>", optional)
    )]
    pub under_load: Vec<HarmonicsReadoutPoint>,
    /// The output stage's response, load and fit (left out without an
    /// enabled output stage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output_stage: Option<OutputStageReadout>,
    /// The load used by the active circuit. Its loaded response is the
    /// fundamental gain in `freq_sweep`, measured through playback's solver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub circuit_load: Option<String>,
    /// With the drive following the master volume: where it puts the layers
    /// at the volume the readout was taken at (left out when it is off).
    /// Every other field is read there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub drive_follow: Option<HarmonicsDriveReadout>,
    /// With amp protection on: the volume from which it acts, dB (where a
    /// full-scale source reaches the amp's rails, less a margin). Left out
    /// when protection is off or the amp does not clip with the volume up
    /// to 0 dB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub amp_protection_db: Option<f64>,
    /// A wired path with a volume point: the volume at which a full-scale
    /// source reaches the amp's clip on the built path, its gain switch
    /// included, dB (above 0 dB: it does not clip on the knob), with
    /// protection off or on. Left out without a volume point or when the
    /// amp does not compress by then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub amp_clip_db: Option<f64>,
    /// Loaded clip calibration, independent of the mono distortion grids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub clip_probe: Option<HarmonicsClipProbe>,
    /// Each active custom circuit on the path, in path order: its own
    /// solver figures at its output jack (empty, and left out, without
    /// one).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<CustomCircuitReadout>>", optional))]
    pub custom_circuits: Vec<CustomCircuitReadout>,
    /// The readout is of the revision playing while a live custom circuit
    /// edit settles ([`crate::ipc::Status::custom_circuit_edit`] pending or
    /// lanes swapping): read it again once it has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub stale: bool,
}

/// Result of `harmonics_readout` with `clip_only`. Skips the distortion
/// grids, alias tests and loudness render while adjusting sensitivity.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsClipReadout {
    pub rate_hz: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub amp_clip_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub clip_probe: Option<HarmonicsClipProbe>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub stale: bool,
}

/// Outcome of the knob sweep, independent of any fixed upstream compression.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsClipStatus {
    /// The threshold is in `HarmonicsReadout.amp_clip_db`.
    Crossing,
    /// The sweep finished without reaching 0.5 dB compression.
    NoCrossing,
    /// The probe could not establish a reliable result.
    Unavailable,
    /// The master volume is after Harmonics.
    FixedDrive,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsClipProbe {
    pub status: HarmonicsClipStatus,
    pub rate_hz: f64,
    /// Channels driven together with the same tone.
    pub channels: u32,
    /// Loaded 1 kHz transfer gain at -40 dBFS with the knob fully open,
    /// protection off and output compensation included, in dB. Excludes
    /// the daemon's asynchronous load correction so trials are comparable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub quiet_gain_db: Option<f64>,
    /// Maximum cumulative 1 kHz compression before the knob at full input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub upstream_compression_db: Option<f64>,
    /// First identifiable device reaching 0.5 dB before the knob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub upstream_device: Option<String>,
    /// First device where the full-input path with the knob fully open
    /// reaches 0.5 dB compression. Omitted for an inseparable solver pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub first_compression_device: Option<String>,
    /// Full-input 1 kHz measurements in signal order, omitting pairs
    /// with a single solver and no independent measurement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<HarmonicsClipDevice>>", optional))]
    pub devices: Vec<HarmonicsClipDevice>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsClipDevice {
    pub device: String,
    /// Peak after the input trim and sensitivity, volts.
    pub input_peak_v: f64,
    /// Loaded jack peak before any outgoing series resistor, volts.
    pub output_peak_v: f64,
    /// Cumulative fundamental loss from the source to this output, dB.
    pub compression_db: f64,
}

/// A custom circuit device's readout ([`HarmonicsReadout::custom_circuits`]),
/// measured at its output jack (a generic voltage tap: the path traced up
/// to the device) through playback's own path, cached by the circuit's
/// values, load and rate.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomCircuitReadout {
    pub device: String,
    /// The solver rate it runs at, Hz.
    pub solver_rate_hz: f64,
    /// The fixed output ceiling the stage clamps to, V.
    pub ceiling_v: f64,
    /// The output at rest, V.
    pub rest_v: f64,
    /// Signed harmonics at the readout points (1 kHz and 40 Hz at 0 and
    /// −18 dBFS at the path's input).
    pub signed: Vec<CustomSignedPoint>,
    /// The solver over those tones.
    pub solver: CustomSolverCounts,
    /// Ticks whose input was limited during the readout tones, bounded mode only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub bounded_ticks: Option<u64>,
    /// Largest input reduction over those test tones, in dB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub peak_attenuation_db: Option<f64>,
    /// What the stock circuits' internal meters (rails, bias, plate
    /// currents) read for a custom circuit: "Stock internal meters
    /// unavailable."
    pub internal_meters: String,
}

/// One readout point of a custom circuit ([`CustomCircuitReadout::signed`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomSignedPoint {
    /// When present, the measurement is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub failure: Option<String>,
    /// Sine peak level at the path's input, dBFS.
    pub input_dbfs: f64,
    pub freq_hz: f64,
    /// H2..=H15 relative to the fundamental, linear and signed: the part
    /// in phase with the fundamental's own phase times the order
    /// (positive: in phase, as a rising static curve makes it; negative:
    /// inverted). 0 above Nyquist.
    pub signed: [f64; crate::HARMONICS_READOUT_ORDERS],
}

/// A custom circuit's solver counts over its readout tones
/// ([`CustomCircuitReadout::solver`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CustomSolverCounts {
    /// Solver ticks solved by the full step and by the half-step pair.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub full: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub halves: u64,
    /// Ticks without output (no convergence, no credit).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub failed: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub skipped: u64,
    /// Faults (fade, restore, recover).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub faults: u64,
    /// Device evaluations per tick, on average and at most.
    pub mean_evals: f64,
    pub max_evals: u32,
}

/// [`HarmonicsReadout::drive_follow`]: the drive offset at one master
/// volume.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsDriveReadout {
    /// The master volume the readout was taken at, dB.
    pub volume_db: f64,
    /// Its offset from the reference, dB: what the volume asks for (above 0
    /// it asks for the layers to run harder, below 0 softer).
    pub offset_db: f64,
    /// The offset the layers after the volume actually run at, dB: the
    /// requested one within the volume's reach (an individual layer may
    /// also sit at an end of its own range, `layers`).
    pub applied_db: f64,
    /// Whether the volume has taken the stage to its clipping edge: the
    /// Chebyshev layer with the least headroom is at its curve's edge or
    /// past it, clipping the way its device does (louder clips harder; a
    /// linked output transformer stays at the edge). It is the layers' own
    /// headroom that decides, not where the volume's range ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub at_limit: bool,
    /// Each enabled layer at that offset, in config order.
    pub layers: Vec<HarmonicsDriveLayer>,
}

/// One layer at a drive offset ([`HarmonicsDriveReadout`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsDriveLayer {
    /// Its index in the config's layers.
    pub layer: u32,
    /// The offset it runs at, dB: the stage's shared one, held within the
    /// layer's range (0 for a layer that keeps its configured drive at every
    /// volume).
    pub offset_db: f64,
    /// A Chebyshev layer's drive at that offset, dB (left out for the other
    /// kinds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub drive_db: Option<f64>,
    /// Whether the layer is held at the top or the floor of its range
    /// (always false for a layer that does not follow the volume).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub held: bool,
}

/// What an output stage fit's phase is held to
/// ([`OutputStageReadout::phase_reference`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OutputPhaseReference {
    /// The circuit's own phase (88.2 kHz and up, where the response above
    /// the band allows it).
    #[default]
    Circuit,
    /// The minimum phase of the realised magnitude on the digital axis: the
    /// circuit's magnitude through 20 kHz, a bounded continuation to
    /// Nyquist (below 88.2 kHz, or where the circuit's phase would need a
    /// response above the band's ceiling).
    MinimumPhase,
}

/// [`HarmonicsReadout::output_stage`]: the output network into its load as
/// the stage realises it at the readout's rate. The curves share
/// `freqs_hz` (log spaced from 10 Hz to 40 kHz or Nyquist, whichever is
/// lower).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputStageReadout {
    pub freqs_hz: Vec<f32>,
    /// The realised filter's response, dB (normalised: 0 dB is the midband
    /// level).
    pub response_db: Vec<f32>,
    /// The circuit's response it is fitted to, dB (normalised).
    pub target_db: Vec<f32>,
    /// The load's impedance: magnitude, ohms, and phase, degrees.
    pub load_ohm: Vec<f32>,
    pub load_deg: Vec<f32>,
    /// The amp's output impedance as the load sees it, ohms.
    pub source_ohm: Vec<f32>,
    /// The divider's midband level before normalisation, dB (what the
    /// output impedance into the load costs; not applied).
    pub reference_db: f64,
    /// The fit's largest error over 20 Hz to 20 kHz: magnitude against the
    /// circuit, dB, and phase against `phase_reference`, degrees.
    pub fit_error_db: f64,
    pub fit_error_deg: f64,
    /// What `fit_error_deg` is measured against (absent: `circuit`).
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(as = "Option<OutputPhaseReference>", optional))]
    pub phase_reference: OutputPhaseReference,
    /// The realised response above the band against its ceiling, dB: the
    /// largest of `realised − min(target + 1 dB, the largest in-band gain
    /// + 1 dB)` from 20 kHz to Nyquist (0 or below: within it).
    pub above_band_db: f64,
    /// Poles of the realised filter.
    pub poles: u32,
    /// `nominal_ohm / |Z_out(1 kHz)|` (`null`: no output impedance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub damping_factor: Option<f64>,
    /// The output stage's share of the stage's peak gain, dB (`20 log10` of
    /// its filter's L1 norm; the stage's `peak_gain_db` includes it).
    pub peak_gain_db: f64,
}

/// [`HarmonicsReadout::aliasing`]: the stage's output for a full-scale
/// (0 dBFS) sine at `tone_hz` (about 20 kHz, the top of the audio band),
/// in steady state at the readout's rate, measured across the whole
/// spectrum (every order, cross terms of series layers and tape layers
/// included). Every partial landing in 20 Hz..=20 kHz other than the tone
/// itself is aliasing: the tone's own harmonics all lie above 20 kHz.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsAliasing {
    /// When present, the measurement is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub failure: Option<String>,
    /// The test tone, Hz.
    pub tone_hz: f64,
    /// Every alias in 20 Hz..=20 kHz together (power sum), dB relative to
    /// the tone's fundamental out (-200: none).
    pub level_db: f64,
    /// Where the loudest alias lands, Hz (0 when there is none).
    pub worst_hz: f64,
    /// The loudest alias, dB relative to the fundamental (-200: none).
    pub worst_db: f64,
    /// Whether `level_db` is above the warning threshold (-60 dBc).
    pub warn: bool,
}

/// One entry of [`HarmonicsReadout::below_clean_rate`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsCleanRate {
    /// Index of the layer in the config's `layers`.
    pub layer: u32,
    /// Lowest output rate at which it runs clean, Hz.
    pub clean_rate_hz: f64,
}

/// One entry of [`HarmonicsReadout::clipping`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsClipping {
    /// Index of the layer in the config's `layers`.
    pub layer: u32,
    /// The input level where the stage reaches its edge, dBFS (minus its
    /// drive): louder peaks clip the way its device does.
    pub onset_dbfs: f64,
    /// Its oversampling factor at the readout's rate (1: none).
    pub oversampling: u32,
    /// The samples it delays the stage by (0 without oversampling).
    pub latency_frames: u32,
}

/// One entry of [`HarmonicsReadout::bias_limited`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsBiasLimit {
    /// Index of the layer in the config's `layers`.
    pub layer: u32,
    /// Its bias depth as applied (the layer's `depth × amount`).
    pub depth: f64,
    /// The operating point the bias may reach (same sign, smaller).
    pub reach: f64,
}

/// One sine readout of [`HarmonicsReadout`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsReadoutPoint {
    /// When present, the measurement is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub failure: Option<String>,
    /// Sine peak level, dBFS.
    pub input_dbfs: f64,
    pub freq_hz: f64,
    /// THD (H2..=H15 below Nyquist at the readout's rate) relative to the
    /// fundamental, dB (−200 = none).
    pub thd_db: f64,
    /// GedLee metric Gm of the equivalent static curve at this level (the
    /// same orders as `thd_db`).
    pub gedlee_gm: f64,
    /// H2..=H15 relative to the fundamental, dB (−200 = none, or above
    /// Nyquist: listed in `aliased` instead).
    pub harmonics_db: [f64; crate::HARMONICS_READOUT_ORDERS],
    /// Orders up to H15 above Nyquist at the readout's rate, folded to the
    /// frequency they land on (not harmonics of the tone, so left out of
    /// `harmonics_db` and `thd_db`; empty, and left out, when none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<HarmonicsAlias>>", optional))]
    pub aliased: Vec<HarmonicsAlias>,
    /// The fundamental out over in, dB: the stage's gain for this sine
    /// (its small-signal gain, the odd orders' compression, and with tilt its
    /// change with frequency).
    pub gain_db: f64,
}

/// One entry of [`HarmonicsReadoutPoint::aliased`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsAlias {
    pub order: u32,
    /// Where it lands after folding at the readout's rate, Hz.
    pub freq_hz: f64,
    /// Its level relative to the fundamental, dB.
    pub level_db: f64,
}

/// What one line of [`Call::HarmonicsSpectrum`] runs the tone through.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HarmonicsSpectrumTrace {
    /// The whole stage (what plays).
    Stage,
    /// A graph device, observed in the path or driven at its own nominal input.
    Device { device: String, isolated: bool },
    /// One layer alone (index in `layers`, applied even when disabled), fed
    /// the clean tone.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Layer { layer: u32 },
    /// In series: the chain up to and including this layer (its active
    /// layers), as the next layer receives it.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    After { layer: u32 },
}

/// The words a [`HarmonicsSpectrum`]'s floor and THD+N assume: the engine's
/// output word (`chain.output`, bits capped at the device format) and, when
/// known, the playing source's.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSpectrumWord {
    /// Bit depth the dither targets.
    pub bits: u32,
    pub dither: crate::DitherKind,
    /// The playing source's integer bit depth when known
    /// ([`crate::ipc::Status::source_bits`]): its own TPDF-dithered word
    /// noise rides on the tone. Absent: unknown or float, left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub source_bits: Option<u32>,
    /// The playing source's own rate, Hz, when known: its noise fills only
    /// up to half of it. Absent: the output rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub source_rate_hz: Option<u32>,
}

/// The result of [`Call::HarmonicsSpectrum`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSpectrum {
    /// Output rate the stage ran at, Hz.
    pub rate_hz: f64,
    /// The tone as run (coherent with the window), Hz.
    pub freq_hz: f64,
    pub level_dbfs: f64,
    /// FFT bin spacing in Hz, shared by all traces, including windowed lines.
    pub bin_hz: f64,
    pub word: HarmonicsSpectrumWord,
    /// The plotted points' frequencies, Hz (log spaced from 10 Hz to
    /// Nyquist), shared by every line's `levels_db`.
    pub freqs_hz: Vec<f32>,
    /// One per requested trace, in order.
    pub lines: Vec<HarmonicsSpectrumLine>,
}

/// The result of [`Call::HarmonicsSpectrum`] with `range_hz`: each line's
/// per-bin levels over the range, for a zoomed plot.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSpectrumBins {
    /// As [`HarmonicsSpectrum`]: the output rate, the tone as run and the
    /// bin spacing, Hz.
    pub rate_hz: f64,
    pub freq_hz: f64,
    pub bin_hz: f64,
    /// The first bin's index: entry `i` is at `(first_bin + i) · bin_hz`.
    pub first_bin: u32,
    /// One per requested trace, in order: each bin as the plotted points
    /// take it, dB relative to the fundamental (the same noise draw, so
    /// the floor holds still on zoom). `None`: the line is not cached (the
    /// call never simulates), keep the plotted points.
    pub lines: Vec<Option<Vec<f32>>>,
}

/// One line of [`HarmonicsSpectrum`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSpectrumLine {
    /// When present, the measurement is unavailable. Ignore its numerical placeholders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub failure: Option<String>,
    pub trace: HarmonicsSpectrumTrace,
    /// The fundamental out over in, dB.
    pub gain_db: f64,
    /// Every harmonic below Nyquist (any order), power sum, dB relative to
    /// the fundamental (−200: none).
    pub thd_db: f64,
    /// Everything but the fundamental in 20 Hz..=20 kHz (harmonics and
    /// aliases) plus the words' dither and rounding noise in that band (the
    /// output's, flat TPDF assumed for the shaped kinds, whose noise sits
    /// mostly above the band: an upper bound; and the source's when known),
    /// dB relative to the fundamental.
    pub thd_n_db: f64,
    /// The words' mean noise per FFT bin, dB relative to the fundamental.
    /// The dashed line includes the output word, the source word when
    /// known, and the taper's noise bandwidth when `windowed`. Above the
    /// source's Nyquist, only the output word contributes to the plot.
    pub floor_db: f64,
    /// The plot uses a 7-term Blackman-Harris window after subtracting the
    /// frame's mean. Chosen from the trace's modeled state or measured
    /// frame-boundary leakage, independently of the output and source words.
    /// Absent: the plot is unwindowed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub windowed: bool,
    /// The spectrum as an analyser shows it at `freqs_hz`, dB relative to
    /// the fundamental: each bin plus one draw of the words' noise
    /// (`floor_db` mean, four averages, the same draw on every line and
    /// call), highest bin over each point's span. Where a span holds no bin:
    /// exact, the noise interpolated in dB between the bins around it (a
    /// coherent order stays on its one point); windowed, the whole spectrum
    /// interpolated. DC is left out.
    pub levels_db: Vec<f32>,
    /// As `levels_db`, the lowest bin over each point's span: the bottom of
    /// the noise band (equal to `levels_db` where a span holds no bin).
    pub levels_lo_db: Vec<f32>,
    /// Orders H2..=H64 above −200 dB, where they land.
    pub peaks: Vec<HarmonicsSpectrumPeak>,
    /// One cycle of the output in steady state, 512 samples (the input
    /// is `10^(level_dbfs/20) · cos(2π i / 512)`), full scale 1.
    pub wave: Vec<f32>,
}

/// One entry of [`HarmonicsSpectrumLine::peaks`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSpectrumPeak {
    pub order: u32,
    /// Where it lands (folded when above Nyquist), Hz.
    pub freq_hz: f64,
    /// Relative to the fundamental, dB.
    pub level_db: f64,
    /// Above Nyquist: folded back to `freq_hz`.
    pub aliased: bool,
}

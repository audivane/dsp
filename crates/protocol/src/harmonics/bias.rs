//! Bias, supply and crossover distortion settings.

use super::*;

/// Crossover of a Chebyshev layer ([`HarmonicsCrossover`]): largest amount
/// of feedback around the stage, dB.
pub const CROSSOVER_MAX_FEEDBACK_DB: f64 = 80.0;
/// Crossover: range of the loop's corner (where its gain starts to fall), Hz.
pub const CROSSOVER_MIN_LOOP_HZ: f64 = 1.0;
pub const CROSSOVER_MAX_LOOP_HZ: f64 = 200_000.0;
/// Crossover: largest idle setting (power laws: the overlap, 1 = the edge of
/// class A; exponential law: the emitter resistors' quiescent drop over the
/// thermal voltage).
pub const CROSSOVER_MAX_IDLE: f64 = 8.0;

/// Bias shift of a Chebyshev layer: largest operating point, fraction of
/// full scale (either sign).
pub const HARMONICS_BIAS_MAX_DEPTH: f64 = 0.25;
/// How a push-pull stage is biased.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BiasClass {
    /// Both halves conduct over the whole swing: no crossover.
    A,
    /// Both conduct around the crossing (the idle setting), one at a time
    /// beyond.
    #[default]
    Ab,
    /// Each half conducts for its own half-wave only (idle near zero).
    B,
}

/// The output devices' law, for [`HarmonicsCrossover`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CrossoverLaw {
    /// Tubes: plate current about the 3/2 power of the grid drive.
    #[default]
    ThreeHalves,
    /// MOSFETs: drain current the square of the gate drive.
    Square,
    /// Bipolar emitter followers with emitter resistors: exponential.
    Exponential,
}

/// Crossover distortion of a push-pull stage: the error of the pair's
/// transfer at its bias against the same pair just in class A (whose
/// distortion the levels carry), reduced by the feedback's loop gain, which
/// falls with frequency (so the residue rises with it).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsCrossover {
    /// Bias class (A: none).
    pub class: BiasClass,
    /// The devices' law.
    #[serde(default)]
    pub law: CrossoverLaw,
    /// Class AB idle setting (0..=8): for the power laws the overlap where
    /// both halves conduct, fraction of the full-scale swing (1 = the edge
    /// of class A); for the exponential law the quiescent drop across each
    /// emitter resistor over the thermal voltage (1 = the textbook optimum,
    /// above it the gain peaks at the crossing). Class B ignores it.
    #[serde(default = "default_crossover_idle")]
    pub idle: f64,
    /// Global feedback around the stage: how far it lowers the gain and the
    /// distortion at low frequencies, `20 log10(1 + T0)` with `T0` the loop
    /// gain there, dB (0..=80; 0 = none).
    #[serde(default)]
    pub feedback_db: f64,
    /// Where the loop gain starts falling (6 dB/oct), Hz.
    #[serde(default = "default_crossover_loop_hz")]
    pub loop_hz: f64,
}

fn default_crossover_idle() -> f64 {
    0.5
}

fn default_crossover_loop_hz() -> f64 {
    10_000.0
}

impl HarmonicsCrossover {
    /// Whether it changes the sound (class AB or B).
    pub fn is_on(&self) -> bool {
        self.class != BiasClass::A
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            ("idle", self.idle, 0.0, CROSSOVER_MAX_IDLE),
            (
                "feedback_db",
                self.feedback_db,
                0.0,
                CROSSOVER_MAX_FEEDBACK_DB,
            ),
            (
                "loop_hz",
                self.loop_hz,
                CROSSOVER_MIN_LOOP_HZ,
                CROSSOVER_MAX_LOOP_HZ,
            ),
        ];
        for (name, v, lo, hi) in checks {
            if !v.is_finite() || !(lo..=hi).contains(&v) {
                return Err(format!(
                    "crossover.{name} must be between {lo} and {hi} (got {v})"
                ));
            }
        }
        if self.class == BiasClass::Ab && self.idle <= 0.0 {
            return Err("crossover.idle must be above 0 in class AB (0 is class B)".into());
        }
        Ok(())
    }
}

/// The supply behind a sag (where real power supplies differ).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsSupply {
    /// Solid-state rectifier into a reservoir capacitor.
    SolidState,
    /// Solid-state rectifier into a choke-input filter.
    SolidStateChoke,
    /// Tube rectifier (its own plate resistance and drop) into a reservoir
    /// capacitor.
    TubeRectifier,
    /// Tube rectifier into a choke-input filter.
    TubeRectifierChoke,
    /// Regulated rail: no sag.
    Regulated,
}

impl HarmonicsSupply {
    /// Every kind, in the editor's order.
    pub const ALL: [Self; 5] = [
        Self::SolidState,
        Self::SolidStateChoke,
        Self::TubeRectifier,
        Self::TubeRectifierChoke,
        Self::Regulated,
    ];

    /// Typical `(depth_db, attack_ms, release_ms)` of this supply under a
    /// class AB power stage, idle to full output current.
    ///
    /// - Capacitor input, solid-state rectifier: the rail falls about 7 %
    ///   (winding resistance plus peak charging of the reservoir: 0.6 dB);
    ///   it falls with the reservoir against the source resistance (tens of
    ///   ohms on a few hundred uF: about 20 ms) and recovers more slowly,
    ///   recharged only near the mains peaks (about 100 ms).
    /// - Choke input: the choke holds the current steady, so only the DC
    ///   resistances drop (about 3 %: 0.25 dB), and the LC filter answers
    ///   more slowly (tens of ms both ways).
    /// - Tube rectifier: its plate resistance (a few hundred ohms) and its
    ///   current-dependent drop add to the winding's (about 15 % with a
    ///   capacitor input: 1.4 dB; about 8 % with a choke: 0.7 dB), with
    ///   the slower recovery that gives such amps their swell.
    /// - Regulated: 0.
    pub fn typical(self) -> (f64, f64, f64) {
        match self {
            Self::SolidState => (0.6, 20.0, 100.0),
            Self::SolidStateChoke => (0.25, 40.0, 80.0),
            Self::TubeRectifier => (1.4, 30.0, 250.0),
            Self::TubeRectifierChoke => (0.7, 40.0, 200.0),
            Self::Regulated => (0.0, 20.0, 100.0),
        }
    }
}

/// A pentode's screen supply ([`HarmonicsSag::screen`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsScreen {
    /// Screen voltage drop at full output current, dB (0..=6; 0 = off).
    /// Its detector is the square of the grid swing (screen current rises
    /// steeply toward full swing).
    pub depth_db: f64,
    /// Its time constants, ms (0.1..=10000): the dropping resistor on the
    /// screen's capacitor, the same both ways.
    pub attack_ms: f64,
    pub release_ms: f64,
}

impl Default for HarmonicsScreen {
    /// A screen fed through about 1 kOhm on 47 uF: 7 % at full power (screen
    /// current from about 5 to 25 mA), 47 ms.
    fn default() -> Self {
        Self {
            depth_db: 0.6,
            attack_ms: 47.0,
            release_ms: 47.0,
        }
    }
}

/// Bias shift of a Chebyshev layer: the operating point on the curve moves
/// with the music; the curve is read around it (its value and slope there
/// removed), so the even/odd balance changes, never the small-signal level.
/// The reach can be cut short where strong high-order curves would raise
/// the peak gain too much (`bias_limited` in the readout).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsBias {
    /// Operating point at full shift, fraction of full scale
    /// (-0.25..=0.25; 0 = off; the sign picks the side, below 0 toward
    /// cutoff).
    pub depth: f64,
    /// Envelope attack and release time constants, ms (0.1..=10000; a
    /// cathode bias's: its resistor on its bypass capacitor).
    pub attack_ms: f64,
    pub release_ms: f64,
    /// How the stage is biased (`null`: cathode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub kind: Option<HarmonicsBiasKind>,
    /// The stage's tubes (`null`: single-ended).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub topology: Option<HarmonicsTopology>,
}

/// How a stage's tubes are arranged, for a bias shift.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsTopology {
    /// One tube: a shifted operating point reads the curve off-centre, so it
    /// adds even harmonics.
    #[default]
    SingleEnded,
    /// A balanced push-pull pair: both halves shift together and the output
    /// is their difference, so a common shift keeps it odd (it moves the odd
    /// harmonics only); the curve's even terms (the pair's mismatch) are read
    /// unshifted at the same rail (sag still moves them).
    PushPull,
}

/// How a stage is biased (where real stages differ).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsBiasKind {
    /// Cathode (self) bias: the average current under drive raises the
    /// cathode voltage, so the operating point moves (toward cutoff in a
    /// class AB stage) with an envelope of the effective grid swing, and it
    /// follows the rail as it sags (self-adjusting).
    #[default]
    Cathode,
    /// Fixed bias from its own supply: drive does not move it, but a
    /// sagging rail leaves the fixed grid voltage relatively further out,
    /// so the operating point moves by the depth at the full sag (toward
    /// cutoff, below 0: about (10^(D/20) - 1) of the bias voltage, D the
    /// sag in dB, in units of full scale). Acts only with sag.
    Fixed,
}

impl Default for HarmonicsBias {
    fn default() -> Self {
        Self::new(0.1, 300.0, 2_000.0)
    }
}

impl HarmonicsBias {
    /// A cathode bias shift of `depth` with its envelope.
    pub fn new(depth: f64, attack_ms: f64, release_ms: f64) -> Self {
        Self {
            depth,
            attack_ms,
            release_ms,
            kind: None,
            topology: None,
        }
    }

    /// How the stage is biased (cathode when unset).
    pub fn bias_kind(&self) -> HarmonicsBiasKind {
        self.kind.unwrap_or_default()
    }

    /// The stage's tubes (single-ended when unset).
    pub fn topology(&self) -> HarmonicsTopology {
        self.topology.unwrap_or_default()
    }

    /// Whether it is a balanced push-pull pair.
    pub fn push_pull(&self) -> bool {
        self.topology() == HarmonicsTopology::PushPull
    }

    /// Whether it changes the sound (depth not 0).
    pub fn is_on(&self) -> bool {
        self.depth != 0.0
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let d = self.depth;
        if !d.is_finite() || d.abs() > HARMONICS_BIAS_MAX_DEPTH {
            return Err(format!(
                "bias.depth must be between -{HARMONICS_BIAS_MAX_DEPTH} and {HARMONICS_BIAS_MAX_DEPTH} (got {d})"
            ));
        }
        check_envelope("bias", self.attack_ms, self.release_ms)
    }
}

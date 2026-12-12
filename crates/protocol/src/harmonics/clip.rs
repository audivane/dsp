//! Chebyshev clipping: devices, clip blocks and blocking curves.

use super::*;

/// Clip curve of a Chebyshev layer ([`HarmonicsClip`]): largest further
/// swing past the edge before the limit, full-scale input units.
pub const CLIP_MAX_HEADROOM: f64 = 8.0;
/// Clip curve: knee hardness range (1 soft, 32 nearly a hard corner).
pub const CLIP_MIN_KNEE: f64 = 1.0;
pub const CLIP_MAX_KNEE: f64 = 32.0;
/// Clip curve: grid-current onset width range, full-scale input units.
pub const CLIP_MIN_ONSET: f64 = 0.001;
pub const CLIP_MAX_ONSET: f64 = 1.0;
/// Clip curve: blocking and recovery time constant range, ms.
pub const CLIP_MIN_MS: f64 = 0.01;
pub const CLIP_MAX_MS: f64 = 10_000.0;
/// A Chebyshev layer: the static curve `x + Σ a_k (T_k(x) − T_k(0))` with
/// `|a_k|` the levels and the signs, read at the drive's operating point
/// (renormalised so a full-scale sine keeps a unit fundamental), its terms
/// scaled by `amount`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ChebyshevLayer {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Preset this layer started from (`null`: built by hand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    /// Levels of H2..=H9 relative to the fundamental for a sine at the
    /// reference point (drive 0 dB, amount 1: a 0 dBFS sine), dB
    /// (-120..=-20); `null` = that order off.
    pub levels_db: [Option<f64>; HARMONICS_ORDERS],
    /// Sign of each order's term, H2..=H9.
    #[serde(default = "default_harmonic_signs")]
    pub signs: [HarmonicSign; HARMONICS_ORDERS],
    /// Flip every even order's sign (which half-wave is flattened).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub invert_even: bool,
    /// Where a 0 dBFS sine sits on the curve, dB from the reference
    /// (-40..=24): lower drive moves down the curve, H_k falling by about
    /// (k − 1) dB per dB; above 0 dB the stage is driven past its edge and
    /// clips ([`Self::clip`]).
    #[serde(default)]
    pub drive_db: f64,
    /// Scale of the layer's distortion terms (0..=1).
    #[serde(default = "one")]
    pub amount: f64,
    /// Harmonic levels that change with frequency (`null`: flat, the
    /// levels hold at every frequency).
    // Boxed: the per-order overrides make it large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tilt: Option<Box<HarmonicsTilt>>,
    /// Supply sag: loud passages lower the stage's rail, which compresses
    /// its curve (`null` or depth 0: off; applied at `depth_db × amount`).
    /// The plate detector applies on its own supply. Screen sag is local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub sag: Option<HarmonicsSag>,
    /// Take the plate supply from another layer through a decoupling RC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub shared_supply: Option<HarmonicsSupplyLink>,
    /// Bias shift: sustained loud passages move the operating point on the
    /// curve, shifting the even/odd balance (`null` or depth 0: off;
    /// applied at `depth × amount`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bias: Option<HarmonicsBias>,
    /// The layer is the stage that drives the load: its distortion follows
    /// the output stage's load curve (`null` or exponent 0: it does not).
    /// Acts only with an enabled output stage; the response stays the
    /// output stage's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub load_law: Option<HarmonicsLoadLaw>,
    /// What the stage does past full scale, where a drive above 0 dB takes
    /// it: its device's clipping on each half-wave (`null`: a generic soft
    /// limit, [`HarmonicsClip::generic`]). Inside full scale the curve is
    /// the levels' (their small-signal view).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub clip: Option<HarmonicsClip>,
    /// Crossover distortion of a push-pull stage biased in class AB or B
    /// (`null` or class A: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub crossover: Option<HarmonicsCrossover>,
}

/// The device a [`HarmonicsClip`] stands for: the editor's defaults for its
/// curve past full scale (the engine reads only the curve).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ClipDevice {
    /// A generic soft limit.
    #[default]
    Generic,
    /// Triode: grid current on the positive half (soft, through the
    /// driver's source impedance), cutoff on the other.
    Triode,
    /// Pentode: grid current and the plate knee on the positive half,
    /// cutoff on the other.
    Pentode,
    /// Solid state with feedback: hard rail clip, sticking after it.
    SolidState,
    /// Class D: the modulator's limit (hard).
    ClassD,
}

/// One half-wave of a [`HarmonicsClip`]: past the edge (input `1 + t`,
/// `t >= 0`, on that side) the grid current first divides the input past
/// where it starts to conduct (`τ = t − t0 > 0`:
/// `v = t0 + r τ + (1 − r) w S(τ / w)`), then the output approaches its limit,
/// rising `s h S(v / h)` past its value at the edge (`s` the curve's slope
/// there, so value and slope are continuous), with
/// `S(z) = z / (1 + z^p)^(1/p)`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ClipSide {
    /// Further swing past the edge before the limit, full-scale input units
    /// (`h`, 0..=8; 0 = a corner at the edge).
    pub headroom: f64,
    /// Hardness of the limit's knee (`p`, 1..=32).
    pub knee: f64,
    /// Grid current: the part of the input past the edge that still reaches
    /// the device once the grid conducts (`r`, 0..=1; 1 = no grid current),
    /// the grid's resistance over the driver's source impedance plus it.
    #[serde(default = "one")]
    pub conduct: f64,
    /// Width of the grid current's onset (`w`), full-scale input units
    /// (0.001..=1).
    #[serde(default = "default_clip_onset")]
    pub onset: f64,
    /// How far past the edge the grid starts to conduct (`t0`), full-scale
    /// input units (0..=8; 0: at the edge, where a stage anchored at grid
    /// current's onset has it): the bias's distance from 0 V over the swing.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub conduct_from: f64,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

fn default_clip_onset() -> f64 {
    0.05
}

/// Blocking distortion: grid current charges the coupling capacitor
/// through the driver's source impedance, shifting the stage's bias toward
/// cutoff; the capacitor discharges through the grid leak.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ClipBlocking {
    /// Charging time constant, `(R_s + r_g) C`, ms.
    pub charge_ms: f64,
    /// Recovery time constant, `R_g C`, ms.
    pub recover_ms: f64,
    /// The stage's transfer around the rest points the shift moves it to,
    /// along its DC load line (`None`: the shift reads the curve at rest
    /// further along it, as a resistance-loaded stage nearly does).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub curves: Option<BlockingCurves>,
}

/// Most shifted rest points a [`BlockingCurves`] holds.
pub const BLOCKING_MAX_CURVES: usize = 16;
/// Most points of one of its tables.
pub const BLOCKING_MAX_POINTS: usize = 1025;

/// A blocked stage's transfer curves (from its device equations,
/// `examples/harmonics_presetgen/main.rs`): the coupling capacitor's charge moves
/// the grid bias toward cutoff and the rest point along the DC load line (a
/// transformer's: nearly vertical, so a power triode cuts off), and the
/// stage plays around that rest point on its AC load line. `deltas[i][j]`
/// is that transfer at bias shift `shifts[i]` less the curve at rest, both
/// from their rest points, at input `−span + 2 span j / (n − 1)`; inputs
/// in units of the stated swing on the grid-current side (the engine
/// mirrors it with the halves), outputs in the curve's.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BlockingCurves {
    /// Bias shifts, swing units, ascending, above 0.
    pub shifts: Vec<f64>,
    /// The tables' input range, `±span`.
    pub span: f64,
    pub deltas: Vec<Vec<f64>>,
    /// Under a large signal the transformer's inductance carries the plate
    /// current's average, so the AC load line centres on it: an output
    /// mean `m` (curve units) moves the rest point like a bias shift of
    /// `load_follow m` toward conduction (`R_L / (R_L + r_p)`, 0..=1), over
    /// `load_ms` (the primary's time constant).
    #[serde(default)]
    pub load_follow: f64,
    #[serde(default)]
    pub load_ms: f64,
}

impl BlockingCurves {
    /// Check its shape and ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.shifts.len();
        if n == 0 || n > BLOCKING_MAX_CURVES || self.deltas.len() != n {
            return Err(format!(
                "clip.blocking.curves needs 1 to {BLOCKING_MAX_CURVES} shifts, one table each"
            ));
        }
        let mut last = 0.0;
        for &c in &self.shifts {
            if !(c.is_finite() && c > last && c <= CLIP_MAX_HEADROOM) {
                return Err(format!(
                    "clip.blocking.curves.shifts must rise from above 0 to at most {CLIP_MAX_HEADROOM}"
                ));
            }
            last = c;
        }
        if !(self.span.is_finite() && self.span > 0.0 && self.span <= 2.0 * CLIP_MAX_HEADROOM) {
            return Err("clip.blocking.curves.span is out of range".into());
        }
        if !(self.load_follow.is_finite() && (0.0..=1.0).contains(&self.load_follow)) {
            return Err("clip.blocking.curves.load_follow must be between 0 and 1".into());
        }
        if !(self.load_ms.is_finite() && (0.0..=CLIP_MAX_MS).contains(&self.load_ms)) {
            return Err(format!(
                "clip.blocking.curves.load_ms must be between 0 and {CLIP_MAX_MS}"
            ));
        }
        let points = self.deltas[0].len();
        if !(5..=BLOCKING_MAX_POINTS).contains(&points) {
            return Err(format!(
                "clip.blocking.curves tables need 5 to {BLOCKING_MAX_POINTS} points"
            ));
        }
        for t in &self.deltas {
            if t.len() != points
                || t.iter()
                    .any(|v| !(v.is_finite() && v.abs() <= CLIP_MAX_HEADROOM))
            {
                return Err("clip.blocking.curves tables must be equal length and finite".into());
            }
        }
        Ok(())
    }
}

/// What a Chebyshev layer's stage does past full scale: its device's
/// clipping, per half-wave (the positive half is the side the even orders'
/// signs flatten less: with `invert_even` the halves swap).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsClip {
    /// The device it stands for (the editor's defaults).
    #[serde(default)]
    pub device: ClipDevice,
    /// The half-wave above full scale and the one below it.
    pub positive: ClipSide,
    pub negative: ClipSide,
    /// Blocking after grid current (`null`: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub blocking: Option<ClipBlocking>,
    /// A feedback loop's recovery from clipping (its integrator winds up
    /// while the output sits at the rail and holds it there after), ms
    /// (`null`: none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub recovery_ms: Option<f64>,
}

impl ClipSide {
    /// A side without grid current.
    pub const fn limit(headroom: f64, knee: f64) -> Self {
        Self {
            headroom,
            knee,
            conduct: 1.0,
            onset: 0.05,
            conduct_from: 0.0,
        }
    }

    fn validate(&self, side: &str) -> Result<(), String> {
        let checks = [
            ("headroom", self.headroom, 0.0, CLIP_MAX_HEADROOM),
            ("knee", self.knee, CLIP_MIN_KNEE, CLIP_MAX_KNEE),
            ("conduct", self.conduct, 0.0, 1.0),
            ("onset", self.onset, CLIP_MIN_ONSET, CLIP_MAX_ONSET),
            ("conduct_from", self.conduct_from, 0.0, CLIP_MAX_HEADROOM),
        ];
        for (name, v, lo, hi) in checks {
            if !v.is_finite() || !(lo..=hi).contains(&v) {
                return Err(format!(
                    "clip.{side}.{name} must be between {lo} and {hi} (got {v})"
                ));
            }
        }
        Ok(())
    }
}

impl HarmonicsClip {
    /// The curve of a layer without one: a symmetric soft limit.
    pub const fn generic() -> Self {
        Self {
            device: ClipDevice::Generic,
            positive: ClipSide::limit(0.3, 3.0),
            negative: ClipSide::limit(0.3, 3.0),
            blocking: None,
            recovery_ms: None,
        }
    }

    /// The editor's starting point for `device` (presets carry curves fitted
    /// to their device's equations).
    pub fn for_device(device: ClipDevice) -> Self {
        let mut c = match device {
            ClipDevice::Generic => Self::generic(),
            ClipDevice::Triode => Self {
                device,
                positive: ClipSide {
                    headroom: 1.0,
                    knee: 2.0,
                    conduct: 0.15,
                    onset: 0.05,
                    conduct_from: 0.0,
                },
                negative: ClipSide::limit(0.4, 2.5),
                blocking: Some(ClipBlocking {
                    charge_ms: 2.0,
                    recover_ms: 50.0,
                    curves: None,
                }),
                recovery_ms: None,
            },
            ClipDevice::Pentode => Self {
                device,
                positive: ClipSide {
                    headroom: 0.15,
                    knee: 4.0,
                    conduct: 0.15,
                    onset: 0.05,
                    conduct_from: 0.0,
                },
                negative: ClipSide::limit(0.4, 2.5),
                blocking: Some(ClipBlocking {
                    charge_ms: 2.0,
                    recover_ms: 50.0,
                    curves: None,
                }),
                recovery_ms: None,
            },
            ClipDevice::SolidState => Self {
                device,
                positive: ClipSide::limit(0.1, 12.0),
                negative: ClipSide::limit(0.1, 12.0),
                blocking: None,
                recovery_ms: Some(0.05),
            },
            ClipDevice::ClassD => Self {
                device,
                positive: ClipSide::limit(0.12, 32.0),
                negative: ClipSide::limit(0.12, 32.0),
                blocking: None,
                recovery_ms: None,
            },
        };
        c.device = device;
        c
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        self.positive.validate("positive")?;
        self.negative.validate("negative")?;
        let ms = |name: &str, v: f64| {
            if !v.is_finite() || !(CLIP_MIN_MS..=CLIP_MAX_MS).contains(&v) {
                return Err(format!(
                    "clip.{name} must be between {CLIP_MIN_MS} and {CLIP_MAX_MS} ms (got {v})"
                ));
            }
            Ok(())
        };
        if let Some(b) = &self.blocking {
            ms("blocking.charge_ms", b.charge_ms)?;
            ms("blocking.recover_ms", b.recover_ms)?;
            if let Some(c) = &b.curves {
                c.validate()?;
            }
        }
        if let Some(r) = self.recovery_ms {
            ms("recovery_ms", r)?;
        }
        Ok(())
    }
}

impl Default for HarmonicsClip {
    fn default() -> Self {
        Self::generic()
    }
}

impl ChebyshevLayer {
    /// Whether its plate, screen or bias can move, whatever the amount.
    /// A supply link contributes once its donor range has been resolved.
    pub fn has_sag_or_bias(&self) -> bool {
        self.sag.is_some_and(|s| s.is_on())
            || self.shared_plate_depth().is_some_and(|depth| depth > 0.0)
            || self.bias.is_some_and(|b| b.is_on())
    }

    /// The resolved donor's maximum plate drop in dB, including its amount.
    pub fn shared_plate_depth(&self) -> Option<f64> {
        self.shared_supply.and_then(|link| link.plate_depth_db)
    }

    /// Whether sag or bias is set and the amount is above 0 (both depths
    /// scale with it): the layer's operating point moves, so it runs on its
    /// own instead of merging into the stage's static table.
    pub fn is_dynamic(&self) -> bool {
        self.amount > 0.0 && self.has_sag_or_bias()
    }

    /// Whether its load law is set (exponent not 0) and the amount is above
    /// 0: in a stage with an enabled output stage its distortion follows
    /// the load, so it runs on its own.
    pub fn follows_load(&self) -> bool {
        self.amount > 0.0 && self.load_law.is_some_and(|l| l.is_on())
    }

    /// Whether its crossover is on (class AB or B) and the amount is above 0.
    pub fn has_crossover(&self) -> bool {
        self.amount > 0.0 && self.crossover.is_some_and(|c| c.is_on())
    }

    /// Whether the stage reaches past its edge or crosses over (a drive above
    /// 0 dB, or crossover on), with the amount above 0: the curve is not a
    /// polynomial there, so it runs on its own, oversampled where the rate
    /// calls for it.
    pub fn clips(&self) -> bool {
        self.amount > 0.0 && (self.drive_db > 0.0 || self.has_crossover())
    }

    /// Its clip curve ([`HarmonicsClip::generic`] when it has none).
    pub fn clip_curve(&self) -> HarmonicsClip {
        self.clip.clone().unwrap_or_default()
    }

    /// The signs with `invert_even` applied.
    pub fn effective_signs(&self) -> [HarmonicSign; HARMONICS_ORDERS] {
        let mut s = self.signs;
        if self.invert_even {
            for sign in s.iter_mut().step_by(2) {
                *sign = match *sign {
                    HarmonicSign::Positive => HarmonicSign::Negative,
                    HarmonicSign::Negative => HarmonicSign::Positive,
                };
            }
        }
        s
    }
}

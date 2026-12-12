//! The output stage of the harmonics stage: the amp's output network
//! (output impedance, transformer bandwidth) driving a load (a speaker or
//! headphone impedance curve). Linear: it changes the frequency response
//! the way a real amp's output does into a real load, and adds no
//! harmonics.
//!
//! The network, referred to the secondary (the load side):
//!
//! ```text
//! Vs ── R_s ──┬── L_s ──┬──────┐
//!             │         │      │
//!            L_p        C     Z_load(f)
//!             │         │      │
//!            ─┴─────────┴──────┘
//! ```
//!
//! `R_s` is the output impedance at midband (`source_ohm`), `L_p` the
//! transformer's primary (magnetising) inductance (`low_hz`; absent: no
//! transformer), `L_s` and `C` the leakage inductance and winding
//! capacitance, or a class D amp's output filter (`high`; absent: none).
//! `low_hz` and `high` are quoted into a resistive `nominal_ohm` load (the
//! tap): [`OutputStage::elements`] turns them into the element values, so
//! the response into the real load follows from the circuit.

use serde::{Deserialize, Serialize};

/// Largest `source_ohm`, ohms.
pub const OUTPUT_MAX_SOURCE_OHM: f64 = 1_000.0;
/// `nominal_ohm` range, ohms.
pub const OUTPUT_MIN_NOMINAL_OHM: f64 = 1.0;
pub const OUTPUT_MAX_NOMINAL_OHM: f64 = 1_000.0;
/// `low_hz` range, Hz.
pub const OUTPUT_MIN_LOW_HZ: f64 = 1.0;
pub const OUTPUT_MAX_LOW_HZ: f64 = 200.0;
/// `high.hz` range, Hz.
pub const OUTPUT_MIN_HIGH_HZ: f64 = 5_000.0;
pub const OUTPUT_MAX_HIGH_HZ: f64 = 500_000.0;
/// `high.q` range (the upper end may be lower: [`OutputStage::max_q`]).
pub const OUTPUT_MIN_Q: f64 = 0.3;
pub const OUTPUT_MAX_Q: f64 = 5.0;
/// Points of an [`ImpedanceCurve`].
pub const IMPEDANCE_MIN_POINTS: usize = 3;
pub const IMPEDANCE_MAX_POINTS: usize = 2_000;
/// Frequency range of a curve's points, Hz; a curve must reach from
/// [`IMPEDANCE_COVER_LOW_HZ`] or below to [`IMPEDANCE_COVER_HIGH_HZ`] or
/// above.
pub const IMPEDANCE_MIN_HZ: f64 = 1.0;
pub const IMPEDANCE_MAX_HZ: f64 = 200_000.0;
pub const IMPEDANCE_COVER_LOW_HZ: f64 = 20.0;
pub const IMPEDANCE_COVER_HIGH_HZ: f64 = 20_000.0;
/// Magnitude range of a curve's points, ohms.
pub const IMPEDANCE_MIN_OHM: f64 = 0.1;
pub const IMPEDANCE_MAX_OHM: f64 = 100_000.0;
/// Longest curve name, characters.
pub const IMPEDANCE_MAX_NAME: usize = 120;
/// The speaker load: what a hand-built output stage drives when it names
/// none (a built-in stage drives its [`OutputStagePreset::default_load`]).
pub const DEFAULT_LOAD: &str = "ported_2way_8";

/// The amp's output network and its load.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputStage {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// The output stage preset ([`OutputStagePreset::id`]) this started from
    /// (`null`: built by hand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    /// Output impedance at midband, ohms (0..=1000).
    pub source_ohm: f64,
    /// The resistive load `low_hz` and `high` are quoted into (the tap),
    /// ohms (1..=1000).
    pub nominal_ohm: f64,
    /// Transformer bass corner: −3 dB frequency into `nominal_ohm`, Hz
    /// (1..=200), set by the primary inductance; `null`: no transformer.
    /// Needs `source_ohm` above 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub low_hz: Option<f64>,
    /// Global feedback around the transformer (`null`: none). With it,
    /// `source_ohm` and `low_hz` are the closed-loop values and the
    /// primary inductance comes from the transformer's own (open-loop)
    /// corner, so the core sees its physical inductance
    /// ([`OutputStage::elements`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub feedback: Option<OutputFeedback>,
    /// Series inductance and shunt capacitance (a transformer's leakage and
    /// winding capacitance, or a class D output filter) as the resonance
    /// they make into `nominal_ohm`; `null`: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub high: Option<OutputResonance>,
    /// What the amp drives (`null`: its preset's
    /// [`OutputStagePreset::default_load`], else the [`DEFAULT_LOAD`]
    /// archetype).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub load: Option<LoadRef>,
}

/// Global negative feedback around an output transformer.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputFeedback {
    /// Loop gain at low frequencies, `20 log10(1 + T)`, dB (0..=40): the
    /// factor it divides the output impedance by.
    pub db: f64,
    /// The transformer's own bass corner, Hz (1..=200): its primary
    /// inductance against the open-loop source impedance
    /// (`source_ohm × (1 + T)`) in parallel with `nominal_ohm`.
    pub open_loop_low_hz: f64,
}

/// `feedback.db` range, dB.
pub const OUTPUT_MAX_FEEDBACK_DB: f64 = 40.0;

/// The high-frequency resonance of an output network into its nominal load.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputResonance {
    /// Resonance frequency, Hz (5000..=500000).
    pub hz: f64,
    /// Its Q into the nominal load (0.3..=5, and at most
    /// [`OutputStage::max_q`]).
    pub q: f64,
}

/// The load an output stage drives.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoadRef {
    /// A resistive termination in ohms.
    Resistor { ohm: f64 },
    /// A built-in load ([`LoadPreset::id`]).
    Archetype { id: String },
    /// A measured or published curve (imported).
    Curve(ImpedanceCurve),
}

/// An impedance curve: magnitude and, optionally, phase against frequency.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ImpedanceCurve {
    /// What it is ("My speakers"); at most 120 characters.
    pub name: String,
    /// The points, frequency strictly rising (3..=2000), reaching 20 Hz and
    /// 20 kHz. Either every point has a phase or none has (then the phase
    /// is derived: a passive load's impedance is minimum phase).
    pub points: Vec<ImpedancePoint>,
}

/// One point of an [`ImpedanceCurve`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ImpedancePoint {
    /// Hz (1..=200000).
    pub hz: f64,
    /// Magnitude, ohms (0.1..=100000).
    pub ohm: f64,
    /// Phase, degrees (−90..=90; `null`: not given).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub deg: Option<f64>,
}

/// The circuit's element values (SI units), from [`OutputStage::elements`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputElements {
    /// `R_s`, ohms.
    pub source_ohm: f64,
    /// `L_p`, henries (`None`: no transformer).
    pub primary_h: Option<f64>,
    /// `L_s`, henries (0 without `high`).
    pub series_h: f64,
    /// `C`, farads (0 without `high`).
    pub shunt_f: f64,
    /// With feedback, the corner of the loop's own first-order bass
    /// roll-off (coupling and loop shaping), Hz: with the network's corner
    /// on the physical `L_p` it puts the response -3 dB at `low_hz` into
    /// `nominal_ohm` (`None`: no feedback).
    pub loop_hp_hz: Option<f64>,
}

impl OutputStage {
    /// The load this stage drives: its own, else its built-in preset's
    /// default load, else [`DEFAULT_LOAD`].
    pub fn load_ref(&self) -> LoadRef {
        self.load.clone().unwrap_or_else(|| LoadRef::Archetype {
            id: self.default_load().to_string(),
        })
    }

    /// The archetype this stage drives when it names no load.
    pub fn default_load(&self) -> &str {
        self.preset
            .as_deref()
            .and_then(output_stage_preset)
            .map_or(DEFAULT_LOAD, |p| p.default_load.as_str())
    }

    /// The highest `high.q` the network can reach into `nominal_ohm`:
    /// `sqrt((R_s + R) / (4 R_s))` (unbounded, so [`OUTPUT_MAX_Q`], when
    /// `source_ohm` is 0).
    pub fn max_q(&self) -> f64 {
        let (rs, r) = (self.source_ohm, self.nominal_ohm);
        if rs <= 0.0 {
            OUTPUT_MAX_Q
        } else {
            ((rs + r) / (4.0 * rs)).sqrt().min(OUTPUT_MAX_Q)
        }
    }

    /// The core's small-signal bass corner and its open-loop one, Hz:
    /// `(R_s ∥ R) / (2π L_p)` with the closed-loop and the open-loop source
    /// impedance (both `low_hz` without feedback; `None`: no transformer).
    /// The core's flux path turns at the first; its rated-power corner is
    /// quoted at the second ([`crate::flux_link`]).
    pub fn core_corners_hz(&self) -> Option<(f64, f64)> {
        let low = self.low_hz?;
        let Some(fb) = self.feedback else {
            return Some((low, low));
        };
        let (rs, r) = (self.source_ohm, self.nominal_ohm);
        let k = 10f64.powf(fb.db / 20.0);
        let par = |a: f64| a * r / (a + r);
        let f_open = fb.open_loop_low_hz;
        Some((f_open * par(rs) / par(rs * k), f_open))
    }

    /// The element values. `L_p = (R_s ∥ R) / (2π low_hz)`: the bass corner
    /// into `R` ignoring `L_s` and `C`. With feedback, `L_p` is the
    /// transformer's physical inductance, `(k R_s ∥ R) / (2π f_open)` with
    /// `k = 10^(feedback.db / 20)` (feedback divides the source impedance
    /// by `k` but leaves the winding alone), so the network alone turns at
    /// the lower `(R_s ∥ R) / (2π L_p)`; the loop's own first-order roll-off
    /// `f_hp` restores the closed-loop corner:
    /// `f_hp² = 2 f_c⁴ / (f_c² + f_n²) − f_c²` puts the product of the two
    /// high-passes -3 dB at `f_c = low_hz`. `L_s` and `C` make the second-order
    /// low-pass `R / (s² L_s R C + s (L_s + R_s R C) + R_s + R)` resonate at
    /// `high.hz` with `high.q`; of the two solutions this takes the smaller
    /// `C` (with `R_s` = 0 there is one). Call on a validated stage.
    pub fn elements(&self) -> OutputElements {
        let (rs, r) = (self.source_ohm, self.nominal_ohm);
        let (primary_h, loop_hp_hz) = match (self.low_hz, self.feedback) {
            (None, _) => (None, None),
            (Some(f), None) => (
                Some((rs * r / (rs + r)) / (std::f64::consts::TAU * f)),
                None,
            ),
            (Some(fc), Some(fb)) => {
                let k = 10f64.powf(fb.db / 20.0);
                let ro = rs * k;
                let lp = (ro * r / (ro + r)) / (std::f64::consts::TAU * fb.open_loop_low_hz);
                let fnet = (rs * r / (rs + r)) / (std::f64::consts::TAU * lp);
                let hp2 = 2.0 * fc.powi(4) / (fc * fc + fnet * fnet) - fc * fc;
                (Some(lp), Some(hp2.max(0.0).sqrt()))
            }
        };
        let (series_h, shunt_f) = match self.high {
            None => (0.0, 0.0),
            Some(OutputResonance { hz, q }) => {
                let w0 = std::f64::consts::TAU * hz;
                // L C and L + R_s R C from the resonance and its Q.
                let p = (rs + r) / (r * w0 * w0);
                let s = (rs + r) / (w0 * q);
                let c = if rs > 0.0 {
                    let disc = (s * s - 4.0 * rs * r * p).max(0.0);
                    (s - disc.sqrt()) / (2.0 * rs * r)
                } else {
                    p / s
                };
                (p / c, c)
            }
        };
        OutputElements {
            source_ohm: rs,
            primary_h,
            series_h,
            shunt_f,
            loop_hp_hz,
        }
    }

    /// Check its ranges and its load; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let rs = self.source_ohm;
        if !rs.is_finite() || !(0.0..=OUTPUT_MAX_SOURCE_OHM).contains(&rs) {
            return Err(format!(
                "source_ohm must be between 0 and {OUTPUT_MAX_SOURCE_OHM} ohms (got {rs})"
            ));
        }
        let r = self.nominal_ohm;
        if !r.is_finite() || !(OUTPUT_MIN_NOMINAL_OHM..=OUTPUT_MAX_NOMINAL_OHM).contains(&r) {
            return Err(format!(
                "nominal_ohm must be between {OUTPUT_MIN_NOMINAL_OHM} and {OUTPUT_MAX_NOMINAL_OHM} ohms (got {r})"
            ));
        }
        if let Some(f) = self.low_hz {
            if !f.is_finite() || !(OUTPUT_MIN_LOW_HZ..=OUTPUT_MAX_LOW_HZ).contains(&f) {
                return Err(format!(
                    "low_hz must be between {OUTPUT_MIN_LOW_HZ} and {OUTPUT_MAX_LOW_HZ} Hz (got {f})"
                ));
            }
            if rs <= 0.0 {
                return Err(
                    "low_hz needs source_ohm above 0 (a transformer has resistance)".into(),
                );
            }
        }
        if let Some(fb) = self.feedback {
            if !fb.db.is_finite() || !(0.0..=OUTPUT_MAX_FEEDBACK_DB).contains(&fb.db) {
                return Err(format!(
                    "feedback.db must be between 0 and {OUTPUT_MAX_FEEDBACK_DB} dB (got {})",
                    fb.db
                ));
            }
            let f = fb.open_loop_low_hz;
            if !f.is_finite() || !(OUTPUT_MIN_LOW_HZ..=OUTPUT_MAX_LOW_HZ).contains(&f) {
                return Err(format!(
                    "feedback.open_loop_low_hz must be between {OUTPUT_MIN_LOW_HZ} and {OUTPUT_MAX_LOW_HZ} Hz (got {f})"
                ));
            }
            let Some((net, _)) = self.core_corners_hz() else {
                return Err("feedback needs a transformer (low_hz)".into());
            };
            if net >= self.low_hz.unwrap_or(0.0) {
                return Err(format!(
                    "feedback.open_loop_low_hz: the network's corner with the closed-loop source ({net:.2} Hz) must sit below low_hz"
                ));
            }
        }
        if let Some(h) = self.high {
            if !h.hz.is_finite() || !(OUTPUT_MIN_HIGH_HZ..=OUTPUT_MAX_HIGH_HZ).contains(&h.hz) {
                return Err(format!(
                    "high.hz must be between {OUTPUT_MIN_HIGH_HZ} and {OUTPUT_MAX_HIGH_HZ} Hz (got {})",
                    h.hz
                ));
            }
            let max_q = self.max_q();
            if !h.q.is_finite() || h.q < OUTPUT_MIN_Q || h.q > max_q {
                return Err(format!(
                    "high.q must be between {OUTPUT_MIN_Q} and {max_q:.3} with source_ohm {rs} into nominal_ohm {r} (got {})",
                    h.q
                ));
            }
        }
        self.load.as_ref().map_or(Ok(()), LoadRef::validate)
    }
}

impl LoadRef {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Resistor { ohm } if (0.1..=1_000_000.0).contains(ohm) => Ok(()),
            Self::Resistor { .. } => Err("load.ohm must be between 0.1 and 1000000".into()),
            Self::Archetype { id } if load_preset(id).is_some() => Ok(()),
            Self::Archetype { id } => Err(format!("load: unknown load archetype {id:?}")),
            Self::Curve(c) => c.validate().map_err(|e| format!("load: {e}")),
        }
    }
}

impl ImpedanceCurve {
    /// Check the name and the points; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.chars().count() > IMPEDANCE_MAX_NAME {
            return Err(format!(
                "name holds at most {IMPEDANCE_MAX_NAME} characters"
            ));
        }
        let n = self.points.len();
        if !(IMPEDANCE_MIN_POINTS..=IMPEDANCE_MAX_POINTS).contains(&n) {
            return Err(format!(
                "points must hold {IMPEDANCE_MIN_POINTS} to {IMPEDANCE_MAX_POINTS} points (got {n})"
            ));
        }
        let with_phase = self.points[0].deg.is_some();
        let mut last = 0.0;
        for (i, p) in self.points.iter().enumerate() {
            if !p.hz.is_finite() || !(IMPEDANCE_MIN_HZ..=IMPEDANCE_MAX_HZ).contains(&p.hz) {
                return Err(format!(
                    "points[{i}].hz must be between {IMPEDANCE_MIN_HZ} and {IMPEDANCE_MAX_HZ} Hz (got {})",
                    p.hz
                ));
            }
            if p.hz <= last {
                return Err(format!("points[{i}].hz must be above the point before it"));
            }
            last = p.hz;
            if !p.ohm.is_finite() || !(IMPEDANCE_MIN_OHM..=IMPEDANCE_MAX_OHM).contains(&p.ohm) {
                return Err(format!(
                    "points[{i}].ohm must be between {IMPEDANCE_MIN_OHM} and {IMPEDANCE_MAX_OHM} ohms (got {})",
                    p.ohm
                ));
            }
            match p.deg {
                Some(d) if !d.is_finite() || d.abs() > 90.0 => {
                    return Err(format!(
                        "points[{i}].deg must be between -90 and 90 degrees (got {d})"
                    ));
                }
                _ => {}
            }
            if p.deg.is_some() != with_phase {
                return Err("either every point has a phase or none has".into());
            }
        }
        let (lo, hi) = (self.points[0].hz, self.points[n - 1].hz);
        if lo > IMPEDANCE_COVER_LOW_HZ || hi < IMPEDANCE_COVER_HIGH_HZ {
            return Err(format!(
                "points must reach from {IMPEDANCE_COVER_LOW_HZ} Hz to {IMPEDANCE_COVER_HIGH_HZ} Hz (got {lo} to {hi} Hz)"
            ));
        }
        Ok(())
    }
}

/// A built-in output stage: an archetype of an amp's output (never a
/// product).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputStagePreset {
    /// Stable id, stored in a stage's `preset`.
    pub id: String,
    /// Display name (a generic archetype).
    pub name: String,
    /// What the amp is and why its numbers are what they are.
    pub description: String,
    /// The stage (`preset` and `load` left out here).
    pub stage: OutputStage,
    /// The built-in load ([`LoadPreset::id`]) it drives when the stage
    /// names none: a speaker for a power amp, a headphone for a headphone
    /// amp.
    pub default_load: String,
}

impl OutputStagePreset {
    /// The preset's stage, tagged with its id, driving `load`.
    pub fn to_stage(&self, load: Option<LoadRef>) -> OutputStage {
        OutputStage {
            enabled: true,
            preset: Some(self.id.clone()),
            load,
            ..self.stage.clone()
        }
    }

    /// The load to keep when a stage switches to this preset from one
    /// driving `current`: an imported curve, or a built-in load of the
    /// same kind (speaker, headphone) as this preset's default; otherwise
    /// none (the stage then drives this preset's default load).
    pub fn carried_load(&self, current: Option<&LoadRef>) -> Option<LoadRef> {
        match current? {
            LoadRef::Resistor { ohm } => Some(LoadRef::Resistor { ohm: *ohm }),
            LoadRef::Curve(c) => Some(LoadRef::Curve(c.clone())),
            LoadRef::Archetype { id } => {
                let kind = load_preset(id)?.kind;
                let own = load_preset(&self.default_load).map(|l| l.kind);
                (own == Some(kind)).then(|| LoadRef::Archetype { id: id.clone() })
            }
        }
    }
}

/// Whether a built-in load is a loudspeaker or a headphone.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum LoadKind {
    Speaker,
    Headphone,
}

/// A built-in load: an archetype impedance curve (never a product).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct LoadPreset {
    /// Stable id, stored in [`LoadRef::Archetype`].
    pub id: String,
    /// Display name (a generic archetype).
    pub name: String,
    pub kind: LoadKind,
    /// Nominal impedance, ohms (what the box or the headphone says).
    pub nominal_ohm: f64,
    /// What it is and how its curve was made.
    pub description: String,
    /// The curve (with phase), its `name` the display name.
    pub curve: ImpedanceCurve,
}

/// The built-in output stages (`harmonics_output_stages.json`).
pub fn output_stage_presets() -> &'static [OutputStagePreset] {
    static PRESETS: std::sync::OnceLock<Vec<OutputStagePreset>> = std::sync::OnceLock::new();
    PRESETS.get_or_init(|| {
        serde_json::from_str(include_str!("../catalog/harmonics_output_stages.json"))
            .expect("harmonics_output_stages.json parses")
    })
}

/// The built-in output stage `id`.
pub fn output_stage_preset(id: &str) -> Option<&'static OutputStagePreset> {
    output_stage_presets().iter().find(|p| p.id == id)
}

/// The built-in loads (`harmonics_loads.json`).
pub fn load_presets() -> &'static [LoadPreset] {
    static LOADS: std::sync::OnceLock<Vec<LoadPreset>> = std::sync::OnceLock::new();
    LOADS.get_or_init(|| {
        serde_json::from_str(include_str!("../catalog/harmonics_loads.json"))
            .expect("harmonics_loads.json parses")
    })
}

/// The built-in load `id`.
pub fn load_preset(id: &str) -> Option<&'static LoadPreset> {
    load_presets().iter().find(|p| p.id == id)
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(rs: f64, r: f64, low: Option<f64>, high: Option<(f64, f64)>) -> OutputStage {
        OutputStage {
            feedback: None,
            enabled: true,
            preset: None,
            source_ohm: rs,
            nominal_ohm: r,
            low_hz: low,
            high: high.map(|(hz, q)| OutputResonance { hz, q }),
            load: None,
        }
    }

    #[test]
    fn elements_meet_the_quoted_corners() {
        for (rs, r, f0, q) in [(3.0, 8.0, 40_000.0, 0.7), (0.5, 4.0, 50_000.0, 1.2)] {
            let s = stage(rs, r, Some(15.0), Some((f0, q)));
            s.validate().unwrap();
            let e = s.elements();
            let (l, c) = (e.series_h, e.shunt_f);
            let w0 = ((rs + r) / (l * r * c)).sqrt();
            let q_got = (l * r * c * (rs + r)).sqrt() / (l + rs * r * c);
            assert!((w0 / std::f64::consts::TAU / f0 - 1.0).abs() < 1e-9);
            assert!((q_got / q - 1.0).abs() < 1e-9);
            let lp = e.primary_h.unwrap();
            let par = rs * r / (rs + r);
            assert!((std::f64::consts::TAU * 15.0 * lp / par - 1.0).abs() < 1e-12);
        }
        let s = stage(0.0, 8.0, None, Some((60_000.0, 0.9)));
        s.validate().unwrap();
        let e = s.elements();
        let w0 = (1.0 / (e.series_h * e.shunt_f)).sqrt();
        let q_got = (e.series_h * 8.0 * e.shunt_f * 8.0).sqrt() / e.series_h;
        assert!((w0 / std::f64::consts::TAU / 60_000.0 - 1.0).abs() < 1e-9);
        assert!((q_got / 0.9 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn validation_names_the_field() {
        assert!(
            stage(3.0, 8.0, None, Some((40_000.0, 0.99)))
                .validate()
                .unwrap_err()
                .contains("high.q")
        );
        assert!(
            stage(0.0, 8.0, Some(10.0), None)
                .validate()
                .unwrap_err()
                .contains("low_hz")
        );
        assert!(
            stage(-1.0, 8.0, None, None)
                .validate()
                .unwrap_err()
                .contains("source_ohm")
        );
        let mut s = stage(3.0, 8.0, None, None);
        s.load = Some(LoadRef::Curve(ImpedanceCurve {
            name: "x".into(),
            points: vec![
                ImpedancePoint {
                    hz: 20.0,
                    ohm: 8.0,
                    deg: None,
                },
                ImpedancePoint {
                    hz: 1000.0,
                    ohm: 8.0,
                    deg: Some(0.0),
                },
                ImpedancePoint {
                    hz: 20_000.0,
                    ohm: 8.0,
                    deg: None,
                },
            ],
        }));
        assert!(s.validate().unwrap_err().contains("phase"));
        s.load = Some(LoadRef::Archetype { id: "nope".into() });
        assert!(s.validate().unwrap_err().contains("nope"));
    }

    #[test]
    fn built_in_data_validates() {
        assert!(!output_stage_presets().is_empty());
        assert!(!load_presets().is_empty());
        assert!(
            load_preset(DEFAULT_LOAD).is_some(),
            "DEFAULT_LOAD {DEFAULT_LOAD:?} missing"
        );

        let mut stage_ids = std::collections::HashSet::new();
        for p in output_stage_presets() {
            assert!(stage_ids.insert(p.id.as_str()), "duplicate preset {}", p.id);
            p.stage
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", p.id));
            assert!(
                p.stage.preset.is_none() && p.stage.load.is_none(),
                "{}",
                p.id
            );
            assert!(
                load_preset(&p.default_load).is_some(),
                "{}: unknown default load {:?}",
                p.id,
                p.default_load
            );
        }

        let mut load_ids = std::collections::HashSet::new();
        for l in load_presets() {
            assert!(load_ids.insert(l.id.as_str()), "duplicate load {}", l.id);
            l.curve
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", l.id));
            assert!(l.curve.points.iter().all(|p| p.deg.is_some()), "{}", l.id);
            assert_eq!(l.curve.name, l.name, "{}", l.id);
        }
    }

    #[test]
    fn a_stage_drives_its_presets_default_load_and_keeps_a_matching_one() {
        let archetype = |id: &str| LoadRef::Archetype { id: id.into() };
        let otl = output_stage_preset("otl_headphone").unwrap();
        let set = output_stage_preset("set_triode").unwrap();
        assert_eq!(otl.default_load, "headphone_dynamic_300");
        assert_eq!(
            output_stage_preset("headphone_jack").unwrap().default_load,
            "headphone_dynamic_32"
        );
        assert_eq!(set.default_load, DEFAULT_LOAD);
        assert_eq!(
            otl.to_stage(None).load_ref(),
            archetype("headphone_dynamic_300")
        );
        let mut custom = otl.to_stage(None);
        custom.preset = None;
        assert_eq!(custom.load_ref(), archetype(DEFAULT_LOAD));

        // A load of the wrong kind is dropped; one of the right kind and an
        // imported curve stay.
        assert_eq!(otl.carried_load(Some(&archetype(DEFAULT_LOAD))), None);
        assert_eq!(
            set.carried_load(Some(&archetype("headphone_dynamic_32"))),
            None
        );
        assert_eq!(
            otl.carried_load(Some(&archetype("headphone_planar"))),
            Some(archetype("headphone_planar"))
        );
        assert_eq!(
            set.carried_load(Some(&archetype("electrostatic"))),
            Some(archetype("electrostatic"))
        );
        let curve = LoadRef::Curve(load_preset("fullrange_8").unwrap().curve.clone());
        assert_eq!(otl.carried_load(Some(&curve)), Some(curve));
        assert_eq!(otl.carried_load(None), None);
    }
}

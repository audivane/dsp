//! A flux layer that follows the output stage's transformer
//! ([`FluxLayer::follow_output`]), and the transformer core of a flux
//! layer ([`TransformerCore`]).
//!
//! # The transformer core (voltage driven)
//!
//! An output transformer is driven by a voltage: the source `V_s` through
//! its impedance `R_s` onto the primary, whose magnetising branch (the core)
//! sits in parallel with the load `Z` (Whitlock, "Audio Transformers", in
//! Ballou's Handbook for Sound Engineers). The core's flux is the integral
//! of the winding voltage, `dΦ/dt = v_p`, and it draws the magnetising
//! current `i_m(Φ)`; by Kirchhoff at the primary,
//!
//! ```text
//! v_p = (R_s ∥ Z ∥ sL_p) · (V_s / R_s − i_nl(Φ)),     i_m = Φ / L_p + i_nl,
//! ```
//!
//! so the primary voltage is the output stage's linear network applied to
//! `V_s − R_s i_nl(Φ)`. The layer computes exactly that in the source's
//! terms, `y = x − R_s i_nl(Φ)`, and the output stage after it applies the
//! network (the divider, the primary inductance's bass roll-off, the
//! leakage) to the music and the distortion alike: the distortion at the
//! load scales with `R_s ∥ Z(f)` and vanishes at zero source impedance, as
//! in the amp. Its flux is the network's primary voltage integrated,
//! `Φ = (R/(R_s + R)) / (s + ω_L) · y` into the nominal load
//! (`ω_L = 2π f_L`, `f_L = (R_s ∥ R) / (2π L_p)`, the layer's `corner_hz`).
//! In units where `b = 1` is the core's knee flux and the magnetising
//! current has slope 1 at the operating point (the small-signal `L_p`):
//!
//! ```text
//! y = x − (m(b) − b) / r,     b = r · ω_L / (s + ω_L) · y,     r = f_sat / f_L,
//! ```
//!
//! with `m` the core's normalised magnetisation curve (current against
//! flux) and `f_sat` the frequency at which a full-scale sine's flux
//! reaches the knee. The loop is implicit (the flux depends on the
//! distortion it makes), which is what lets a core saturate hard and
//! collapse its winding voltage the way a real one does; linked, its
//! small-signal response is exactly 1 (the stage's network applies `L_p`).
//! On its own (an input or interstage transformer, no stage after it to
//! stand for its winding) the layer's output is the primary voltage
//! itself, `x − R_s i_m(Φ)`: the primary inductance's high pass, `−3 dB`
//! at `corner_hz`, and no DC. Above `f_L` the flux falls as `1/f`, so a cubic
//! core's H3 falls 18 dB per octave, in quadrature with the fundamental
//! (−90° against `cos 3ωt` above the corner), adding in power to a tube's
//! compressive H3. The engine's form is in `dsp-core`'s `flux_transformer`.
//!
//! **Into a speaker** (a linked core with a reactive load), the flux is the
//! integral of the real primary voltage, which rises at the load's
//! impedance peaks through the `R_s` divider; the layer feeds the core
//! its whole output (the music and the magnetising current's drop) through
//! the ratio of that flux path to the nominal one (fitted per rate), inside
//! the implicit solve, so the loaded primary's response to the core's own
//! current is part of the loop.
//!
//! **The core** ([`TransformerCore`]): its material sets the curve and the
//! hysteresis, an air gap shears it (a gapped single-ended core is nearly
//! linear until iron saturation and shows little hysteresis), and a
//! single-ended core's standing plate current biases it (`dc_bias`), so it
//! makes H2 as well as H3. The bias is signed against the signal: a tube's
//! plate current rises as its plate voltage (the winding's drive) falls, so
//! a single-ended stage's standing flux sits on the negative side and the
//! core's H2 opposes the tube's (the shipped single-ended cores use
//! `-0.3`). Below about a tenth of the knee flux an ungapped
//! core follows the Rayleigh law (a hysteresis loop whose area grows as
//! the flux cubed), so its bass H3 falls about 1 dB per dB of level, not 2.
//!
//! # The link
//!
//! A flux layer models an output transformer's core saturation; the output
//! stage's `low_hz` models the same transformer's small-signal bass corner
//! (its primary inductance `L_p`). Both come from one winding on one core,
//! so with the link on the layer's corner and calibration derive from
//! `low_hz` and one "core size" number, and only combinations a transformer
//! can have are reachable.
//!
//! **Flux path.** The core's flux is the integral of the voltage across `L_p`. The source
//! and load seen from `L_p` are `R_s ∥ R` (the stage's `source_ohm` and
//! `nominal_ohm`), so for a drive `V` at `f` the flux is
//! `Φ ∝ V / (j f + f_L)` with `f_L = (R_s ∥ R) / (2π L_p)`: exactly
//! `low_hz`. It rises as `1/f` above `f_L` and stops rising below it, where
//! `L_p` shunts the drive.
//!
//! A transformer layer turns at `low_hz` itself (`corner_hz = f_L`). In
//! the record-head form the shelf `P(s) = (s + ω_c) / (s + ω_c / G)` is that curve
//! normalised to 1 at high frequencies: it rises as `1/f` below `corner_hz`
//! and flattens below `corner_hz / G`. Its plateau corner is therefore the
//! transformer's `f_L`, so `corner_hz = G · low_hz` with the layer's own
//! `max_boost_db` (`G`, how far the bass flux rises over the floor where
//! the core's nonlinearity stops depending on frequency).
//!
//! **Core size.** At a fixed voltage the flux density is
//! `B = V / (4.44 f N A)`, so a full-power sine reaches the core's
//! saturation knee at the *full-power low corner*
//! `f_P = V / (4.44 N A B_sat)`. The link's `power_ratio` is `f_P / f_L`:
//! with `L_p ∝ μ N² A / l`, `f_P / f_L ∝ μ_eff N V / (l B_sat (R_s ∥ R))`.
//! A gapped single-ended core has a low effective permeability (the gap
//! carries the standing current) and lands near 2 to 3; an ungapped
//! push-pull core has a much higher one, so for the same `f_L` it needs
//! fewer turns and less iron and saturates relatively higher, near 4 to 8.
//! [`FLUX_SINGLE_ENDED_POWER_RATIO`] and [`FLUX_PUSH_PULL_POWER_RATIO`] are
//! the defaults. A larger ratio is a smaller core: more distortion at the
//! same bass corner.
//!
//! **Calibration (record-head form).** The full-power corner is quoted at rated power and the
//! usual 1 % distortion, which for a symmetric core is all H3. The link's
//! `headroom_db` (`h`) says where the layer's 0 dBFS sits: `h` dB below
//! rated power (0: at rated power). A system that backs its power stage
//! off (a Chebyshev layer's `drive_db`, so that 0 dBFS is the amp's peak at
//! a listening level) sets `h` to that back-off, and the core then sees the
//! same level the tube does. Below its knee a core's H3 falls 2 dB per dB of
//! level ([`FLUX_H3_DB_PER_DB`]), so the layer is calibrated to
//! [`FLUX_FULL_POWER_H3_DB`]` − 2h` at `f_P`. Below `f_P` the model's H3
//! rises about 12 dB per octave (flux `∝ 1/f`, H3 `∝ Φ²`), as a saturating
//! core's does. When the stage's drive follows the master volume, a linked
//! core is driven no further than the stage that feeds it (the engine's
//! `harmonics_follow`; the stage's shared offset, capped where its weakest
//! layer clips): the transformer only sees what the power tube delivers.
//! When `f_P` falls outside the calibration range the calibration
//! moves to the nearest edge and the target follows the small-signal H3
//! shape `|P(f)|³ / |P(3f)|` (the cubic term of the saturator, its third
//! harmonic seen through `P⁻¹`), so the layer still meets its H3 at `f_P`.
//!
//! The derived fields are clamped into the layer's ranges. Off, or without
//! an enabled output stage with a transformer (`low_hz`), the layer's own
//! fields apply.
//!
//! A transformer layer (the core above) needs no level law: it is
//! calibrated at rated power itself, `calibration_level_db` = `headroom_db`
//! above full scale, so the core at 0 dBFS is whatever the curve, its
//! hysteresis and bias give there ([`FluxLayer::resolved`]). With feedback
//! around the transformer it follows the core's corners
//! ([`OutputStage::core_corners_hz`]).

use crate::{
    FLUX_MAX_CALIBRATION_HZ, FLUX_MAX_CORNER_HZ, FLUX_MAX_H3_DB, FLUX_MIN_CALIBRATION_HZ,
    FLUX_MIN_CORNER_HZ, FLUX_MIN_H3_DB, FluxLayer, OutputStage,
};
use serde::{Deserialize, Serialize};

/// `power_ratio` range.
pub const FLUX_MIN_POWER_RATIO: f64 = 1.0;
pub const FLUX_MAX_POWER_RATIO: f64 = 20.0;
/// Default `power_ratio` of a gapped single-ended transformer.
pub const FLUX_SINGLE_ENDED_POWER_RATIO: f64 = 4.8;
/// Default `power_ratio` of an ungapped push-pull transformer.
pub const FLUX_PUSH_PULL_POWER_RATIO: f64 = 6.0;
/// H3 of a full-power sine at the full-power low corner, dBc (1 %).
pub const FLUX_FULL_POWER_H3_DB: f64 = -40.0;
/// `headroom_db` range: how far 0 dBFS sits below rated power.
pub const FLUX_MIN_HEADROOM_DB: f64 = 0.0;
pub const FLUX_MAX_HEADROOM_DB: f64 = 30.0;
/// dB of H3 per dB of level below a core's knee (the cubic term).
pub const FLUX_H3_DB_PER_DB: f64 = 2.0;

/// The link of a flux layer to the output stage's transformer.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FluxOutputLink {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Core size: the full-power low corner (1 % at rated power: THD for a
    /// transformer layer, H3 for the record-head form) over the
    /// small-signal bass corner (`low_hz`, or the open-loop corner with
    /// feedback), 1..=20. About 4.8 for a gapped single-ended transformer
    /// (its bias's H2 reaches 1 % high in the bass), 4 to 8 for push-pull;
    /// larger is a smaller core.
    pub power_ratio: f64,
    /// How far the layer's 0 dBFS sits below the amp's rated power, dB
    /// (0..=30; 0, the default: 0 dBFS is rated power). The core is
    /// calibrated `2 × headroom_db` below its full-power H3.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub headroom_db: f64,
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

fn yes() -> bool {
    true
}

impl Default for FluxOutputLink {
    fn default() -> Self {
        Self {
            enabled: true,
            power_ratio: FLUX_SINGLE_ENDED_POWER_RATIO,
            headroom_db: 0.0,
        }
    }
}

impl FluxOutputLink {
    /// Its ranges; errors name the field (`power_ratio`, `headroom_db`).
    pub fn validate(&self) -> Result<(), String> {
        let h = self.headroom_db;
        if !(h.is_finite() && (FLUX_MIN_HEADROOM_DB..=FLUX_MAX_HEADROOM_DB).contains(&h)) {
            return Err(format!(
                "follow_output.headroom_db must be between {FLUX_MIN_HEADROOM_DB} and \
                 {FLUX_MAX_HEADROOM_DB} dB (got {h})"
            ));
        }
        let r = self.power_ratio;
        if !(r.is_finite() && (FLUX_MIN_POWER_RATIO..=FLUX_MAX_POWER_RATIO).contains(&r)) {
            return Err(format!(
                "follow_output.power_ratio must be between {FLUX_MIN_POWER_RATIO} and \
                 {FLUX_MAX_POWER_RATIO} (got {r})"
            ));
        }
        Ok(())
    }
}

/// Largest `gap` of a [`TransformerCore`].
pub const TRANSFORMER_MAX_GAP: f64 = 100.0;
/// Largest `|dc_bias|` of a [`TransformerCore`] (fraction of the knee flux).
pub const TRANSFORMER_MAX_DC_BIAS: f64 = 0.9;

/// A transformer core's lamination or tape material: its magnetisation
/// curve and hysteresis (the engine's table, `dsp-core` `flux_transformer`,
/// has the numbers and their sources).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CoreMaterial {
    /// Non-oriented silicon steel (ordinary EI laminations): soft knee near
    /// 1.5 T, the widest hysteresis loop.
    NonOrientedSteel,
    /// Grain-oriented silicon steel (C-cores, better EI stacks): sharp knee
    /// near 1.7 T, a narrow loop. The usual output transformer.
    #[default]
    GrainOrientedSteel,
    /// 50 % nickel-iron: knee near 1.5 T, high permeability, low loss.
    Nickel50,
    /// 80 % nickel-iron: square knee near 0.75 T, very low hysteresis (line
    /// and interstage transformers).
    Nickel80,
    /// Iron-based amorphous ribbon: knee near 1.5 T, low hysteresis.
    Amorphous,
    /// Nanocrystalline ribbon: knee near 1.2 T, the lowest hysteresis.
    Nanocrystalline,
}

/// Reversible magnetisation law in the transformer core. The material
/// still sets the hysteresis and the air-core slope in either form.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TransformerMagnetization {
    /// The material's Frohlich-Kennelly law.
    #[default]
    Material,
    /// Smooth tanh magnetisation, the inverse of the atanh current law
    /// used by the push-pull triode circuit's core.
    Smooth,
}

impl TransformerMagnetization {
    fn is_material(&self) -> bool {
        *self == Self::Material
    }
}

/// The voltage-driven transformer form of a flux layer and its core
/// (module docs).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TransformerCore {
    #[serde(default)]
    pub material: CoreMaterial,
    /// Reversible core curve. The default uses the material's knee.
    #[serde(default, skip_serializing_if = "TransformerMagnetization::is_material")]
    #[cfg_attr(feature = "ts", ts(as = "Option<TransformerMagnetization>", optional))]
    pub magnetization: TransformerMagnetization,
    /// Air gap: its reluctance over the iron's at the operating point
    /// (0..=100; 0: ungapped, as a push-pull core). A single-ended core
    /// gaps for its standing current, typically 5 to 20: the gap carries
    /// most of the magnetising force, so the curve and its hysteresis are
    /// diluted until the iron itself saturates.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub gap: f64,
    /// Standing flux from DC plate current in a single-ended stage or
    /// unequal DC plate currents in a push-pull pair. Fraction of the knee
    /// flux (-0.9..=0.9; 0: balanced push-pull). A single-ended output
    /// transformer typically runs 0.3 to 0.5 in size: its curve is
    /// asymmetric about the operating point, so it makes H2 as well as H3,
    /// and it saturates first on the half-cycle that adds to the standing
    /// flux. The sign is the polarity against the layer's signal: the plate
    /// current sets both the standing flux and the winding drive, and an
    /// inverting stage's rising plate current is a falling plate voltage,
    /// so a single-ended stage's core is biased against the signal
    /// (negative): its H2 then opposes the tube's, as in the circuit.
    #[serde(default, skip_serializing_if = "is_zero")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub dc_bias: f64,
    /// The material's hysteresis (its Rayleigh region and loop width)
    /// scaled, 0..=4 (1, the default: the material's; 0: an anhysteretic
    /// core, as the runtime circuit reference). Cores of one material vary
    /// with annealing, stress and the stack's joints.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub hysteresis: f64,
}

fn one() -> f64 {
    1.0
}

fn is_one(x: &f64) -> bool {
    *x == 1.0
}

/// Largest `hysteresis` of a [`TransformerCore`].
pub const TRANSFORMER_MAX_HYSTERESIS: f64 = 4.0;

impl Default for TransformerCore {
    fn default() -> Self {
        Self {
            material: CoreMaterial::default(),
            magnetization: TransformerMagnetization::default(),
            gap: 0.0,
            dc_bias: 0.0,
            hysteresis: 1.0,
        }
    }
}

impl TransformerCore {
    /// Its ranges; errors name the field.
    pub fn validate(&self) -> Result<(), String> {
        let g = self.gap;
        if !(g.is_finite() && (0.0..=TRANSFORMER_MAX_GAP).contains(&g)) {
            return Err(format!(
                "transformer.gap must be between 0 and {TRANSFORMER_MAX_GAP} (got {g})"
            ));
        }
        let h = self.hysteresis;
        if !(h.is_finite() && (0.0..=TRANSFORMER_MAX_HYSTERESIS).contains(&h)) {
            return Err(format!(
                "transformer.hysteresis must be between 0 and {TRANSFORMER_MAX_HYSTERESIS} (got {h})"
            ));
        }
        let b = self.dc_bias;
        if !(b.is_finite() && b.abs() <= TRANSFORMER_MAX_DC_BIAS) {
            return Err(format!(
                "transformer.dc_bias must be between -{TRANSFORMER_MAX_DC_BIAS} and {TRANSFORMER_MAX_DC_BIAS} (got {b})"
            ));
        }
        Ok(())
    }
}

/// The analog shelf's magnitude `|P(j f)|`.
fn shelf_mag(corner_hz: f64, gain: f64, f: f64) -> f64 {
    let lo = corner_hz / gain;
    ((f * f + corner_hz * corner_hz) / (f * f + lo * lo)).sqrt()
}

/// The small-signal H3 shape `|P(f)|³ / |P(3f)|`, dB.
fn h3_shape_db(corner_hz: f64, gain: f64, f: f64) -> f64 {
    let p = shelf_mag(corner_hz, gain, f);
    20.0 * (p * p * p / shelf_mag(corner_hz, gain, 3.0 * f)).log10()
}

impl FluxLayer {
    /// The transformer bass corner the layer follows: `stage.low_hz` when
    /// the link is on and `stage` is enabled with a transformer.
    pub fn followed_low_hz(&self, stage: Option<&OutputStage>) -> Option<f64> {
        self.follow_output.filter(|l| l.enabled)?;
        stage.filter(|s| s.enabled)?.low_hz
    }

    /// Whether this is the voltage-driven transformer form.
    pub fn is_transformer(&self) -> bool {
        self.transformer.is_some()
    }

    /// A transformer layer resolved against `stage`'s core corners
    /// `(f_core, f_open)` ([`OutputStage::core_corners_hz`]): the core turns
    /// at `f_core`, and is quoted at rated power, 1 % THD at
    /// `f_P = power_ratio × f_open` (`f_open`: its corner from the open-loop
    /// source impedance, the core's own property). Feedback lowers the
    /// source impedance the core sees by `f_core / f_open`, and with it the
    /// distortion (the flux is the same: it is the voltage's integral), so
    /// the target is `−40 + 20 log10(f_core / f_open)` dBc at `f_P` for a
    /// sine `headroom_db` above full scale. When `f_P` falls outside the
    /// calibration range the calibration moves to the nearest edge and the
    /// target follows the cubic law (60 dB per decade of frequency).
    fn resolved_transformer(
        &self,
        (f_core, f_open): (f64, f64),
        link: FluxOutputLink,
    ) -> FluxLayer {
        let full_power_hz = link.power_ratio * f_open;
        let cal = full_power_hz.clamp(FLUX_MIN_CALIBRATION_HZ, FLUX_MAX_CALIBRATION_HZ);
        let target = FLUX_FULL_POWER_H3_DB + 20.0 * (f_core / f_open).log10()
            - 60.0 * (cal / full_power_hz).log10();
        FluxLayer {
            corner_hz: f_core.clamp(FLUX_MIN_CORNER_HZ, FLUX_MAX_CORNER_HZ),
            target_h3_db: target.clamp(FLUX_MIN_H3_DB, FLUX_MAX_H3_DB),
            calibration_hz: cal,
            calibration_level_db: link.headroom_db,
            calibration_thd: true,
            ..self.clone()
        }
    }

    /// The layer the engine runs (module docs): its own fields, or with
    /// the link on and a transformer in `stage`, `corner_hz`,
    /// `target_h3_db` and `calibration_hz` derived from `low_hz`. The link
    /// itself is kept, so resolving again is a no-op and the result stands
    /// on its own without the stage.
    pub fn resolved(&self, stage: Option<&OutputStage>) -> FluxLayer {
        let (Some(low), Some(link)) = (self.followed_low_hz(stage), self.follow_output) else {
            return self.clone();
        };
        if self.is_transformer() {
            let corners = stage
                .and_then(OutputStage::core_corners_hz)
                .unwrap_or((low, low));
            return self.resolved_transformer(corners, link);
        }
        let gain = 10f64.powf(self.max_boost_db / 20.0);
        let corner = (low * gain).clamp(FLUX_MIN_CORNER_HZ, FLUX_MAX_CORNER_HZ);
        let full_power_hz = link.power_ratio * low;
        let cal = full_power_hz.clamp(FLUX_MIN_CALIBRATION_HZ, FLUX_MAX_CALIBRATION_HZ);
        let target = FLUX_FULL_POWER_H3_DB - FLUX_H3_DB_PER_DB * link.headroom_db
            + h3_shape_db(corner, gain, cal)
            - h3_shape_db(corner, gain, full_power_hz);
        FluxLayer {
            corner_hz: corner,
            target_h3_db: target.clamp(FLUX_MIN_H3_DB, FLUX_MAX_H3_DB),
            calibration_hz: cal,
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(link: Option<f64>) -> FluxLayer {
        FluxLayer {
            calibration_thd: false,
            calibration_level_db: 0.0,
            transformer: None,
            enabled: true,
            preset: None,
            corner_hz: 100.0,
            max_boost_db: 24.0,
            target_h3_db: -50.0,
            calibration_hz: 40.0,
            follow_output: link.map(|power_ratio| FluxOutputLink {
                enabled: true,
                power_ratio,
                headroom_db: 0.0,
            }),
        }
    }

    fn stage(low_hz: Option<f64>) -> OutputStage {
        OutputStage {
            feedback: None,
            enabled: true,
            preset: None,
            source_ohm: 2.0,
            nominal_ohm: 8.0,
            low_hz,
            high: None,
            load: None,
        }
    }

    #[test]
    fn unlinked_or_without_a_transformer_keeps_its_own_fields() {
        let s = stage(Some(10.0));
        assert_eq!(layer(None).resolved(Some(&s)), layer(None));
        let l = layer(Some(2.5));
        assert_eq!(l.resolved(None), l);
        assert_eq!(l.resolved(Some(&stage(None))), l);
        let off = OutputStage {
            enabled: false,
            ..s.clone()
        };
        assert_eq!(l.resolved(Some(&off)), l);
        let mut link_off = l.clone();
        link_off.follow_output.as_mut().unwrap().enabled = false;
        assert_eq!(link_off.resolved(Some(&s)), link_off);
    }

    #[test]
    fn the_plateau_sits_at_the_bass_corner_and_h3_at_full_power() {
        // A single-ended transformer, -3 dB at 15 Hz: flux stops rising
        // below 15 Hz (corner / G), and a full-power sine meets 1 % H3 at
        // 2.5 × 15 = 37.5 Hz.
        let r = layer(Some(2.5)).resolved(Some(&stage(Some(15.0))));
        let g = 10f64.powf(24.0 / 20.0);
        assert!((r.corner_hz / g - 15.0).abs() < 1e-9, "{}", r.corner_hz);
        assert!((r.calibration_hz - 37.5).abs() < 1e-12);
        assert_eq!(r.target_h3_db, FLUX_FULL_POWER_H3_DB);
        assert_eq!(r.max_boost_db, 24.0);
        // Idempotent, and stands without the stage.
        assert_eq!(r.resolved(Some(&stage(Some(15.0)))), r);
    }

    #[test]
    fn headroom_lowers_the_core_by_its_cubic_law() {
        // 0 dBFS 5.5 dB below rated power: the same core, calibrated at
        // the same corner 11 dB lower.
        let rated = layer(Some(2.5)).resolved(Some(&stage(Some(15.0))));
        let mut l = layer(Some(2.5));
        l.follow_output.as_mut().unwrap().headroom_db = 5.5;
        let r = l.resolved(Some(&stage(Some(15.0))));
        assert_eq!(r.calibration_hz, rated.calibration_hz);
        assert_eq!(r.corner_hz, rated.corner_hz);
        assert!((rated.target_h3_db - r.target_h3_db - 11.0).abs() < 1e-12);
    }

    #[test]
    fn a_lower_bass_corner_moves_saturation_down_in_step() {
        // More primary inductance (same core size): the whole curve moves
        // down with low_hz, an octave per octave.
        let a = layer(Some(6.0)).resolved(Some(&stage(Some(4.0))));
        let b = layer(Some(6.0)).resolved(Some(&stage(Some(8.0))));
        assert!((b.corner_hz / a.corner_hz - 2.0).abs() < 1e-12);
        assert!((b.calibration_hz / a.calibration_hz - 2.0).abs() < 1e-12);
    }

    #[test]
    fn a_full_power_corner_out_of_range_keeps_h3_at_full_power() {
        // 1 Hz × 2 = 2 Hz is below the 5 Hz calibration floor: calibrated
        // at 5 Hz, lower by the shape (well above the plateau corner,
        // flux ∝ 1/f, H3 falls about 12 dB per octave).
        let r = layer(Some(2.0)).resolved(Some(&stage(Some(1.0))));
        assert_eq!(r.calibration_hz, FLUX_MIN_CALIBRATION_HZ);
        // The app's mirror (`app/src/lib/harmonics/fluxLink.test.ts`) pins the same value.
        assert!(
            (r.target_h3_db - -54.78681666404873).abs() < 1e-9,
            "{}",
            r.target_h3_db
        );
        let drop = FLUX_FULL_POWER_H3_DB - r.target_h3_db;
        let octaves = (5.0f64 / 2.0).log2();
        assert!(drop > 9.0 * octaves && drop < 12.5 * octaves, "{drop}");
        // A tiny core on a high corner: above 1 kHz, H3 at 1 kHz is higher.
        let r = layer(Some(20.0)).resolved(Some(&stage(Some(100.0))));
        assert_eq!(r.calibration_hz, FLUX_MAX_CALIBRATION_HZ);
        assert!(r.target_h3_db > FLUX_FULL_POWER_H3_DB);
        assert!(r.target_h3_db <= FLUX_MAX_H3_DB);
        // The corner clamps into its range.
        let mut big = layer(Some(2.0));
        big.max_boost_db = 40.0;
        let r = big.resolved(Some(&stage(Some(200.0))));
        assert_eq!(r.corner_hz, FLUX_MAX_CORNER_HZ);
    }

    #[test]
    fn a_bigger_core_distorts_less_at_the_same_frequency() {
        // H3 at a fixed 20 Hz, small-signal shape: ratio 6 (smaller core)
        // must sit above ratio 2.5 by about 40 log10(6 / 2.5) dB.
        let s = stage(Some(5.0));
        let h3_at = |ratio: f64| {
            let r = layer(Some(ratio)).resolved(Some(&s));
            let g = 10f64.powf(r.max_boost_db / 20.0);
            r.target_h3_db + h3_shape_db(r.corner_hz, g, 20.0)
                - h3_shape_db(r.corner_hz, g, r.calibration_hz)
        };
        let d = h3_at(6.0) - h3_at(2.5);
        let ideal = 40.0 * (6.0f64 / 2.5).log10();
        assert!(d > 0.8 * ideal && d <= ideal + 0.5, "{d} vs {ideal}");
    }

    #[test]
    fn the_link_range_is_checked_and_it_is_optional_in_json() {
        assert!(FluxOutputLink::default().validate().is_ok());
        for r in [0.5, 25.0, f64::NAN] {
            let l = FluxOutputLink {
                enabled: true,
                power_ratio: r,
                headroom_db: 0.0,
            };
            assert!(l.validate().unwrap_err().contains("power_ratio"));
        }
        for h in [-1.0, 31.0, f64::NAN] {
            let l = FluxOutputLink {
                headroom_db: h,
                ..FluxOutputLink::default()
            };
            assert!(l.validate().unwrap_err().contains("headroom_db"));
        }
        let l: FluxLayer = serde_json::from_str(
            r#"{"corner_hz": 100, "max_boost_db": 24, "target_h3_db": -40, "calibration_hz": 40}"#,
        )
        .unwrap();
        assert_eq!(l.follow_output, None);
        assert!(!serde_json::to_string(&l).unwrap().contains("follow_output"));
        // Headroom is optional too, and left out at 0.
        let k: FluxOutputLink = serde_json::from_str(r#"{"power_ratio": 4.8}"#).unwrap();
        assert_eq!(k, FluxOutputLink::default());
        assert!(!serde_json::to_string(&k).unwrap().contains("headroom_db"));
    }
}

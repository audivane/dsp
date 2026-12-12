//! Load law, sag and envelope settings.

use super::*;

/// Sag of a Chebyshev layer: largest drop of the drive at a full envelope,
/// dB.
pub const HARMONICS_SAG_MAX_DB: f64 = 6.0;
/// Load law of a Chebyshev layer: largest exponent, either sign.
pub const HARMONICS_LOAD_MAX_EXPONENT: f64 = 1.0;
/// Sag and bias envelopes: time constant range, ms.
pub const HARMONICS_ENVELOPE_MIN_MS: f64 = 0.1;
pub const HARMONICS_ENVELOPE_MAX_MS: f64 = 10_000.0;

/// What the driven impedance is measured against.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsLoadReference {
    /// Replace the live load with the nominal resistor in the same output network.
    FlatNominal,
}

/// How a power stage's distortion follows its load: the curve is driven
/// through an emphasis `|z(f)|^(−exponent)`, `z` the load the output
/// stage's source sees against its nominal load, so harmonic `k` of a
/// quiet tone moves by about `k × exponent` dB per dB of load (less near
/// full scale). A triode's distortion falls as its load rises (exponent
/// above 0), as does a pentode's with feedback and a zero-feedback class-A
/// source follower; a pentode without feedback rises on odd orders (below
/// 0). When `low_exponent` is set, `exponent` applies above the nominal
/// load (`|z| >= 1`) and `low_exponent` below it (`|z| < 1`), blended
/// smoothly across `|z| = 1`: a power triode's load line steepens into low
/// impedances (speaker dips and transformer primary inductance) more
/// strongly than it flattens into peaks. Only the distortion is driven:
/// the linear response is unchanged.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsLoadLaw {
    /// The law's exponent (-1..=1; 0 = off). Above nominal when
    /// `low_exponent` is set.
    pub exponent: f64,
    /// Optional exponent below the nominal load (`|z| < 1`, -1..=1).
    /// Omitted: same as `exponent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub low_exponent: Option<f64>,
    /// Impedance reference. Omitted: the nominal resistance in ohms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reference: Option<HarmonicsLoadReference>,
    /// Coupling from the estimated transformer primary magnetizing current
    /// to a single-ended tube's cutoff knee (0..=1, omitted: off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub primary_cutoff: Option<f64>,
    /// Run the load-following distortion at 4× below 240 kHz.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub oversample: bool,
    /// Fractional gain loss per fractional loss of the effective rail,
    /// including screen voltage. Omitted: the curve's quiet gain stays fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub supply_gain: Option<f64>,
}

impl Default for HarmonicsLoadLaw {
    fn default() -> Self {
        Self::new(0.5)
    }
}

impl HarmonicsLoadLaw {
    /// A single-exponent load law.
    pub const fn new(exponent: f64) -> Self {
        Self {
            exponent,
            low_exponent: None,
            reference: None,
            primary_cutoff: None,
            oversample: false,
            supply_gain: None,
        }
    }

    /// Effective exponent below nominal (`low_exponent` if set, else
    /// `exponent`).
    pub fn effective_low_exponent(&self) -> f64 {
        self.low_exponent.unwrap_or(self.exponent)
    }

    /// Whether it changes the sound.
    pub fn is_on(&self) -> bool {
        self.exponent != 0.0
            || self.low_exponent.is_some_and(|e| e != 0.0)
            || self.primary_cutoff.is_some_and(|x| x > 0.0)
            || self.supply_gain.is_some_and(|x| x > 0.0)
    }

    /// Check its range; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let e = self.exponent;
        if !e.is_finite() || e.abs() > HARMONICS_LOAD_MAX_EXPONENT {
            return Err(format!(
                "load_law.exponent must be between -{HARMONICS_LOAD_MAX_EXPONENT} and {HARMONICS_LOAD_MAX_EXPONENT} (got {e})"
            ));
        }
        if let Some(lo) = self.low_exponent
            && (!lo.is_finite() || lo.abs() > HARMONICS_LOAD_MAX_EXPONENT)
        {
            return Err(format!(
                "load_law.low_exponent must be between -{HARMONICS_LOAD_MAX_EXPONENT} and {HARMONICS_LOAD_MAX_EXPONENT} (got {lo})"
            ));
        }
        if let Some(coupling) = self.primary_cutoff
            && !(0.0..=1.0).contains(&coupling)
        {
            return Err(format!(
                "load_law.primary_cutoff must be between 0 and 1 (got {coupling})"
            ));
        }
        if let Some(gain) = self.supply_gain
            && !(0.0..=1.0).contains(&gain)
        {
            return Err(format!(
                "load_law.supply_gain must be between 0 and 1 (got {gain})"
            ));
        }
        Ok(())
    }
}

/// A plate feed from another Chebyshev layer in the same chain.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSupplyLink {
    /// Zero-based index of the layer with the main B+ supply.
    pub donor_layer: u32,
    /// Decoupling RC time constant, in ms (0.1..=10000).
    pub rc_ms: f64,
    /// The detector's maximum plate drop on the engine's resolved copy.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub plate_depth_db: Option<f64>,
}

impl HarmonicsSupplyLink {
    pub fn validate(&self) -> Result<(), String> {
        if !(HARMONICS_ENVELOPE_MIN_MS..=HARMONICS_ENVELOPE_MAX_MS).contains(&self.rc_ms) {
            return Err(format!(
                "shared_supply.rc_ms must be between {HARMONICS_ENVELOPE_MIN_MS} and {HARMONICS_ENVELOPE_MAX_MS} ms (got {})",
                self.rc_ms
            ));
        }
        Ok(())
    }
}

/// Supply sag of a Chebyshev layer: rail compression. The stage's supply
/// rail falls as its current rises (a class AB stage draws more on loud
/// passages), and a lower rail scales the stage's transfer curve down,
/// `s c(v / s)` with `s` the rail as a fraction of its idle value: the same
/// grid drive reaches further along the curve, so loud passages get quieter
/// at the top and more distorted, as real gear does. An envelope of the
/// effective grid swing (the drive times `|x|`, so it follows the drive and
/// the drive follow) sets the rail: `depth_db` is the rail drop at full
/// output current (the supply's regulation). The small-signal gain stays
/// fixed unless the load law sets [`HarmonicsLoadLaw::supply_gain`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsSag {
    /// Rail drop at full output current, dB (0..=6; 0 = off).
    pub depth_db: f64,
    /// Envelope attack and release time constants, ms (0.1..=10000): how
    /// fast the rail falls under a load step (the reservoir capacitor
    /// against the supply's source resistance) and recovers.
    pub attack_ms: f64,
    pub release_ms: f64,
    /// The supply it models (`null`: unnamed, the values as given).
    /// `regulated` holds the rail (no sag whatever the depth); the others
    /// name the typical values [`HarmonicsSupply::typical`] fills in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub supply: Option<HarmonicsSupply>,
    /// A pentode's screen supply (`null` or depth 0: none): fed from the
    /// rail through a dropping resistor, it sags further as screen current
    /// rises steeply near full swing, and a pentode's plate current follows
    /// its screen voltage, so its curve compresses the same way. Its rail
    /// multiplies the main one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub screen: Option<HarmonicsScreen>,
}

impl Default for HarmonicsSag {
    fn default() -> Self {
        Self::new(1.0, 20.0, 200.0)
    }
}

impl HarmonicsSag {
    /// A sag of `depth_db` with its envelope, no named supply, no screen.
    pub fn new(depth_db: f64, attack_ms: f64, release_ms: f64) -> Self {
        Self {
            depth_db,
            attack_ms,
            release_ms,
            supply: None,
            screen: None,
        }
    }

    /// A sag with `supply`'s typical values.
    pub fn of_supply(supply: HarmonicsSupply) -> Self {
        let (d, a, r) = supply.typical();
        Self {
            supply: Some(supply),
            ..Self::new(d, a, r)
        }
    }

    /// Whether the supply is regulated (no sag).
    pub fn regulated(&self) -> bool {
        self.supply == Some(HarmonicsSupply::Regulated)
    }

    /// The rail drop it applies, dB (0 when regulated).
    pub fn rail_db(&self) -> f64 {
        if self.regulated() { 0.0 } else { self.depth_db }
    }

    /// The screen drop it applies, dB (0 when regulated or without one).
    pub fn screen_db(&self) -> f64 {
        match self.screen {
            Some(s) if !self.regulated() => s.depth_db,
            _ => 0.0,
        }
    }

    /// Whether it changes the sound (a rail or screen drop above 0).
    pub fn is_on(&self) -> bool {
        self.rail_db() > 0.0 || self.screen_db() > 0.0
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let d = self.depth_db;
        if !d.is_finite() || !(0.0..=HARMONICS_SAG_MAX_DB).contains(&d) {
            return Err(format!(
                "sag.depth_db must be between 0 and {HARMONICS_SAG_MAX_DB} dB (got {d})"
            ));
        }
        check_envelope("sag", self.attack_ms, self.release_ms)?;
        if let Some(s) = &self.screen {
            let d = s.depth_db;
            if !d.is_finite() || !(0.0..=HARMONICS_SAG_MAX_DB).contains(&d) {
                return Err(format!(
                    "sag.screen.depth_db must be between 0 and {HARMONICS_SAG_MAX_DB} dB (got {d})"
                ));
            }
            check_envelope("sag.screen", s.attack_ms, s.release_ms)?;
        }
        Ok(())
    }
}

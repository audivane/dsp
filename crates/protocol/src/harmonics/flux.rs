//! Transformer flux, hysteresis and tape models.

use super::*;

/// Flux layer: low-shelf corner range, Hz (boost below the corner).
pub const FLUX_MIN_CORNER_HZ: f64 = 1.0;
pub const FLUX_MAX_CORNER_HZ: f64 = 5_000.0;
/// Flux layer: largest low-frequency boost, dB.
pub const FLUX_MAX_BOOST_DB: f64 = 40.0;
/// Flux layer: H3 calibration target range, dBc.
pub const FLUX_MIN_H3_DB: f64 = -120.0;
pub const FLUX_MAX_H3_DB: f64 = -3.0;
/// Flux layer: calibration level range, dBFS.
pub const FLUX_MIN_CALIBRATION_LEVEL_DB: f64 = -40.0;
pub const FLUX_MAX_CALIBRATION_LEVEL_DB: f64 = 30.0;
/// Flux layer: calibration frequency range, Hz.
pub const FLUX_MIN_CALIBRATION_HZ: f64 = 5.0;
pub const FLUX_MAX_CALIBRATION_HZ: f64 = 1_000.0;

/// Hysteresis layer: H3 calibration target range, dBc.
pub const HYSTERESIS_MIN_H3_DB: f64 = -120.0;
/// The top is a tape driven near a square wave (H3 of a square: -9.5 dBc):
/// a hot real tape reaches it.
pub const HYSTERESIS_MAX_H3_DB: f64 = -10.0;
/// Hysteresis layer: calibration frequency range, Hz.
pub const HYSTERESIS_MIN_CALIBRATION_HZ: f64 = 20.0;
pub const HYSTERESIS_MAX_CALIBRATION_HZ: f64 = 5_000.0;
/// Lowest output rate at which a hysteresis layer stays cleanly below heavy
/// aliasing (4× of 44.1 kHz). Below this, readouts warn.
pub const HYSTERESIS_MIN_CLEAN_RATE_HZ: f64 = 176_400.0;
/// Hysteresis layer: bass EQ pair corner range, Hz.
pub const HYSTERESIS_MIN_EQ_HZ: f64 = 20.0;
pub const HYSTERESIS_MAX_EQ_HZ: f64 = 500.0;
/// Hysteresis layer: largest bass EQ boost into the core, dB.
pub const HYSTERESIS_MAX_EQ_DB: f64 = 12.0;
/// Hysteresis layer: largest field offset (asymmetry), in the magnetic
/// core's knee units.
pub const HYSTERESIS_MAX_ASYMMETRY: f64 = 1.0;
/// Tape machine: the tape speeds there are standard EQ curves for, ips.
pub const TAPE_SPEEDS_IPS: [f64; 4] = [3.75, 7.5, 15.0, 30.0];
/// Tape machine: formulation range, the treble saturation output level at
/// 10 kHz below the 1 kHz maximum output level at 15 ips IEC, dB.
pub const TAPE_MIN_SOL_GAP_DB: f64 = -3.0;
pub const TAPE_MAX_SOL_GAP_DB: f64 = 16.0;
/// Tape machine: record bias range against the standard alignment, dB of
/// over-bias at the alignment wavelength (negative: under-bias).
pub const TAPE_MIN_BIAS_DB: f64 = -3.0;
pub const TAPE_MAX_BIAS_DB: f64 = 6.0;
/// Tape machine: head bump range (dB, Hz).
pub const TAPE_MAX_HEAD_BUMP_DB: f64 = 6.0;
pub const TAPE_MIN_HEAD_BUMP_HZ: f64 = 5.0;
pub const TAPE_MAX_HEAD_BUMP_HZ: f64 = 300.0;
/// Tape machine: playback gap length range, micrometres.
pub const TAPE_MAX_GAP_UM: f64 = 10.0;
/// Tape formulations: `(id, name, SOL gap dB)` (the gap as
/// [`TapeMachine::sol_gap_db`]), from datasheet figures. Professional tape
/// is quoted at 15 ips NAB (50 us): high output 12 dB MOL against 12 dB SOL
/// (gap 0), high output mastering 12.5 against 10.5 (gap 2; its 1 kHz
/// headroom is higher, its treble saturates sooner). The NAB curve's
/// reference flux at 10 kHz sits 2.5 dB lower than IEC's (35 us), so the IEC
/// gaps are 2.5 dB larger. Long play tape is quoted only at 7.5 ips, where
/// its gap is 1 dB under high output tape's.
pub const TAPE_FORMULATIONS: [(&str, &str, f64); 3] = [
    ("long_play", "Long play", 1.5),
    ("high_output", "High output", 2.5),
    ("mastering", "High output mastering", 4.5),
];

/// A flux (core saturation) layer, calibrated from one number: H3 in dBc
/// for a sine at `calibration_hz` and `calibration_level_db`.
///
/// Two forms: without `transformer` it is a current-driven core (a tape
/// record head: a low shelf, its saturator and the exact inverse shelf);
/// with it, a voltage-driven transformer core (the flux is the integral of
/// the winding voltage and the distortion is the magnetising current
/// through the source impedance, [`flux_link`] module docs).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FluxLayer {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Preset this layer started from (`null`: built by hand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    /// Record head: the low-shelf corner, Hz (1..=5000), the boost starts
    /// below it. Transformer: the core's small-signal bass corner, Hz, where
    /// the primary inductance meets the source and load (`f_L`).
    pub corner_hz: f64,
    /// Record head: low-frequency boost of the shelf, dB (0..=40); the
    /// boost flattens out below `corner_hz / 10^(boost/20)`. Not used by a
    /// transformer (its flux stops rising at `corner_hz` by itself).
    pub max_boost_db: f64,
    /// H3 for a sine at `calibration_hz` and `calibration_level_db`, dBc
    /// (-120..=-3).
    pub target_h3_db: f64,
    /// Calibration frequency, Hz (5..=1000).
    pub calibration_hz: f64,
    /// Level of the calibration sine, dBFS (-40..=30; 0, the default, is
    /// full scale). A core quoted at rated power with 0 dBFS below it is
    /// calibrated above full scale.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub calibration_level_db: f64,
    /// Transformer form: `target_h3_db` is the THD (H2 to H15) rather than
    /// H3 (a biased single-ended core's distortion is mostly H2, and a
    /// transformer's rated "1 % at full power" is its THD). Ignored by the
    /// record-head form.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub calibration_thd: bool,
    /// The voltage-driven transformer form and its core (`null`: the record
    /// head form).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub transformer: Option<TransformerCore>,
    /// Follow the output stage's transformer: with it on and an enabled
    /// output stage with `low_hz`, `corner_hz`, `target_h3_db` and
    /// `calibration_hz` derive from `low_hz` and the core size
    /// ([`flux_link`], [`FluxLayer::resolved`]); `null` or off: these
    /// fields apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub follow_output: Option<FluxOutputLink>,
}

/// A tape magnetic hysteresis layer (Jiles-Atherton model), calibrated from
/// H3 in dBc for a 0 dBFS sine at `calibration_hz` (at `amount = 1`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HysteresisLayer {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Preset this layer started from (`null`: built by hand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub preset: Option<String>,
    /// Saturation character (0..=1): lower emphasizes Rayleigh pinning across
    /// levels; higher pushes deeper into the soft Langevin knee near 0 dBFS.
    pub saturation: f64,
    /// Hysteresis loop width (0..=1): 0 is anhysteretic Langevin saturation;
    /// 1 gives a wide magnetic loop.
    pub width: f64,
    /// Scale of the layer's distortion residual (0..=1).
    #[serde(default = "one")]
    pub amount: f64,
    /// H3 for a 0 dBFS sine at `calibration_hz` (at `amount = 1`), dBc
    /// (-120..=-10).
    pub target_h3_db: f64,
    /// Calibration frequency, Hz (20..=5000).
    pub calibration_hz: f64,
    /// Record/playback EQ pair around the core: a low-shelf boost into the
    /// magnetic core and its exact inverse after it, so the music's
    /// response stays flat and only the distortion rises toward the bass
    /// (`null`, disabled or 0 dB: off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bass_eq: Option<HysteresisBassEq>,
    /// DC offset of the core's field, in units of its saturation knee
    /// (-1..=1, whatever the drive; `null` or 0: symmetric, no even orders).
    /// Adds H2 (and the other even orders) with a phase that holds across
    /// levels; the sign flips its polarity. The drive is calibrated without
    /// it, so the H3 target holds for the symmetric core (the offset moves
    /// H3 a little at large values); an offset that makes the layer expand
    /// is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub asymmetry: Option<f64>,
    /// The tape machine around the core (`null` or disabled: an ideal
    /// machine, flat record and playback, no treble pre-emphasis): speed, EQ
    /// standard, formulation, record bias, head bump and playback gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub machine: Option<TapeMachine>,
}

/// Tape EQ standard: its record and playback time constants at each speed
/// ([`TapeMachine::time_constants_us`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum TapeEq {
    /// NAB: 50 us treble and 3180 us bass at 15 and 7.5 ips, 90 us and
    /// 3180 us at 3.75 ips.
    Nab,
    /// IEC (CCIR): 35 us at 15 ips, 70 us at 7.5 ips, 90 us and 3180 us at
    /// 3.75 ips, no bass time constant above 3.75 ips.
    #[default]
    Iec,
    /// AES: 17.5 us at 30 ips, no bass time constant.
    Aes,
}

/// The tape machine of a hysteresis layer. The record EQ pre-emphasizes
/// the treble (and, for NAB, the bass) into the core so the playback is
/// flat for small signals: the core's field at frequency `f` is the
/// standard flux curve over the tape's record losses, so hot treble
/// saturates first (the treble saturation output level, SOL, sits below
/// the 1 kHz maximum output level, MOL) and the distortion leaves through
/// the inverse. Bias, head bump and gap loss are the machine's own
/// playback response, on the music too.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TapeMachine {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Tape speed, ips (3.75, 7.5, 15 or 30).
    pub speed_ips: f64,
    /// EQ standard (AES only at 30 ips; NAB has no 30 ips curve).
    pub eq: TapeEq,
    /// Formulation: the treble saturation output level at 10 kHz below the
    /// 1 kHz maximum output level (3 % H3), dB, at 15 ips IEC (-3..=16;
    /// [`TAPE_FORMULATIONS`]). Other speeds and curves follow by wavelength
    /// and EQ.
    pub sol_gap_db: f64,
    /// Record bias against the standard alignment, dB of over-bias at the
    /// alignment wavelength (10 kHz at 15 ips; -3..=6, 0: aligned).
    /// Over-bias loses treble and saturates it earlier, with a narrower
    /// loop; under-bias lifts the treble and widens the loop (more
    /// distortion).
    #[serde(default)]
    pub bias_db: f64,
    /// Head bump: the playback head's low-frequency contour ripple, dB of
    /// its peak (0..=6; 0: none).
    #[serde(default)]
    pub head_bump_db: f64,
    /// Head bump peak frequency, Hz (5..=300; `null`: 3.33 Hz per ips, as a
    /// head contour of about 7.6 mm gives).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub head_bump_hz: Option<f64>,
    /// Playback head gap length, micrometres (0..=10; 0: no gap loss). The
    /// gap averages the flux over its length: `sin(x)/x` with
    /// `x = pi gap f / speed`.
    #[serde(default)]
    pub gap_um: f64,
}

impl Default for TapeMachine {
    fn default() -> Self {
        Self {
            enabled: true,
            speed_ips: 15.0,
            eq: TapeEq::Iec,
            sol_gap_db: 2.5,
            bias_db: 0.0,
            head_bump_db: 0.0,
            head_bump_hz: None,
            gap_um: 0.0,
        }
    }
}

impl TapeMachine {
    /// The playback (and record) time constants `(treble, bass)` of its EQ
    /// at its speed, microseconds (`bass` `None`: none); `Err` for a
    /// combination no standard defines.
    pub fn time_constants_us(&self) -> Result<(f64, Option<f64>), String> {
        let v = self.speed_ips;
        let at = |s: f64| (v - s).abs() < 1e-9;
        match self.eq {
            TapeEq::Aes if at(30.0) => Ok((17.5, None)),
            TapeEq::Aes => Err("machine.eq aes is a 30 ips curve".into()),
            _ if at(30.0) => Err("machine: at 30 ips the EQ is aes".into()),
            TapeEq::Nab if at(15.0) || at(7.5) => Ok((50.0, Some(3180.0))),
            TapeEq::Iec if at(15.0) => Ok((35.0, None)),
            TapeEq::Iec if at(7.5) => Ok((70.0, None)),
            _ if at(3.75) => Ok((90.0, Some(3180.0))),
            _ => Err(format!(
                "machine.speed_ips must be one of 3.75, 7.5, 15, 30 (got {v})"
            )),
        }
    }

    /// The head bump's peak frequency, Hz.
    pub fn head_bump_hz(&self) -> f64 {
        self.head_bump_hz.unwrap_or(10.0 / 3.0 * self.speed_ips)
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        if !TAPE_SPEEDS_IPS.contains(&self.speed_ips) {
            return Err(format!(
                "machine.speed_ips must be one of 3.75, 7.5, 15, 30 (got {})",
                self.speed_ips
            ));
        }
        self.time_constants_us()?;
        let range = |name: &str, v: f64, lo: f64, hi: f64| {
            if v.is_finite() && (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(format!(
                    "machine.{name} must be between {lo} and {hi} (got {v})"
                ))
            }
        };
        range(
            "sol_gap_db",
            self.sol_gap_db,
            TAPE_MIN_SOL_GAP_DB,
            TAPE_MAX_SOL_GAP_DB,
        )?;
        range("bias_db", self.bias_db, TAPE_MIN_BIAS_DB, TAPE_MAX_BIAS_DB)?;
        range(
            "head_bump_db",
            self.head_bump_db,
            0.0,
            TAPE_MAX_HEAD_BUMP_DB,
        )?;
        if let Some(hz) = self.head_bump_hz {
            range(
                "head_bump_hz",
                hz,
                TAPE_MIN_HEAD_BUMP_HZ,
                TAPE_MAX_HEAD_BUMP_HZ,
            )?;
        }
        range("gap_um", self.gap_um, 0.0, TAPE_MAX_GAP_UM)
    }
}

/// The bass EQ pair of a hysteresis layer: a 12 dB/oct low shelf (unity at
/// 1 kHz) in front of the core and its exact inverse after it. Harmonic
/// `k` of a tone at `f` rises by about `(k-th order's level slope + 1) ×`
/// the boost at `f`, minus the boost at `k f`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HysteresisBassEq {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Shelf corner, Hz (20..=500): the boost starts below it.
    pub hz: f64,
    /// Boost into the core below the corner, dB (0..=12; 0 = off).
    pub db: f64,
}

impl Default for HysteresisBassEq {
    fn default() -> Self {
        Self {
            enabled: true,
            hz: 120.0,
            db: 3.0,
        }
    }
}

impl HysteresisBassEq {
    /// Whether it changes the sound.
    pub fn is_on(&self) -> bool {
        self.enabled && self.db != 0.0
    }

    /// Check its ranges; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        if !self.hz.is_finite() || !(HYSTERESIS_MIN_EQ_HZ..=HYSTERESIS_MAX_EQ_HZ).contains(&self.hz)
        {
            return Err(format!(
                "bass_eq.hz must be between {HYSTERESIS_MIN_EQ_HZ} and {HYSTERESIS_MAX_EQ_HZ} Hz (got {})",
                self.hz
            ));
        }
        if !self.db.is_finite() || !(0.0..=HYSTERESIS_MAX_EQ_DB).contains(&self.db) {
            return Err(format!(
                "bass_eq.db must be between 0 and {HYSTERESIS_MAX_EQ_DB} dB (got {})",
                self.db
            ));
        }
        Ok(())
    }
}

impl HysteresisLayer {
    /// The bass EQ pair when it is on.
    pub fn active_bass_eq(&self) -> Option<HysteresisBassEq> {
        self.bass_eq.filter(HysteresisBassEq::is_on)
    }

    /// The field offset (0 when unset).
    pub fn asymmetry(&self) -> f64 {
        self.asymmetry.unwrap_or(0.0)
    }

    /// The tape machine when it is on.
    pub fn active_machine(&self) -> Option<TapeMachine> {
        self.machine.filter(|m| m.enabled)
    }
}

fn is_zero_f64(x: &f64) -> bool {
    *x == 0.0
}

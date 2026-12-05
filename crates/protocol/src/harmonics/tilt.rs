//! Per-order harmonic tilt shelves.

use super::*;

/// Tilt of a Chebyshev layer: low-shelf corner range, Hz (fundamental
/// frequency; the rise starts below it).
pub const TILT_LOW_MIN_HZ: f64 = 20.0;
pub const TILT_LOW_MAX_HZ: f64 = 2_000.0;
/// Tilt: high-shelf corner range, Hz (fundamental frequency; the rise starts
/// above it).
pub const TILT_HIGH_MIN_HZ: f64 = 200.0;
pub const TILT_HIGH_MAX_HZ: f64 = 20_000.0;
/// Tilt: largest rise or cut of either shelf, dB.
pub const TILT_MAX_DB: f64 = 24.0;
/// Tilt: the shelf slopes on offer, dB/oct (shelf order 1..=4).
pub const TILT_SLOPES: [u8; 4] = [6, 12, 18, 24];
/// Tilt: a low shelf's slope when `slope` is omitted, dB/oct.
pub const TILT_LOW_DEFAULT_SLOPE: u8 = 12;
/// Tilt: a high shelf's slope when `slope` is omitted, dB/oct.
pub const TILT_HIGH_DEFAULT_SLOPE: u8 = 6;

/// One shelf of a [`HarmonicsTilt`]: a corner and how far the harmonics
/// rise (or, negative, fall) beyond it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TiltShelf {
    /// Corner, Hz, as a fundamental frequency: harmonic `k`'s filter has
    /// its corner at `k × hz`.
    pub hz: f64,
    /// Rise beyond the corner, dB (-24..=24; 0 = no shelf).
    pub db: f64,
    /// Slope, dB/oct: 6, 12, 18 or 24, the shelf's order times 6 (omitted:
    /// 12 for a low shelf, 6 for a high one). It is the asymptote: a shelf
    /// of order `n` is the first-order curve squeezed `n` times closer to
    /// its corner, so its steepest slope is `slope × (R − 1)/(R + 1)`,
    /// `R = 10^{|db|/20}`: a small rise only rises over fewer octaves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub slope: Option<u8>,
}

impl TiltShelf {
    /// A shelf at the default slope.
    pub fn new(hz: f64, db: f64) -> Self {
        Self {
            hz,
            db,
            slope: None,
        }
    }

    /// The shelf's order (1..=4): its slope (`default` when omitted) over 6
    /// dB/oct, clamped (validation rejects any other slope).
    pub fn order(&self, default: u8) -> usize {
        usize::from(self.slope.unwrap_or(default) / 6).clamp(1, 4)
    }
}

/// A per-order override of a [`HarmonicsTilt`]: both shelves for one order
/// (the low one applies whatever the order's parity).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OrderTilt {
    pub low: TiltShelf,
    pub high: TiltShelf,
}

/// How a Chebyshev layer's harmonic levels change with frequency. Each
/// order's distortion term goes through its own filter `G_k`: a low shelf
/// and a high shelf (12 and 6 dB/oct unless their `slope` says otherwise),
/// unity at `k × 1 kHz`, so harmonic
/// `k` of a 0 dBFS sine at `f` is `h_k + 20 log10 |G_k(k f)|` dBc (relative
/// to the input level). The layer's levels hold at 1 kHz. The terms carry no
/// linear part, so small signals keep a flat response.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsTilt {
    /// Rise toward low frequencies (`hz` 20..=2000): `slope` (default 12)
    /// dB/oct below the corner until it reaches `db`. Odd orders only,
    /// unless `low_even`.
    pub low: TiltShelf,
    /// Rise toward high frequencies (`hz` 200..=20000): `slope` (default 6)
    /// dB/oct above the corner until it reaches `db`. Every order.
    pub high: TiltShelf,
    /// The low shelf applies to the even orders too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub low_even: bool,
    /// Per-order overrides, H2..=H9 (`null`: the layer's shelves).
    #[serde(default, skip_serializing_if = "HarmonicsTilt::no_overrides")]
    #[cfg_attr(
        feature = "ts",
        ts(as = "Option<[Option<OrderTilt>; HARMONICS_ORDERS]>", optional)
    )]
    pub orders: [Option<OrderTilt>; HARMONICS_ORDERS],
}

impl Default for HarmonicsTilt {
    /// Flat: both shelves at 0 dB (low corner 100 Hz, high corner 2 kHz).
    fn default() -> Self {
        Self {
            low: TiltShelf::new(100.0, 0.0),
            high: TiltShelf::new(2_000.0, 0.0),
            low_even: false,
            orders: [None; HARMONICS_ORDERS],
        }
    }
}

impl HarmonicsTilt {
    fn no_overrides(orders: &[Option<OrderTilt>; HARMONICS_ORDERS]) -> bool {
        orders.iter().all(Option::is_none)
    }

    /// The shelves of order `k` (2..=9): its override, else the layer's
    /// (the low shelf only on odd orders unless `low_even`).
    pub fn order_shelves(&self, k: usize) -> OrderTilt {
        if let Some(o) = self.orders.get(k.wrapping_sub(2)).copied().flatten() {
            return o;
        }
        let low_db = if k % 2 == 1 || self.low_even {
            self.low.db
        } else {
            0.0
        };
        OrderTilt {
            low: TiltShelf {
                db: low_db,
                ..self.low
            },
            high: self.high,
        }
    }

    /// Drop every `slope` that changes nothing (at its shelf's default, or
    /// on a shelf at 0 dB).
    pub fn omit_silent_slopes(&mut self) {
        let omit = |s: &mut TiltShelf, default: u8| {
            if s.db == 0.0 || s.slope == Some(default) {
                s.slope = None;
            }
        };
        omit(&mut self.low, TILT_LOW_DEFAULT_SLOPE);
        omit(&mut self.high, TILT_HIGH_DEFAULT_SLOPE);
        for o in self.orders.iter_mut().flatten() {
            omit(&mut o.low, TILT_LOW_DEFAULT_SLOPE);
            omit(&mut o.high, TILT_HIGH_DEFAULT_SLOPE);
        }
    }

    /// Whether every order's filter is unity (both shelves at 0 dB).
    pub fn is_flat(&self) -> bool {
        (2..=HARMONICS_MAX_ORDER).all(|k| {
            let o = self.order_shelves(k);
            o.low.db == 0.0 && o.high.db == 0.0
        })
    }

    /// Check every shelf's range; `Err` names the field.
    pub fn validate(&self) -> Result<(), String> {
        let check = |name: &str, s: &TiltShelf, lo: f64, hi: f64| {
            if !s.hz.is_finite() || !(lo..=hi).contains(&s.hz) {
                return Err(format!(
                    "{name}.hz must be between {lo} and {hi} Hz (got {})",
                    s.hz
                ));
            }
            if !s.db.is_finite() || s.db.abs() > TILT_MAX_DB {
                return Err(format!(
                    "{name}.db must be between -{TILT_MAX_DB} and {TILT_MAX_DB} dB (got {})",
                    s.db
                ));
            }
            if let Some(v) = s.slope
                && !TILT_SLOPES.contains(&v)
            {
                return Err(format!(
                    "{name}.slope must be 6, 12, 18 or 24 dB/oct (got {v})"
                ));
            }
            Ok(())
        };
        check("tilt.low", &self.low, TILT_LOW_MIN_HZ, TILT_LOW_MAX_HZ)?;
        check("tilt.high", &self.high, TILT_HIGH_MIN_HZ, TILT_HIGH_MAX_HZ)?;
        for (i, o) in self.orders.iter().enumerate() {
            if let Some(o) = o {
                let name = format!("tilt.orders[{i}] (H{})", i + 2);
                check(
                    &format!("{name}.low"),
                    &o.low,
                    TILT_LOW_MIN_HZ,
                    TILT_LOW_MAX_HZ,
                )?;
                check(
                    &format!("{name}.high"),
                    &o.high,
                    TILT_HIGH_MIN_HZ,
                    TILT_HIGH_MAX_HZ,
                )?;
            }
        }
        Ok(())
    }
}

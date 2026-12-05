//! Which `(input rate, output rate)` pairs a rate ladder may offer, and the
//! limits on a rational ratio.

use audivane_protocol::MAX_OUTPUT_RATE;
use audivane_protocol::RateRatio;

/// Largest `up` or `down` of a rational ratio the engine opens a device
/// for (44.1k -> 768k is 2560/147).
pub const MAX_RATIONAL_TERM: u32 = 4096;

/// Every output rate a ratio ladder can offer: the multiples ×1..=16 of
/// [`audivane_protocol::ALLOWED_RATES`] up to 768 kHz, then
/// [`audivane_protocol::HIGH_OUTPUT_RATES`] (×32 and ×64 of 44.1 and
/// 48 kHz, up to [`audivane_protocol::MAX_OUTPUT_RATE`]): the rates the
/// driver probes a device for (continuous-range devices and the loopback
/// report them all). Other multiples above 768 kHz (44.1 kHz ×24) are no
/// DAC rate and never offered: a ratio that lands there falls back down
/// its ladder.
pub const MASK_OUTPUT_RATES: [u32; 36] = [
    44_100, 48_000, 88_200, 96_000, 132_300, 144_000, 176_400, 192_000, 220_500, 240_000, 264_600,
    288_000, 308_700, 336_000, 352_800, 384_000, 396_900, 432_000, 441_000, 480_000, 485_100,
    528_000, 529_200, 573_300, 576_000, 617_400, 624_000, 661_500, 672_000, 705_600, 720_000,
    768_000, 1_411_200, 1_536_000, 2_822_400, 3_072_000,
];

const _: () = assert!(MASK_OUTPUT_RATES.len() <= u64::BITS as usize);
const _: () =
    assert!(MASK_OUTPUT_RATES[MASK_OUTPUT_RATES.len() - 1] == audivane_protocol::MAX_OUTPUT_RATE);

/// Which `(input rate, output rate)` pairs the configured DSP chain can be
/// built for: inputs from [`audivane_protocol::ALLOWED_RATES`] (the graph
/// rates), outputs from [`MASK_OUTPUT_RATES`], one bit per pair. The control
/// side computes it from the upsampler designs (preset ratio rules, the
/// rational cost limit, both A/B sides), so a ratio ladder never offers a
/// ratio whose chain would fail to build. ×1 always counts as buildable; any
/// other pair outside the two lists does not, except under [`Self::ALL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RatePairMask {
    rows: [u64; 10],
    unlisted: bool,
}

const _: () = assert!(audivane_protocol::ALLOWED_RATES.len() == 10);

impl RatePairMask {
    /// Every pair buildable (no restriction).
    pub const ALL: Self = Self {
        rows: [u64::MAX; 10],
        unlisted: true,
    };

    /// No pair buildable but x1.
    pub const NONE: Self = Self {
        rows: [0; 10],
        unlisted: false,
    };

    fn bit(input: u32, output: u32) -> Option<(usize, u64)> {
        let i = audivane_protocol::ALLOWED_RATES
            .iter()
            .position(|&r| r == input)?;
        let o = MASK_OUTPUT_RATES.iter().position(|&r| r == output)?;
        Some((i, 1 << o))
    }

    /// The mask with exactly the pairs for which `ok(input, output)` holds.
    pub fn from_fn(mut ok: impl FnMut(u32, u32) -> bool) -> Self {
        let mut mask = Self {
            rows: [0; 10],
            unlisted: false,
        };
        for &i in audivane_protocol::ALLOWED_RATES {
            for o in MASK_OUTPUT_RATES {
                if i == o || ok(i, o) {
                    let (row, bit) = Self::bit(i, o).expect("listed rates");
                    mask.rows[row] |= bit;
                }
            }
        }
        mask
    }

    /// The pairs both masks allow (A/B: both sides must build).
    pub fn intersect(self, other: Self) -> Self {
        let mut rows = self.rows;
        for (r, o) in rows.iter_mut().zip(other.rows) {
            *r &= o;
        }
        Self {
            rows,
            unlisted: self.unlisted && other.unlisted,
        }
    }

    /// `self`, with `other`'s pairs from each input where `self` allows
    /// none of the pairs in `reach` but x1: a design that falls back per
    /// rate plays its fallback there, so the ladder follows the fallback's
    /// pairs.
    pub fn or_where_none(self, other: Self, reach: Self) -> Self {
        let mut rows = self.rows;
        for (i, &input) in audivane_protocol::ALLOWED_RATES.iter().enumerate() {
            let own = Self::bit(input, input).map_or(0, |(_, b)| b);
            if rows[i] & reach.rows[i] & !own == 0 {
                rows[i] |= other.rows[i];
            }
        }
        Self {
            rows,
            unlisted: self.unlisted || other.unlisted,
        }
    }

    /// Whether `input -> output` can be built.
    pub fn allows(self, input: u32, output: u32) -> bool {
        if input == output {
            return true;
        }
        match Self::bit(input, output) {
            Some((row, bit)) => self.rows[row] & bit != 0,
            None => self.unlisted,
        }
    }

    /// Whether the allowed pairs from `input` differ between the masks.
    pub fn differs_from(self, other: Self, input: u32) -> bool {
        match audivane_protocol::ALLOWED_RATES
            .iter()
            .position(|&r| r == input)
        {
            Some(row) => self.rows[row] != other.rows[row],
            None => self.unlisted != other.unlisted,
        }
    }

    /// Whether `ratio` from `input` can be built (×1 always can).
    pub fn allows_ratio(self, input: u32, ratio: RateRatio) -> bool {
        ratio.is_unity()
            || ratio
                .output_rate(input)
                .is_some_and(|out| self.allows(input, out))
    }

    /// The mask without the pair `input -> output` (a listed pair; others
    /// are left as they are).
    pub fn without(mut self, input: u32, output: u32) -> Self {
        if input != output
            && let Some((row, bit)) = Self::bit(input, output)
        {
            self.rows[row] &= !bit;
        }
        self
    }

    /// The mask with the pair `input -> output` (a listed pair; others are
    /// left as they are).
    pub fn with(mut self, input: u32, output: u32) -> Self {
        if let Some((row, bit)) = Self::bit(input, output) {
            self.rows[row] |= bit;
        }
        self
    }
}
impl Default for RatePairMask {
    fn default() -> Self {
        Self::ALL
    }
}
/// A rational ratio the engine can open a device for from `graph_rate`.
pub(super) fn rational_ok(r: RateRatio, graph_rate: u32) -> bool {
    r.up <= MAX_RATIONAL_TERM
        && r.down <= MAX_RATIONAL_TERM
        && r.output_rate(graph_rate)
            .is_some_and(|out| (8_000..=MAX_OUTPUT_RATE).contains(&out))
}

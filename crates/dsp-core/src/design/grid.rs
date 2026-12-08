//! The polyphase grid of a ratio: the only place that knows the ratio.
//!
//! With `L/M` = output rate / input rate (reduced), a kernel lives on the
//! grid at `input * L` and has L polyphase branches. An integer ratio is
//! `M = 1`.

use audivane_protocol::RateRatio;

/// The grid of `ratio` from one source rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub ratio: RateRatio,
    /// L, the polyphase branch count.
    pub up: usize,
    /// M.
    pub down: usize,
    /// `R = max(L, M)`.
    pub design_ratio: usize,
    /// The output rate is below the source rate.
    pub decimating: bool,
    /// One of the two rates is an integer multiple of the other.
    pub multiple: bool,
    outer: Option<RateRatio>,
}

impl Grid {
    pub fn new(source_rate: u32, ratio: RateRatio) -> Self {
        let up = ratio.up as usize;
        let down = ratio.down as usize;
        let src = u64::from(source_rate);
        let out = src * u64::from(ratio.up) / u64::from(ratio.down);
        let (hi, lo) = (src.max(out), src.min(out));
        Self {
            ratio,
            up,
            down,
            design_ratio: up.max(down),
            decimating: ratio.is_decimating(),
            multiple: lo > 0 && hi.is_multiple_of(lo),
            outer: None,
        }
    }

    pub(crate) fn primary(source: u32, outer: RateRatio, rung: u32) -> Self {
        let external = Self::new(source, outer);
        let mut grid = Self::new(source, RateRatio::integer(rung));
        grid.outer = Some(outer);
        grid.decimating = external.decimating;
        grid.multiple = external.multiple;
        grid.design_ratio = grid.reference_ratio().ceil() as usize;
        grid
    }

    pub(crate) fn is_primary(self) -> bool {
        self.outer.is_some()
    }

    pub(crate) fn external_ratio(self) -> RateRatio {
        self.outer.unwrap_or(self.ratio)
    }

    /// Grid rate over the lower of the external rates.
    pub(crate) fn reference_ratio(self) -> f64 {
        self.outer.map_or(self.design_ratio as f64, |outer| {
            self.up as f64 / outer.as_f64().min(1.0)
        })
    }

    pub(crate) fn fixed_taps(self, taps: usize) -> usize {
        self.outer.map_or_else(
            || taps.saturating_mul(self.down),
            |outer| {
                let num = taps as u128 * self.up as u128 * u128::from(outer.down);
                let den = u128::from(outer.up);
                ((num + den / 2) / den).min(usize::MAX as u128) as usize
            },
        )
    }
}

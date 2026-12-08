//! Rate sets and ratio ladders that do not allocate, so the RT thread can
//! work out what an open would pick.

use audivane_protocol::ipc::DeviceCapabilities;
use audivane_protocol::{MAX_OUTPUT_RATE, RateRatio, SampleFormat};

use super::rate_mask::{MASK_OUTPUT_RATES, RatePairMask, rational_ok};

/// Most entries a ratio ladder has: one per probed rate and ×1
/// ([`max_rate_any_ladder`]), or the integer fallbacks.
pub const MAX_RUNGS: usize = 64;

/// A ratio ladder, or a set of its entries, without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rungs {
    items: [RateRatio; MAX_RUNGS],
    len: usize,
}

impl Rungs {
    pub const EMPTY: Self = Self {
        items: [RateRatio::ONE; MAX_RUNGS],
        len: 0,
    };

    /// Appends `q` (ignored when full; ladders are shorter).
    pub fn push(&mut self, q: RateRatio) {
        debug_assert!(
            self.len < MAX_RUNGS,
            "ratio ladder over {MAX_RUNGS} entries"
        );
        if self.len < MAX_RUNGS {
            self.items[self.len] = q;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[RateRatio] {
        &self.items[..self.len]
    }

    pub fn contains(&self, q: RateRatio) -> bool {
        self.as_slice().contains(&q)
    }
}

/// The rates a device plays, as a set over [`MASK_OUTPUT_RATES`] (the rates
/// the driver probes a device for; other rates are left out). `Copy`, so the
/// RT thread can work out what an open would pick without allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceRates(u64);

impl DeviceRates {
    /// The listed rates among `rates`; `None` when there are none.
    pub fn from_rates(rates: impl IntoIterator<Item = u32>) -> Option<Self> {
        let mut bits = 0u64;
        for rate in rates {
            if let Some(i) = MASK_OUTPUT_RATES.iter().position(|&r| r == rate) {
                bits |= 1 << i;
            }
        }
        (bits != 0).then_some(Self(bits))
    }

    /// The probed rates the device plays in one of `formats` (empty: the
    /// driver's format preference), the check ALSA's open plan makes
    /// ([`crate::output_plan::plan_open`]). `None` without a probe or such a
    /// rate.
    pub fn playable(caps: Option<&DeviceCapabilities>, formats: &[SampleFormat]) -> Option<Self> {
        let caps = caps?;
        let formats: &[SampleFormat] = if formats.is_empty() {
            &crate::output_plan::FORMAT_PREFERENCE
        } else {
            formats
        };
        Self::from_rates(
            caps.rates
                .iter()
                .map(|r| r.rate)
                .filter(|&rate| formats.iter().any(|&f| caps.supports(rate, f))),
        )
    }

    pub fn contains(self, rate: u32) -> bool {
        MASK_OUTPUT_RATES
            .iter()
            .position(|&r| r == rate)
            .is_some_and(|i| self.0 & (1 << i) != 0)
    }

    /// The rates, ascending.
    pub fn iter(self) -> impl Iterator<Item = u32> + Clone {
        MASK_OUTPUT_RATES
            .into_iter()
            .enumerate()
            .filter(move |(i, _)| self.0 & (1 << i) != 0)
            .map(|(_, r)| r)
    }

    /// The rates, descending.
    pub fn iter_desc(self) -> impl Iterator<Item = u32> + Clone {
        MASK_OUTPUT_RATES
            .into_iter()
            .enumerate()
            .rev()
            .filter(move |(i, _)| self.0 & (1 << i) != 0)
            .map(|(_, r)| r)
    }
}

/// The ratio ladder of [`audivane_protocol::RateTarget::MaxRateAny`] from `graph_rate` on a
/// device that plays `device_rates`. Candidates are the device rates at or
/// below `cap` (and the engine's highest output rate) that the chain can be
/// built for. The source's own family comes first: its integer multiples
/// above ×1 (up to `max_ratio`), highest first. The other family (rates that
/// are not a multiple of the source rate, reached by a fractional ratio)
/// comes first only when no integer multiple above ×1 is playable, or when
/// its best rate is at least twice the source family's best. Then ×1, then
/// rates below the source rate (decimation), for a device that cannot play
/// the source rate itself.
pub fn max_rate_any_ladder(
    graph_rate: u32,
    cap: u32,
    device_rates: &[u32],
    max_ratio: u32,
    buildable: RatePairMask,
) -> Vec<RateRatio> {
    let mut rates: Vec<u32> = device_rates.to_vec();
    rates.sort_unstable_by(|a, b| b.cmp(a));
    rates.dedup();
    max_rate_any_rungs(graph_rate, cap, rates.into_iter(), max_ratio, buildable)
        .as_slice()
        .to_vec()
}

/// [`max_rate_any_ladder`] over `rates_desc` (descending, no repeats),
/// without allocating.
pub(super) fn max_rate_any_rungs(
    graph_rate: u32,
    cap: u32,
    rates_desc: impl Iterator<Item = u32> + Clone,
    max_ratio: u32,
    buildable: RatePairMask,
) -> Rungs {
    let candidates = rates_desc
        .filter(move |&r| r <= cap.min(MAX_OUTPUT_RATE) && r != graph_rate)
        .filter(move |&r| buildable.allows(graph_rate, r));
    let ratio = move |r: u32| RateRatio::from_rates(graph_rate, r);
    let same = candidates
        .clone()
        .map(ratio)
        .filter(move |q| q.is_integer() && q.up > 1 && q.up <= max_ratio.max(1));
    let other = candidates
        .clone()
        .filter(move |&r| r > graph_rate)
        .map(ratio)
        .filter(move |q| !q.is_integer() && rational_ok(*q, graph_rate));
    let below = candidates
        .filter(move |&r| r < graph_rate)
        .map(ratio)
        .filter(move |q| rational_ok(*q, graph_rate));
    let rate_of = |q: RateRatio| u64::from(q.output_rate(graph_rate).unwrap_or(0));
    let cross = match (same.clone().next(), other.clone().next()) {
        (None, Some(_)) => true,
        (Some(s), Some(o)) => rate_of(o) >= 2 * rate_of(s),
        _ => false,
    };
    let mut rungs = Rungs::EMPTY;
    if cross {
        other.clone().for_each(|q| rungs.push(q));
        same.for_each(|q| rungs.push(q));
    } else {
        same.for_each(|q| rungs.push(q));
        other.for_each(|q| rungs.push(q));
    }
    rungs.push(RateRatio::ONE);
    below.for_each(|q| rungs.push(q));
    rungs
}

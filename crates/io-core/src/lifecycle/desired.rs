//! What control wants: [`DesiredDspConfig`], its rate-target resolution
//! and ratio ladders, and the engine bypass leg.

use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::{DeviceCapabilities, SinkChoice};
use audivane_protocol::{RateRatio, RateTarget, resolve_rate_ratio};

use super::rate_mask::{RatePairMask, rational_ok};
use super::rungs::{DeviceRates, Rungs, max_rate_any_rungs};

/// The engine leg of the bypass resampler (`rate.bypass_resampler`): what
/// Direct and DSP off need to convert a graph rate the device does not
/// play natively themselves ([`DesiredDspConfig::bypass_landing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BypassLeg {
    /// `rate.bypass_resampler: engine`.
    pub engine: bool,
    /// The pairs the resample-only chain can be built for (the bypass
    /// mask): one pipeline of the fixed design.
    pub buildable: RatePairMask,
    /// The configured allowed graph rates, one bit per
    /// [`audivane_protocol::ALLOWED_RATES`] entry ([`Self::allowed_bits`]).
    pub allowed: u16,
}

impl BypassLeg {
    /// No engine leg: Direct and DSP off play x1 only (PipeWire converts).
    pub const OFF: Self = Self {
        engine: false,
        buildable: RatePairMask::NONE,
        allowed: 0,
    };

    /// The [`Self::allowed`] bits of `rates`.
    pub fn allowed_bits(rates: &[u32]) -> u16 {
        audivane_protocol::ALLOWED_RATES
            .iter()
            .enumerate()
            .filter(|(_, r)| rates.contains(r))
            .fold(0, |bits, (i, _)| bits | (1 << i))
    }

    fn allows_rate(self, rate: u32) -> bool {
        audivane_protocol::ALLOWED_RATES
            .iter()
            .position(|&r| r == rate)
            .is_some_and(|i| self.allowed & (1 << i) != 0)
    }
}

impl Default for BypassLeg {
    fn default() -> Self {
        Self::OFF
    }
}
/// Desired DSP rate-target snapshot propagated from control to RT with a
/// monotonic generation counter so Direct <-> DSP transitions never consult
/// stale startup configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesiredDspConfig {
    pub dsp_enabled: bool,
    pub rate_target: RateTarget,
    pub max_ratio: u32,
    pub generation: u64,
    /// The rate pairs the chain can be built for ([`RatePairMask`]).
    pub buildable: RatePairMask,
    /// The engine bypass resampler for Direct and DSP off ([`BypassLeg`]).
    pub bypass: BypassLeg,
}

impl Default for DesiredDspConfig {
    fn default() -> Self {
        Self {
            dsp_enabled: true,
            rate_target: RateTarget::Off,
            max_ratio: audivane_protocol::MAX_INTEGER_RATIO,
            generation: 0,
            buildable: RatePairMask::ALL,
            bypass: BypassLeg::OFF,
        }
    }
}

impl DesiredDspConfig {
    /// The config that follows `self` with `new`'s settings: the
    /// generation advances only when what steers negotiation changed (DSP
    /// on or off, the target, the ratio limit, the buildable pairs) or
    /// `force` (an edit that reopens anyway), so a volume or EQ edit never
    /// retries what a blind open found busy.
    pub fn next(self, new: Self, force: bool) -> Self {
        let same = Self {
            generation: self.generation,
            ..new
        } == self;
        Self {
            generation: if same && !force {
                self.generation
            } else {
                self.generation.wrapping_add(1)
            },
            ..new
        }
    }

    /// The config with the engine bypass resampler kept to the pairs of
    /// `keep` (the driver drops a pair whose chain failed to build).
    pub fn keep_bypass(mut self, keep: RatePairMask) -> Self {
        self.bypass.buildable = self.bypass.buildable.intersect(keep);
        self
    }

    /// The config without the engine bypass resampler: what plays natively
    /// (or through the DSP chain). The rate policies start from it and add
    /// the rates the engine converts on top
    /// ([`crate::rate_caps::RatePolicies`]).
    pub fn native_only(mut self) -> Self {
        self.bypass = BypassLeg::OFF;
        self
    }

    /// Whether `sink` plays without the DSP chain: Direct, or DSP off.
    pub fn is_bypass(self, sink: SinkChoice) -> bool {
        sink == SinkChoice::Direct || !self.dsp_enabled
    }

    /// Where the engine bypass resampler takes `graph_rate` for Direct and
    /// DSP off, on a device that plays `rates` (`None`: no probe): the
    /// native rate PipeWire's move would pick (the configured allowed rate
    /// the device plays, the rate itself or the next higher one, else the
    /// closest; any native engine rate when no configured one is native,
    /// as the effective policy widens), when the resample-only chain can be
    /// built for that pair ([`BypassLeg::buildable`]). `None` when the
    /// device plays `graph_rate` natively (x1, bit-perfect), without the
    /// engine leg, without a probe, or for a pair it cannot build (PipeWire
    /// converts then). The rate arbiter, the effective policies and the
    /// open ladder all decide through this one function, so they agree.
    /// Allocation-free.
    pub fn bypass_landing(self, graph_rate: u32, rates: Option<DeviceRates>) -> Option<u32> {
        let leg = self.bypass;
        if !leg.engine {
            return None;
        }
        let rates = rates?;
        if rates.contains(graph_rate) {
            return None;
        }
        let pick = |configured_only: bool| {
            let mut closest: Option<(u32, u32)> = None;
            for &r in audivane_protocol::ALLOWED_RATES {
                if !rates.contains(r) || (configured_only && !leg.allows_rate(r)) {
                    continue;
                }
                if r >= graph_rate {
                    // Ascending: the first one at or above is the next higher.
                    return Some(r);
                }
                let d = r.abs_diff(graph_rate);
                if closest.is_none_or(|(_, best)| d < best) {
                    closest = Some((r, d));
                }
            }
            closest.map(|(r, _)| r)
        };
        let out = pick(true).or_else(|| pick(false))?;
        let ratio = RateRatio::from_rates(graph_rate, out);
        (rational_ok(ratio, graph_rate) && leg.buildable.allows(graph_rate, out)).then_some(out)
    }

    /// Resolve the output/input ratio for `(sink, graph_rate)`, without
    /// knowing the device. Integer ratios are clamped to `max_ratio`; a
    /// rational ratio is kept when it gives a whole output rate within the
    /// engine's limits, else 1. A rational ratio the chain cannot be built
    /// for ([`Self::buildable`]) also resolves to 1. Direct and DSP off
    /// resolve to 1: their engine leg depends on what the device plays
    /// natively, so only [`Self::ladder`] (with the device's rates) offers
    /// it.
    pub fn resolve_ratio_for(self, sink: SinkChoice, graph_rate: u32) -> RateRatio {
        if self.is_bypass(sink) {
            return RateRatio::ONE;
        }
        let graph_rate = graph_rate.max(8_000);
        let r = resolve_rate_ratio(self.rate_target, graph_rate);
        if r.is_integer() {
            RateRatio::integer(r.up.clamp(1, self.max_ratio.max(1)))
        } else if rational_ok(r, graph_rate) && self.buildable.allows_ratio(graph_rate, r) {
            r
        } else {
            RateRatio::ONE
        }
    }

    /// The ratios to try, best first, when opening a device for
    /// `(sink, graph_rate)` ([`Self::ladder`] on the rates the device plays
    /// in one of `formats`, [`DeviceRates::playable`]).
    pub fn ratio_ladder_for(
        self,
        sink: SinkChoice,
        graph_rate: u32,
        caps: Option<&DeviceCapabilities>,
        formats: &[SampleFormat],
    ) -> Vec<RateRatio> {
        self.ladder(sink, graph_rate, DeviceRates::playable(caps, formats))
            .as_slice()
            .to_vec()
    }

    /// The ratio ladder for `(sink, graph_rate)` on a device that plays
    /// `rates` (`None`: no probe), without allocating: the resolved ratio
    /// and its fallbacks ([`crate::output_plan::ratio_ladder`]), keeping only
    /// ratios the chain can be built for ([`Self::buildable`]; ×1 always
    /// stays). With a probe, [`RateTarget::MaxRateAny`] follows
    /// [`super::rungs::max_rate_any_ladder`]. Direct and DSP off get x1, and before it,
    /// at a rate the device does not play natively, the engine bypass
    /// resampler's ratio ([`Self::bypass_landing`]).
    pub fn ladder(self, sink: SinkChoice, graph_rate: u32, rates: Option<DeviceRates>) -> Rungs {
        if self.is_bypass(sink) {
            let mut rungs = Rungs::EMPTY;
            let g = graph_rate.max(8_000);
            if let Some(out) = self.bypass_landing(g, rates) {
                rungs.push(RateRatio::from_rates(g, out));
            }
            rungs.push(RateRatio::ONE);
            return rungs;
        }
        let desired = self.resolve_ratio_for(sink, graph_rate);
        let graph_rate = graph_rate.max(8_000);
        if let (RateTarget::MaxRateAny(cap), Some(rates), SinkChoice::Dsp, true) =
            (self.rate_target, rates, sink, self.dsp_enabled)
        {
            return max_rate_any_rungs(
                graph_rate,
                cap,
                rates.iter_desc(),
                self.max_ratio,
                self.buildable,
            );
        }
        // `crate::output_plan::ratio_ladder`, kept to buildable ratios.
        let mut rungs = Rungs::EMPTY;
        let mut keep = |q: RateRatio| {
            if self.buildable.allows_ratio(graph_rate, q) {
                rungs.push(q);
            }
        };
        if desired.is_integer() {
            let mut r = desired.up.max(1);
            while r > 1 {
                keep(RateRatio::integer(r));
                r = if r.is_power_of_two() { r / 2 } else { r - 1 };
            }
        } else {
            keep(desired);
        }
        rungs.push(RateRatio::ONE);
        rungs
    }

    /// Where a fresh open for `(sink, graph_rate)` lands: the first entry of
    /// [`Self::ladder`] the device plays (`rates`, as ALSA's open plan
    /// checks it: rate and format) that is not in `refused` (what an open
    /// without a probe found the device refuses). `None` when no entry is
    /// left (the open would fail). Allocation-free.
    pub fn open_landing(
        self,
        sink: SinkChoice,
        graph_rate: u32,
        rates: Option<DeviceRates>,
        refused: &Rungs,
    ) -> Option<RateRatio> {
        let g = graph_rate.max(8_000);
        self.ladder(sink, graph_rate, rates)
            .as_slice()
            .iter()
            .copied()
            .find(|&q| {
                let plays = match (rates, q.output_rate(g)) {
                    (Some(rates), Some(out)) => rates.contains(out),
                    (None, Some(_)) => true,
                    (_, None) => false,
                };
                plays && !refused.contains(q)
            })
    }
}

//! The harmonics stage's merged Chebyshev bank and its filtered terms.

use super::HarmonicsAnalysisConfig;
use super::{
    DC_FLUSH_BELOW, HarmonicsError, LEN, Poly, T_AT_0, T_SLOPE_0, in_bank, layer_amplitudes,
};
use crate::harmonics::layer::clip::past::{PastEdge, PastReach};
use crate::harmonics::layer::tilt::{JointTerm, TiltFilter, TiltState};
use audivane_protocol::{HARMONICS_ORDERS, HarmonicsLayer};
use std::sync::Arc;

/// One filtered Chebyshev term: order `k` through `filter` (its weight
/// folded in).
#[derive(Clone, Copy, Debug)]
pub(super) struct TiltTerm {
    pub(super) k: usize,
    pub(super) filter: TiltFilter,
    /// Its weight after the filter: 1 (folded into `filter`) but with the
    /// drive following the volume ([`follow`](super::follow)), where the filter runs at
    /// unit weight and the weight moves.
    pub(super) weight: f64,
}

/// The stage's Chebyshev terms at `rate`: the amplitudes `[a2, …, a9]` of
/// the orders on the unfiltered path (summed as [`amplitudes`](super::spec::amplitudes) sums them),
/// and the filtered orders of tilted layers as `(k, filter, weight)`, one per
/// order and filter (layers with the same filter for an order share it).
type SplitTerms = ([f64; HARMONICS_ORDERS], Vec<(usize, TiltFilter, f64)>);

pub(super) fn split_terms(
    config: &HarmonicsAnalysisConfig,
    rate: f64,
) -> Result<SplitTerms, HarmonicsError> {
    let mut flat = [0.0; HARMONICS_ORDERS];
    let mut filtered: Vec<(usize, TiltFilter, f64)> = Vec::new();
    for layer in config.active_layers() {
        if let HarmonicsLayer::Chebyshev(l) = layer
            && in_bank(l, config)
        {
            for (i, a) in layer_amplitudes(l)?.into_iter().enumerate() {
                let k = i + 2;
                let filter = l
                    .tilt
                    .as_ref()
                    .and_then(|t| TiltFilter::new(&t.order_shelves(k), k, rate));
                match filter {
                    None => flat[i] += a,
                    Some(_) if a == 0.0 => {}
                    Some(f) => match filtered.iter_mut().find(|t| t.0 == k && t.1 == f) {
                        Some(t) => t.2 += a,
                        None => filtered.push((k, f, a)),
                    },
                }
            }
        }
    }
    Ok((flat, filtered))
}

/// The bank's terms for its joint bound ([`JointBound`](super::layer::tilt::JointBound)): the unfiltered
/// orders of `a`, then the filtered ones, even orders through the DC
/// blocker when it is on.
pub(super) fn joint_terms(
    a: &Poly,
    filtered: &[(usize, TiltFilter, f64)],
    dc_block: bool,
) -> Vec<JointTerm> {
    let even = |k: usize| dc_block && k.is_multiple_of(2);
    (2..LEN)
        .filter(|&k| a[k] != 0.0)
        .map(|k| JointTerm {
            k,
            weight: a[k],
            filter: None,
            dc_block: even(k),
        })
        .chain(filtered.iter().map(|&(k, f, w)| JointTerm {
            k,
            weight: w,
            filter: Some(f),
            dc_block: even(k),
        }))
        .collect()
}

/// The Chebyshev bank: every static Chebyshev layer merged into one table
/// of terms (module docs, "Layers" and "Tilt"), the even terms through one
/// DC blocker, plus the direct path and the overs.
#[derive(Clone, Debug)]
pub(super) struct ChebyshevBank {
    pub(super) amps: [f64; HARMONICS_ORDERS],
    /// Direct-path gain `L`.
    pub(super) linear: f64,
    /// Term weights `a_k`, indexed by order `k` (0 for `k < 2` and off).
    pub(super) coef: [f64; LEN],
    /// Highest order with a term (1: none).
    pub(super) top: usize,
    pub(super) dc_block: bool,
    pub(super) hpf_b0: f64,
    pub(super) hpf_a1: f64,
    /// One per channel.
    pub(super) dc_state: Vec<f64>,
    /// The filtered Chebyshev terms of tilted layers (empty: none, and the
    /// bank runs the untilted loop).
    pub(super) tilt: Vec<TiltTerm>,
    /// Highest order of a filtered term (1: none).
    pub(super) tilt_top: usize,
    /// Their state, `channels × tilt.len()`, channel-major.
    pub(super) tilt_state: Vec<TiltState>,
    /// How far past full scale a group that continues by itself takes the
    /// input (module docs, "Series edge"; 0: off).
    pub(super) edge: f64,
    /// A series layer's curve past full scale (module docs, "Series edge";
    /// `None`: the excess passes at unity), and its certified reach.
    pub(super) past: Option<Box<PastEdge>>,
    pub(super) reach: Option<Arc<PastReach>>,
}

impl ChebyshevBank {
    /// The bank's output for channel `c`, in place.
    #[inline(always)]
    pub(super) fn run(&mut self, c: usize, chan: &mut [f64]) {
        if self.tilt.is_empty() {
            self.run_flat(c, chan);
        } else {
            self.run_tilted(c, chan);
        }
    }

    /// Without filtered terms.
    #[inline(always)]
    fn run_flat(&mut self, c: usize, chan: &mut [f64]) {
        let Some(&z) = self.dc_state.get(c) else {
            return;
        };
        let mut z1 = z;
        for s in chan.iter_mut() {
            *s = self.flat_sample(*s, &mut z1);
        }
        if let Some(z) = self.dc_state.get_mut(c) {
            *z = z1;
        }
    }

    /// One sample of the untilted bank.
    #[inline(always)]
    fn flat_sample(&self, raw: f64, z1: &mut f64) -> f64 {
        let (linear, coef, top) = (self.linear, &self.coef, self.top);
        let x = if raw.is_finite() { raw } else { 0.0 };
        let xc = x.clamp(-1.0, 1.0);
        let over = x - xc;
        let past = if over != 0.0 {
            self.past.as_deref()
        } else {
            None
        };
        if top >= 2 {
            // Term by term: T_k by the recurrence, D_k = T_k − T_k'(0) xc − T_k(0);
            // acc[0] sums the even terms, acc[1] the odd ones.
            let two_x = 2.0 * xc;
            let (mut t_prev, mut t) = (1.0, xc);
            let mut acc = [0.0; 2];
            for k in 2..=top {
                let t_next = two_x * t - t_prev;
                t_prev = t;
                t = t_next;
                let d = t - T_SLOPE_0[k] * xc - T_AT_0[k];
                acc[k & 1] += coef[k] * d;
            }
            // Past the edge the layer's own curve, else the excess at unity.
            let mut rest = over;
            if let Some(p) = past {
                let (even, odd) = p.excess(x, xc);
                acc[0] += even;
                rest = odd;
            }
            let [e, o] = acc;
            let e = if self.dc_block {
                self.dc_step(e, z1)
            } else {
                e
            };
            linear * xc + o + e + rest
        } else if let Some(p) = past {
            let (even, odd) = p.excess(x, xc);
            linear * xc + odd + even
        } else {
            linear * xc + over
        }
    }

    /// One step of the even terms' DC blocker (TDF-II: y = b0 e + z1;
    /// z1 = −b0 e − a1 y).
    #[inline(always)]
    fn dc_step(&self, e: f64, z1: &mut f64) -> f64 {
        let (b0, a1) = (self.hpf_b0, self.hpf_a1);
        let y = b0 * e + *z1;
        *z1 = -b0 * e - a1 * y;
        // A decaying tail after silence never enters subnormals.
        if !(z1.abs() >= DC_FLUSH_BELOW && z1.is_finite()) {
            *z1 = 0.0;
        }
        y
    }

    /// With filtered terms: as [`Self::run_flat`], plus each filtered `D_k`
    /// through its filter (even ones before the DC blocker).
    #[inline(always)]
    fn run_tilted(&mut self, c: usize, chan: &mut [f64]) {
        let Some(&z) = self.dc_state.get(c) else {
            return;
        };
        let mut z1 = z;
        let ntilt = self.tilt.len();
        let Some(tst) = self.tilt_state.get_mut(c * ntilt..(c + 1) * ntilt) else {
            return;
        };
        let (linear, coef, top) = (self.linear, &self.coef, self.top);
        let top_all = top.max(self.tilt_top);
        let (b0, a1) = (self.hpf_b0, self.hpf_a1);
        let dc_block = self.dc_block;
        let tilt = &self.tilt[..];
        let past = self.past.as_deref();
        for s in chan.iter_mut() {
            let x = if s.is_finite() { *s } else { 0.0 };
            let xc = x.clamp(-1.0, 1.0);
            let over = x - xc;
            let two_x = 2.0 * xc;
            let (mut t_prev, mut t) = (1.0, xc);
            let mut d = [0.0; LEN];
            for (k, dk) in d.iter_mut().enumerate().take(top_all + 1).skip(2) {
                let t_next = two_x * t - t_prev;
                t_prev = t;
                t = t_next;
                *dk = t - T_SLOPE_0[k] * xc - T_AT_0[k];
            }
            let mut acc = [0.0; 2];
            // Past the edge the layer's own curve (its tilted terms held at
            // the edge), else the excess at unity.
            let mut rest = over;
            if over != 0.0
                && let Some(p) = past
            {
                let (even, odd) = p.excess(x, xc);
                acc[0] += even;
                rest = odd;
            }
            for k in 2..=top {
                acc[k & 1] += coef[k] * d[k];
            }
            for (term, st) in tilt.iter().zip(tst.iter_mut()) {
                acc[term.k & 1] += term.weight * term.filter.tick(st, d[term.k]);
            }
            let [e, o] = acc;
            let e = if dc_block {
                let y = b0 * e + z1;
                z1 = -b0 * e - a1 * y;
                if !(z1.abs() >= DC_FLUSH_BELOW && z1.is_finite()) {
                    z1 = 0.0;
                }
                y
            } else {
                e
            };
            *s = linear * xc + o + e + rest;
        }
        if let Some(z) = self.dc_state.get_mut(c) {
            *z = z1;
        }
    }

    /// End of a block on channel `c`: the filter states flush their
    /// decaying tails (once per block, [`TiltState::flush`]).
    #[inline]
    pub(super) fn end_block(&mut self, c: usize) {
        let ntilt = self.tilt.len();
        if let Some(tst) = self.tilt_state.get_mut(c * ntilt..(c + 1) * ntilt) {
            for st in tst {
                st.flush();
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.dc_state.fill(0.0);
        self.tilt_state.fill(TiltState::default());
    }

    /// Channel `c`'s filter states from `from`, a bank of the same build.
    /// No allocation.
    pub(super) fn copy_channel_from(&mut self, c: usize, from: &Self) {
        self.dc_state[c] = from.dc_state[c];
        let n = self.tilt.len();
        let range = c * n..(c + 1) * n;
        self.tilt_state[range.clone()].copy_from_slice(&from.tilt_state[range]);
    }

    /// One single-channel bank per channel, from its state; `self` is left
    /// without channel states.
    pub(super) fn split_channels(&mut self) -> Vec<ChebyshevBank> {
        let states = std::mem::take(&mut self.dc_state);
        let tilt_states = std::mem::take(&mut self.tilt_state);
        let ntilt = self.tilt.len();
        states
            .into_iter()
            .enumerate()
            .map(|(c, z)| ChebyshevBank {
                dc_state: vec![z],
                tilt_state: tilt_states[c * ntilt..(c + 1) * ntilt].to_vec(),
                ..self.clone()
            })
            .collect()
    }
}

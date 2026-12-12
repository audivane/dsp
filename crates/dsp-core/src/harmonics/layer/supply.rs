use super::terms_ramp::TermsRamp;
use super::tube_dynamics::{DynamicsCore, DynamicsState};
use super::{LayerKind, Split};
use crate::harmonics::LEN;

/// One layer's sag/bias curve and its supply (module docs, "Supply").
#[derive(Clone, Debug)]
pub(crate) struct Supply {
    pub(crate) cores: Vec<DynamicsCore>,
    /// Each core's index in the config's layers.
    pub(crate) indices: Vec<usize>,
    /// `channels × cores.len()`, channel-major.
    pub(super) states: Vec<DynamicsState>,
    pub(super) channels: usize,
    /// The layer's small-signal gain.
    pub(super) lambda: f64,
    /// With the drive following the volume: each core's curve terms at the
    /// drive now ([`TermsRamp`]; empty: none). `Λ` stays the reference's.
    pub(crate) terms: Vec<TermsRamp>,
}

impl Supply {
    pub(super) fn new(core: DynamicsCore, index: usize, channels: usize) -> Self {
        Self {
            lambda: core.small_signal(),
            cores: vec![core],
            indices: vec![index],
            states: vec![DynamicsState::default(); channels],
            channels,
            terms: Vec::new(),
        }
    }

    /// [`Self::run`] with the follow's terms ramping (the reference's `Λ`).
    #[inline(always)]
    fn run_follow(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        let lambda = self.lambda;
        let mut v = [[0.0; LEN]; 3];
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            let mut h = 0.0;
            for ((core, s), r) in self.cores.iter().zip(st.iter_mut()).zip(&self.terms) {
                // Held: the values as they are, nothing per sample.
                let t = if r.moving {
                    r.ramp_at(elapsed + i, &mut v);
                    r.terms_at(Some(&v), elapsed + i)
                } else {
                    r.terms(None)
                };
                h += match (r.tilted, r.moving) {
                    (true, false) => core.tick_parts_terms::<true, true>(s, x, &t),
                    (true, true) => core.tick_parts_terms::<true, false>(s, x, &t),
                    (false, _) => core.tick_parts_terms::<false, false>(s, x, &t),
                };
            }
            *y = h + (lambda - 1.0) * x;
        }
    }

    /// Layer `j`'s follow terms held at amplitudes `a` (by order) and
    /// drive `drive` (linear).
    pub(crate) fn terms_hold(&mut self, j: usize, a: &[f64; LEN], drive: f64) {
        self.reform(j, |r| r.hold_at(a, drive));
    }

    /// Layer `j`'s follow terms ramping to amplitudes `a` and drive
    /// `drive` over `n` samples.
    pub(crate) fn terms_toward(&mut self, j: usize, a: &[f64; LEN], drive: f64, n: usize) {
        self.reform(j, |r| r.toward_at(a, drive, n));
    }

    /// The ramp is over: every layer's terms held where they ended.
    pub(crate) fn terms_settle(&mut self, n: usize) {
        for j in 0..self.terms.len() {
            self.reform(j, |r| r.settle(n));
        }
    }

    /// `change` on layer `j`'s terms, its blocker states moved to the new
    /// form on every channel.
    fn reform(&mut self, j: usize, change: impl FnOnce(&mut TermsRamp)) {
        let Some(r) = self.terms.get_mut(j) else {
            return;
        };
        let before = r.forms();
        change(r);
        let after = r.forms();
        let n = self.cores.len();
        for k in 2..LEN {
            let f = before[k] / after[k];
            if f != 1.0 {
                for c in 0..self.channels {
                    if let Some(st) = self.states.get_mut(c * n + j) {
                        st.rescale_order(k, f);
                    }
                }
            }
        }
    }

    /// `sum[i]` = the supply's path for `xc[i]` on channel `c`:
    /// `δ + (L − 1) x` on the layer's own rail.
    #[inline(always)]
    pub(super) fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if !self.terms.is_empty() {
            return self.run_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        let lambda = self.lambda;
        if let ([core], [st]) = (&self.cores[..], &mut *st) {
            // The tilt picked once per block, so an untilted core's state
            // stays in registers.
            if core.tilted() {
                run_one::<true>(core, st, lambda, xc, sum);
            } else {
                run_one::<false>(core, st, lambda, xc, sum);
            }
        }
    }

    /// [`Self::run`] on channels `c` and `c + 1` (one after the other: the
    /// kind does not vectorize).
    #[inline(always)]
    pub(super) fn run_pair(
        &mut self,
        c: usize,
        xc: [&[f64]; 2],
        sum: [&mut [f64]; 2],
        elapsed: usize,
    ) {
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        self.run(c, x0, y0, elapsed);
        self.run(c + 1, x1, y1, elapsed);
    }

    pub(super) fn reset(&mut self) {
        self.states.fill(DynamicsState::default());
    }

    /// [`DynamicsCore::end_block`] of every layer on channel `c` (with the
    /// drive following the volume, on the follow's filters, which can be on
    /// orders the configured layer has none for).
    #[inline]
    pub(super) fn end_block(&mut self, c: usize) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            if self.terms.is_empty() {
                for (core, s) in self.cores.iter().zip(st) {
                    core.end_block(s);
                }
            } else {
                for ((core, s), r) in self.cores.iter().zip(st).zip(&self.terms) {
                    if r.tilted {
                        core.end_block_terms(s, &r.filters);
                    }
                }
            }
        }
    }

    pub(super) fn presettle(&mut self, c: usize, xc: &[f64]) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (j, (core, s)) in self.cores.iter().zip(st).enumerate() {
                // With the follow, its envelopes see the drive now.
                let env = self.terms.get(j).map_or(core.env_gain(), |r| r.drive_at(0));
                core.presettle_env(s, xc, env);
            }
        }
    }

    /// One single-channel supply per channel, from its states.
    pub(super) fn split_channels(&mut self) -> Vec<Self> {
        let n = self.cores.len();
        let states = std::mem::take(&mut self.states);
        (0..self.channels)
            .map(|c| Self {
                cores: self.cores.clone(),
                indices: self.indices.clone(),
                states: states.get(c * n..(c + 1) * n).unwrap_or_default().to_vec(),
                channels: 1,
                lambda: self.lambda,
                terms: self.terms.clone(),
            })
            .collect()
    }

    /// Its contribution to the stage bound (module docs, "Supply").
    pub(super) fn split(&self) -> Split {
        LayerKind::split(&self.cores[0])
    }
}

/// [`Supply::run`] with one layer, its tilt known.
#[inline(always)]
fn run_one<const TILTED: bool>(
    core: &DynamicsCore,
    st: &mut DynamicsState,
    lambda: f64,
    xc: &[f64],
    sum: &mut [f64],
) {
    let mut s = *st;
    for (y, &x) in sum.iter_mut().zip(xc) {
        let delta = core.tick_parts_as::<TILTED>(&mut s, x);
        *y = delta + (lambda - 1.0) * x;
    }
    *st = s;
}

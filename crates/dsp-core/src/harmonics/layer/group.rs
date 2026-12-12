use super::LayerKind;
use super::load::{LOAD_OVERSAMPLE, LoadCore};
use crate::harmonics::circuit::resample::Resampler;
use crate::harmonics::{LEN, ToneSpectrum};

/// One layer path with its per-channel states.
#[derive(Clone, Debug)]
pub(crate) struct Group<K: LayerKind> {
    pub(crate) cores: Vec<K>,
    /// Each core's index in the config's layers.
    pub(crate) indices: Vec<usize>,
    /// `channels × cores.len()`, channel-major.
    pub(super) states: Vec<K::State>,
    pub(super) channels: usize,
    /// With the drive following the volume: each core's gains in front and
    /// after, `[gin, gout]` ([`FollowRamp`]; empty: none).
    pub(crate) gains: Vec<FollowRamp>,
    pub(super) resampling: Vec<LoadResampling>,
}

#[derive(Clone, Debug)]
pub(super) struct LoadResampling {
    pub(super) fir: Resampler,
    direct: crate::harmonics::InputDelay,
    live: Vec<(f64, f64)>,
    live_pos: usize,
    pub(super) live_now: (f64, f64),
    pentode: Option<crate::harmonics::layer::load::pentode::PentodeState>,
}

impl LoadResampling {
    fn new(fir: Resampler, core: &LoadCore) -> Self {
        let latency = fir.latency_frames();
        Self {
            fir,
            direct: crate::harmonics::InputDelay::new(latency, 1).expect("FIR delay"),
            live: vec![(1.0, 0.0); latency / 2],
            live_pos: 0,
            live_now: (1.0, 0.0),
            pentode: core
                .pentode_fit()
                .map(|fit| crate::harmonics::layer::load::pentode::PentodeState::new(fit, latency)),
        }
    }

    fn reset(&mut self) {
        self.fir.clear();
        self.direct.reset();
        self.live.fill((1.0, 0.0));
        self.live_pos = 0;
        self.live_now = (1.0, 0.0);
        if let Some(pentode) = &mut self.pentode {
            pentode.reset();
        }
    }

    #[inline]
    fn push_live(&mut self, point: (f64, f64)) {
        self.live_now = std::mem::replace(&mut self.live[self.live_pos], point);
        self.live_pos += 1;
        if self.live_pos == self.live.len() {
            self.live_pos = 0;
        }
    }
}

/// Values a drive-follow ramp moves linearly over one sub-block
/// ([`crate::harmonics::follow`]): at sample `i` of it, `v + (i + 1) d`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FollowRamp {
    pub(crate) v: [f64; 3],
    pub(crate) d: [f64; 3],
}

impl FollowRamp {
    /// Held at `v`.
    pub(crate) fn at(v: [f64; 3]) -> Self {
        Self { v, d: [0.0; 3] }
    }

    /// The values at sample `i` of the sub-block.
    #[inline(always)]
    pub(crate) fn get(&self, i: usize) -> [f64; 3] {
        let k = (i + 1) as f64;
        [
            self.v[0] + k * self.d[0],
            self.v[1] + k * self.d[1],
            self.v[2] + k * self.d[2],
        ]
    }

    /// Move from where it is to `to` over the next `n` samples.
    pub(crate) fn toward(&mut self, to: [f64; 3], n: usize) {
        let inv = 1.0 / n.max(1) as f64;
        self.d = std::array::from_fn(|j| (to[j] - self.v[j]) * inv);
        // The end of the ramp lands on `to` exactly.
        self.v = std::array::from_fn(|j| to[j] - n as f64 * self.d[j]);
    }

    /// The sub-block is over: hold at its end.
    pub(crate) fn settle(&mut self, n: usize) {
        self.v = self.get(n.max(1) - 1);
        self.d = [0.0; 3];
    }
}

impl<K: LayerKind> Group<K> {
    #[cfg(test)]
    pub(crate) fn lone_state(&self, channel: usize) -> &K::State {
        assert_eq!(self.cores.len(), 1);
        &self.states[channel]
    }

    /// [`super::dispatch::LayerGroup::add_steady_tone_with_aliases`] of its layers.
    pub(super) fn add_steady_tone(&self, y: &mut ToneSpectrum, rate: f64, freq: f64, amp: f64) {
        for (j, core) in self.cores.iter().enumerate() {
            // With the drive following the volume: the tone `gin` times
            // louder into the layer, `gout` after.
            let [gin, gout, _] = self.gains.get(j).map_or([1.0, 1.0, 0.0], |r| r.v);
            if let Some(tone) = core.steady_tone(rate, freq, gin * amp) {
                for (ym, f) in y.iter_mut().zip(tone) {
                    *ym += f * gout;
                }
            }
        }
    }

    pub(super) fn new(core: K, index: usize, channels: usize) -> Self {
        Self {
            cores: vec![core],
            indices: vec![index],
            states: vec![K::State::default(); channels],
            channels,
            gains: Vec::new(),
            resampling: Vec::new(),
        }
    }

    /// [`Self::run`] with the follow gains ramping.
    #[inline(always)]
    fn run_follow(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            let mut h = 0.0;
            for ((core, s), g) in self.cores.iter().zip(st.iter_mut()).zip(&self.gains) {
                h += core.tick_follow(s, x, elapsed + i, g);
            }
            *y = h;
        }
    }

    /// [`Self::run_pair`] with the follow gains ramping.
    #[inline(always)]
    fn run_pair_follow(&mut self, c: usize, xc: [&[f64]; 2], sum: [&mut [f64]; 2], elapsed: usize) {
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 2) * n) else {
            return;
        };
        let (st0, st1) = st.split_at_mut(n);
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        let lanes = y0.iter_mut().zip(y1.iter_mut()).zip(x0).zip(x1);
        for (i, (((y0, y1), &x0), &x1)) in lanes.enumerate() {
            let (mut h0, mut h1) = (0.0, 0.0);
            let layers = self.cores.iter().zip(st0.iter_mut()).zip(st1.iter_mut());
            for (((core, s0), s1), g) in layers.zip(&self.gains) {
                let (p0, p1) = core.tick_pair_follow(s0, s1, [x0, x1], elapsed + i, g);
                h0 += p0;
                h1 += p1;
            }
            *y0 = h0;
            *y1 = h1;
        }
    }

    /// `sum[i] = p(xc[i])` on channel `c`.
    #[inline(always)]
    pub(super) fn run(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if !self.gains.is_empty() {
            return self.run_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 1) * n) else {
            return;
        };
        if let ([core], [st]) = (&self.cores[..], &mut *st) {
            // The shared supply steps one sample at a time. Update its
            // state in place instead of copying the clip history twice.
            if let ([x], [y]) = (xc, &mut *sum) {
                *y = 0.0 + core.tick(st, *x);
                return;
            }
            // One layer: its state stays in registers.
            let mut s = *st;
            for (y, &x) in sum.iter_mut().zip(xc) {
                let mut h = 0.0;
                h += core.tick(&mut s, x);
                *y = h;
            }
            *st = s;
        }
    }

    /// [`Self::run`] on channels `c` and `c + 1` in lockstep.
    #[inline(always)]
    pub(super) fn run_pair(
        &mut self,
        c: usize,
        xc: [&[f64]; 2],
        sum: [&mut [f64]; 2],
        elapsed: usize,
    ) {
        if !self.gains.is_empty() {
            return self.run_pair_follow(c, xc, sum, elapsed);
        }
        let n = self.cores.len();
        let Some(st) = self.states.get_mut(c * n..(c + 2) * n) else {
            return;
        };
        let (st0, st1) = st.split_at_mut(n);
        let [x0, x1] = xc;
        let [y0, y1] = sum;
        let lanes = y0.iter_mut().zip(y1.iter_mut()).zip(x0).zip(x1);
        if let ([core], [st0], [st1]) = (&self.cores[..], &mut *st0, &mut *st1) {
            let (mut s0, mut s1) = (*st0, *st1);
            for (((y0, y1), &x0), &x1) in lanes {
                let (mut h0, mut h1) = (0.0, 0.0);
                let (p0, p1) = core.tick_pair(&mut s0, &mut s1, x0, x1);
                h0 += p0;
                h1 += p1;
                *y0 = h0;
                *y1 = h1;
            }
            *st0 = s0;
            *st1 = s1;
        }
    }

    pub(super) fn reset(&mut self) {
        self.states.fill(K::State::default());
        for lane in &mut self.resampling {
            lane.reset();
        }
    }

    /// [`LayerKind::end_block`] of every layer on channel `c`.
    #[inline]
    pub(super) fn end_block(&mut self, c: usize) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (core, s) in self.cores.iter().zip(st) {
                core.end_block(s);
            }
        }
    }

    /// [`LayerKind::presettle`] of every layer on channel `c`.
    pub(super) fn presettle(&mut self, c: usize, xc: &[f64]) {
        let n = self.cores.len();
        if let Some(st) = self.states.get_mut(c * n..(c + 1) * n) {
            for (j, (core, s)) in self.cores.iter().zip(st).enumerate() {
                let g = self.gains.get(j).map_or(1.0, |r| r.get(0)[0]);
                core.presettle_at(s, xc, g);
            }
        }
    }

    /// One single-channel group per channel, from its states; `self` is
    /// left without states.
    pub(super) fn split_channels(&mut self) -> Vec<Self> {
        let n = self.cores.len();
        let states = std::mem::take(&mut self.states);
        (0..self.channels)
            .map(|c| Self {
                cores: self.cores.clone(),
                indices: self.indices.clone(),
                states: states.get(c * n..(c + 1) * n).unwrap_or_default().to_vec(),
                channels: 1,
                gains: self.gains.clone(),
                resampling: self.resampling.get(c).cloned().into_iter().collect(),
            })
            .collect()
    }
}

impl Group<LoadCore> {
    pub(super) fn new_load(core: LoadCore, index: usize, channels: usize) -> Self {
        let resampling = core.resampler().map_or_else(Vec::new, |fir| {
            vec![LoadResampling::new(fir, &core); channels]
        });
        let mut group = Self::new(core, index, channels);
        group.resampling = resampling;
        group
    }

    #[inline]
    pub(super) fn run_load(&mut self, c: usize, xc: &[f64], sum: &mut [f64], elapsed: usize) {
        if self.resampling.is_empty() {
            self.run(c, xc, sum, elapsed);
            return;
        }
        let Some(lane) = self.resampling.get_mut(c) else {
            return;
        };
        let core = &self.cores[0];
        let st = &mut self.states[c];
        let fit = core.pentode_fit();
        let mut high = [0.0; LOAD_OVERSAMPLE];
        sum.copy_from_slice(xc);
        lane.direct.run(0, sum);
        for (i, (y, &x)) in sum.iter_mut().zip(xc).enumerate() {
            lane.fir.up_group(x, &mut high);
            let start = (elapsed + i) * LOAD_OVERSAMPLE;
            for (p, sample) in high.iter_mut().enumerate() {
                *sample = core.distortion(st, *sample, start + p);
                if p == 0 && core.dynamic() {
                    lane.push_live(core.operating_point_sample(st, start));
                }
            }
            *y = core.rest_gain() * *y + lane.fir.down_group(&high);
            if let (Some(fit), Some(state)) = (fit, &mut lane.pentode) {
                *y += state.step(fit, x, core.plate(st));
            }
        }
    }

    pub(super) fn presettle_load(&mut self, c: usize, xc: &[f64]) {
        let Some(lane) = self.resampling.get_mut(c) else {
            self.presettle(c, xc);
            return;
        };
        if xc.is_empty() {
            return;
        }
        // Feed one FIR's worth of cyclic history before reading the
        // high-rate period, including all fractional sample phases.
        let mut fir = lane.fir.clone();
        let mut high = [0.0; LOAD_OVERSAMPLE];
        let history = fir.latency_frames();
        let start = (xc.len() - history % xc.len()) % xc.len();
        for &x in xc.iter().cycle().skip(start).take(history) {
            fir.up_group(x, &mut high);
        }
        let mut period = Vec::with_capacity(xc.len() * LOAD_OVERSAMPLE);
        for &x in xc {
            fir.up_group(x, &mut high);
            period.extend_from_slice(&high);
        }
        let core = &self.cores[0];
        let state = &mut self.states[c];
        core.presettle(state, &period);
        if let Some(pentode) = &mut lane.pentode {
            pentode.presettle(core.plate(state));
        }
    }

    /// `change` on layer `j`'s follow (`crate::harmonics::layer::load`), its
    /// blocker states moved to the new form on every channel (as
    /// [`super::supply::Supply`]'s, module docs of [`crate::harmonics::layer::tube_dynamics::Terms`]).
    pub(crate) fn load_follow(&mut self, j: usize, change: impl FnOnce(&mut LoadCore)) {
        let Some(core) = self.cores.get_mut(j) else {
            return;
        };
        let before = core.follow_forms();
        change(core);
        let after = core.follow_forms();
        let n = self.cores.len();
        for k in 2..LEN {
            let f = before[k] / after[k];
            if f != 1.0 {
                for c in 0..self.channels {
                    if let Some(st) = self.states.get_mut(c * n + j) {
                        st.core_mut().rescale_order(k, f);
                    }
                }
            }
        }
    }
}

/// `dcoef[k] = (k + 1) coef[k + 1]` (as [`super::tube_dynamics::DynamicsCore`] derives them).
#[inline(always)]
pub(super) fn dcoef_of(coef: &[f64; LEN], dcoef: &mut [f64; LEN]) {
    for j in 1..LEN - 1 {
        dcoef[j] = (j + 1) as f64 * coef[j + 1];
    }
}

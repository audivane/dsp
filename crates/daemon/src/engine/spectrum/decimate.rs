//! Half-band decimation for the analysis rate, and the high path's bins
//! above 20 kHz.

use super::bands::log_bands;
use super::grid::{BASE_MAX_HZ, F_MAX_HZ, bins_up_to, high_fft_size, high_stages};
use super::resolution::Resolution;

/// Half-band length (`k`, see [`HalfBandStage`]) for a stage from `rate_in`
/// whose passband reaches `pass_hz`: the Kaiser estimate for about 105 dB
/// over the transition `pass_hz .. rate_in/2 - pass_hz`, with a 20% margin.
/// Everything in the transition folds above `pass_hz`.
fn half_band_k(rate_in: f64, pass_hz: f64) -> usize {
    let transition = (rate_in / 2.0 - 2.0 * pass_hz).max(rate_in * 0.01);
    let dw = 2.0 * std::f64::consts::PI * transition / rate_in;
    let taps = 1.2 * (105.0 - 8.0) / (2.285 * dw);
    (((taps + 1.0) / 4.0).ceil() as usize).max(5)
}

#[derive(Clone)]
struct HalfBandChState {
    have_even: bool,
    pending_even: f64,
    u_hist: Vec<f64>,
    u_pos: usize,
    v_delay: Vec<f64>,
    v_pos: usize,
}

impl HalfBandChState {
    pub(super) fn new(k: usize) -> Self {
        Self {
            have_even: false,
            pending_even: 0.0,
            u_hist: vec![0.0; 4 * k],
            u_pos: 0,
            v_delay: vec![0.0; k],
            v_pos: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.have_even = false;
        self.pending_even = 0.0;
        self.u_hist.fill(0.0);
        self.u_pos = 0;
        self.v_delay.fill(0.0);
        self.v_pos = 0;
    }
}

/// Polyphase symmetric half-band FIR decimator-by-2 (`N = 4*k - 1` taps,
/// only `k + 1` multiplies per output sample).
pub(crate) struct HalfBandStage {
    center: f64,
    odd: Vec<f64>,
    ch: Vec<HalfBandChState>,
}

impl HalfBandStage {
    /// Build a Kaiser-windowed half-band decimator for `remaining_stages`
    /// after this stage (`0` = final `88.2k/96k -> 44.1k/48k` stage).
    pub(crate) fn new(channels: usize, remaining_stages: usize) -> Self {
        // Kaiser beta = 10.5 gives >105 dB stopband attenuation; passband is
        // flat (<0.0001 dB) up to 20 kHz at every stage.
        let k = match remaining_stages {
            0 => 40, // N = 159 taps (transition 20..24.1 kHz @ 88.2k)
            1 => 8,  // N = 31 taps (transition 20..68.2 kHz @ 176.4k)
            2 => 6,  // N = 23 taps
            _ => 5,  // N = 19 taps
        };
        Self::with_k(channels, k)
    }

    /// A decimator of `4 * k - 1` taps (Kaiser beta 10.5).
    fn with_k(channels: usize, k: usize) -> Self {
        let n_taps = 4 * k - 1;
        let center_idx = 2 * k - 1;
        let win = audivane_dsp_core::math::window::kaiser(n_taps, 10.5);
        let mut odd = Vec::with_capacity(k);
        for j in 0..k {
            let d = (2 * j + 1) as f64;
            let arg = 0.5 * std::f64::consts::PI * d;
            odd.push(win[center_idx + 2 * j + 1] * 0.5 * arg.sin() / arg);
        }
        let sum = 0.5 + 2.0 * odd.iter().sum::<f64>();
        let inv_sum = 1.0 / sum;
        let center = 0.5 * inv_sum;
        for tap in &mut odd {
            *tap *= inv_sum;
        }
        Self {
            center,
            odd,
            ch: (0..channels).map(|_| HalfBandChState::new(k)).collect(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, channel: usize, sample: f64) -> Option<f64> {
        let st = &mut self.ch[channel];
        if !st.have_even {
            st.pending_even = sample;
            st.have_even = true;
            return None;
        }
        let u_in = st.pending_even;
        let v_in = sample;
        st.have_even = false;

        let k = self.odd.len();
        let len2 = 2 * k;
        let pos = st.u_pos;
        st.u_hist[pos] = u_in;
        st.u_hist[pos + len2] = u_in;
        let win = &st.u_hist[pos + 1..pos + 1 + len2];

        let mut acc = st.v_delay[st.v_pos] * self.center;
        for j in 0..k {
            acc += (win[k - 1 - j] + win[k + j]) * self.odd[j];
        }
        st.v_delay[st.v_pos] = v_in;
        st.v_pos = if st.v_pos + 1 == k { 0 } else { st.v_pos + 1 };
        st.u_pos = if pos + 1 == len2 { 0 } else { pos + 1 };
        Some(acc)
    }

    pub(crate) fn reset(&mut self) {
        for ch in &mut self.ch {
            ch.reset();
        }
    }
}

pub(super) struct CascadedDecimator {
    stages: Vec<HalfBandStage>,
}

impl CascadedDecimator {
    pub(super) fn new() -> Self {
        Self { stages: Vec::new() }
    }

    pub(super) fn configure(&mut self, stages: Vec<HalfBandStage>) {
        self.stages = stages;
    }

    pub(super) fn reset(&mut self) {
        for stage in &mut self.stages {
            stage.reset();
        }
    }

    #[inline]
    pub(super) fn is_identity(&self) -> bool {
        self.stages.is_empty()
    }

    #[inline]
    pub(super) fn push_frame(&mut self, frame: &[f32], out: &mut [f32]) -> bool {
        let mut ready = true;
        for (c, &sample) in frame.iter().enumerate() {
            let mut val = f64::from(sample);
            for stage in &mut self.stages {
                match stage.push(c, val) {
                    Some(y) => val = y,
                    None => {
                        ready = false;
                        break;
                    }
                }
            }
            if ready {
                out[c] = val as f32;
            }
        }
        ready
    }
}

/// The bins above 20 kHz of a tap whose base analysis is decimated: a Hann
/// FFT of [`high_fft_size`] (no overlap: about 47 a second, each log bin up
/// there spans a dozen FFT bins or more) at the tap's rate, or at 352.8/384
/// kHz above that (its own half-band stages, passband to [`F_MAX_HZ`]). Its
/// decimated frames also feed the base path's remaining stages, so the
/// stages above 384 kHz run once for both.
pub(super) struct HighPath {
    decimator: CascadedDecimator,
    pub(super) frame: Vec<f32>,
    /// Interleaved rolling buffer of `res.size` frames.
    buf: Vec<f32>,
    fill: usize,
    pub(super) res: Resolution,
}

impl HighPath {
    pub(super) fn new(channels: usize, rate: u32, bins: usize) -> Self {
        let stages = high_stages(rate);
        let mut decimator = CascadedDecimator::new();
        decimator.configure(
            (0..stages)
                .map(|s| {
                    HalfBandStage::with_k(channels, half_band_k(f64::from(rate >> s), F_MAX_HZ))
                })
                .collect(),
        );
        let high_rate = rate >> stages;
        let size = high_fft_size(high_rate);
        let mut res = Resolution::new(size);
        res.set_bands(
            high_rate,
            bins,
            log_bands(high_rate, size, bins_up_to(BASE_MAX_HZ)..bins, None),
        );
        Self {
            decimator,
            frame: vec![0.0; channels],
            buf: vec![0.0; size * channels],
            fill: 0,
            res,
        }
    }

    pub(super) fn reset(&mut self) {
        self.decimator.reset();
        self.fill = 0;
        self.res.reset();
    }

    /// Take one input frame; true with the decimated frame in `self.frame`
    /// when one is ready.
    pub(super) fn push(&mut self, input: &[f32], channels: usize) -> bool {
        if self.decimator.is_identity() {
            self.frame.copy_from_slice(input);
        } else if !self.decimator.push_frame(input, &mut self.frame) {
            return false;
        }
        let base = self.fill * channels;
        self.buf[base..base + channels].copy_from_slice(&self.frame);
        self.fill += 1;
        if self.fill == self.res.size {
            self.res.analyze(&self.buf, channels);
            self.fill = 0;
        }
        true
    }
}

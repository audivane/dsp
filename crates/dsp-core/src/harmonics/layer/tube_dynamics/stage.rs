//! One core per channel as a stage, with the output scale for tests and benches.

use super::core::{DynamicsCore, DynamicsState};
use super::spec::{TubeDynamicsConfig, TubeDynamicsError};
use crate::harmonics::READOUT_FLOOR_DB;
use crate::{Stage, math::db::lin_to_db};

/// Sag and bias shift on one Chebyshev curve as a stage:
/// `y = s · core(x_c) + s · (x − x_c)`.
#[derive(Clone, Debug)]
pub struct TubeDynamics {
    enabled: bool,
    channels: usize,
    /// Scaled by `s`.
    pub(super) core: DynamicsCore,
    pub(super) scale: f64,
    pub(super) state: Vec<DynamicsState>,
}

impl TubeDynamics {
    /// Build at `output_rate` for `channels` (off the audio thread).
    pub fn try_new(
        config: &TubeDynamicsConfig,
        output_rate: f64,
        channels: usize,
    ) -> Result<Self, TubeDynamicsError> {
        Self::build(config, output_rate, channels, true)
    }

    /// [`Self::try_new`] without the output scale: the layer as the
    /// harmonics stage runs it.
    pub fn try_unscaled(
        config: &TubeDynamicsConfig,
        output_rate: f64,
        channels: usize,
    ) -> Result<Self, TubeDynamicsError> {
        Self::build(config, output_rate, channels, false)
    }

    fn build(
        config: &TubeDynamicsConfig,
        output_rate: f64,
        channels: usize,
        scaled: bool,
    ) -> Result<Self, TubeDynamicsError> {
        if channels == 0 {
            return Err(TubeDynamicsError::ZeroChannels);
        }
        let core = DynamicsCore::try_new(config, output_rate)?;
        let bound = core.peak_bound();
        let scale = if scaled && bound > 1.0 {
            1.0 / bound
        } else {
            1.0
        };
        Ok(Self {
            enabled: config.enabled,
            channels,
            core: core.scaled(scale),
            scale,
            state: vec![DynamicsState::default(); channels],
        })
    }

    /// Certified bound of the unscaled output over `|x| <= 1` and every
    /// envelope value.
    pub fn peak_bound(&self) -> f64 {
        self.core.peak_bound()
    }

    /// Output scale `s = min(1, 1/B)`.
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Output scale in dB (<= 0); 0 when off.
    pub fn peak_trim_db(&self) -> f64 {
        if self.enabled {
            lin_to_db(self.scale)
        } else {
            0.0
        }
    }

    /// Gain for small signals with the envelopes at rest, dB: `s·L`
    /// (floored as the harmonics readouts are).
    pub fn small_signal_gain_db(&self) -> f64 {
        if !self.enabled {
            return 0.0;
        }
        let db = lin_to_db(self.scale * self.core.small_signal);
        if db.is_finite() {
            db.max(READOUT_FLOOR_DB)
        } else {
            READOUT_FLOOR_DB
        }
    }

    /// The bias reach: `b` stays between 0 and this. It equals the depth
    /// unless the curve's terms would cost more than
    /// [`super::BIAS_BOUND_BUDGET_DB`] of output scale there (a warning).
    pub fn bias_reach(&self) -> f64 {
        self.core.bias_reach()
    }

    /// Whether the bias reach was cut short of the configured depth.
    pub fn bias_limited(&self) -> bool {
        self.bias_reach().abs() < self.core.bias.depth.abs()
    }

    /// `(L_min, L_max, R)` of the core's split (unscaled).
    pub fn split(&self) -> (f64, f64, f64) {
        self.core.split()
    }

    /// Orders that fold back into the audio band at `output_rate` (the
    /// harmonics stage warns of them too).
    pub fn aliased_orders(&self, output_rate: f64) -> Vec<usize> {
        if self.enabled {
            self.core.aliased_orders(output_rate)
        } else {
            Vec::new()
        }
    }

    /// `(drive d, operating point b)` of `channel` now.
    pub fn operating_point(&self, channel: usize) -> (f64, f64) {
        self.core.operating_point(&self.state[channel])
    }

    /// `(sag envelope, bias envelope)` of `channel`, each in `[0, 1]`.
    pub fn envelopes(&self, channel: usize) -> (f64, f64) {
        let st = &self.state[channel];
        (st.sag, st.bias)
    }
}

/// One channel of [`TubeDynamics`] in place, the tilt known.
#[inline(always)]
fn run_channel<const TILTED: bool>(
    core: &DynamicsCore,
    st: &mut DynamicsState,
    scale: f64,
    chan: &mut [f64],
) {
    let mut s = *st;
    for v in chan.iter_mut() {
        let x = if v.is_finite() { *v } else { 0.0 };
        let xc = x.clamp(-1.0, 1.0);
        let over = (x - xc) * scale;
        *v = core.tick_as::<TILTED>(&mut s, xc) + over;
    }
    *st = s;
}

impl Stage for TubeDynamics {
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        if !self.enabled {
            return;
        }
        let nch = chans.len().min(self.channels);
        let core = self.core;
        let scale = self.scale;
        for (c, chan) in chans.iter_mut().take(nch).enumerate() {
            let st = &mut self.state[c];
            if core.tilted {
                run_channel::<true>(&core, st, scale, chan);
            } else {
                run_channel::<false>(&core, st, scale, chan);
            }
            core.end_block(st);
        }
    }

    fn reset(&mut self) {
        self.state.fill(DynamicsState::default());
    }
}

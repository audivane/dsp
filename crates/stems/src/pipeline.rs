//! The separation at the source rate: down to the model rate, the model,
//! and each stem back up, with every output frame aligned to the source
//! frame of the same index ([`crate::resample`] is zero-phase and
//! [`crate::model::Separator`] takes its own delay out).

use crate::model::Separator;
use crate::resample::Resampler;

/// The model's rate.
pub const MODEL_RATE: u32 = 44_100;

pub struct Pipeline {
    rate: u32,
    down: Resampler,
    sep: Separator,
    up: Resampler,
    model_in: Vec<f32>,
    /// Source frames still owed, independent of how often the caller drains out.
    pending: usize,
}

impl Pipeline {
    pub fn new(sep: Separator, rate: u32) -> Pipeline {
        let k = sep.stems();
        Pipeline {
            rate,
            down: Resampler::new(rate, MODEL_RATE, 2),
            up: Resampler::new(MODEL_RATE, rate, 2 * k),
            sep,
            model_in: Vec::new(),
            pending: 0,
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn stems(&self) -> usize {
        self.sep.stems()
    }

    pub fn separator(&self) -> &Separator {
        &self.sep
    }

    pub fn separator_mut(&mut self) -> &mut Separator {
        &mut self.sep
    }

    /// A new stream at `rate` (zero history, zero model state).
    pub fn reset(&mut self, rate: u32) {
        if rate != self.rate {
            self.rate = rate;
            self.down = Resampler::new(rate, MODEL_RATE, 2);
            self.up = Resampler::new(MODEL_RATE, rate, 2 * self.stems());
        }
        self.pending = 0;
        self.down.reset();
        self.up.reset();
        self.sep.reset();
    }

    /// Feed source frames (interleaved stereo); append completed stem
    /// frames (`[frame][stem][channel]`, aligned with the source from its
    /// first frame) to `out`.
    pub fn push(&mut self, src: &[f32], out: &mut Vec<f32>) -> Result<(), String> {
        if self.rate == MODEL_RATE {
            self.sep.push(src)?;
        } else {
            self.model_in.clear();
            self.down.process(src, &mut self.model_in);
            self.sep.push(&self.model_in)?;
        }
        self.pending += src.len() / 2;
        let ready = self.sep.ready();
        if !ready.is_empty() {
            // All stems share a phase. Each ready frame is already in output order.
            let frames = ready.len() / (2 * self.sep.stems());
            let before = out.len();
            self.up.process(ready, out);
            // A caller can also supply a separator that already has ready frames.
            let produced = (out.len() - before) / (2 * self.sep.stems());
            self.pending = self.pending.saturating_sub(produced);
            self.sep.consume(frames);
        }
        Ok(())
    }

    /// At EOF, append exactly the remaining source frames and reset for a
    /// new stream at this rate. Zeros supply future context, the partial
    /// final hop and both resamplers' look-ahead.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        let start = out.len();
        let end = start + self.pending * 2 * self.stems();
        let result = if self.pending == 0 {
            Ok(())
        } else {
            self.push(&vec![0.0; 2 * self.lag_frames()], out)
                .and_then(|()| {
                    if out.len() < end {
                        Err("insufficient padding for stems at end of stream".into())
                    } else {
                        Ok(())
                    }
                })
        };
        // A failed flush must not leak padding into this or the next track.
        out.truncate(if result.is_ok() { end } else { start });
        self.reset(self.rate);
        result
    }

    /// Source frames by which the stems can lag the source beyond what the
    /// arrival of input explains: the model's delay and hop granularity and
    /// the resamplers' look-ahead, rounded up.
    pub fn lag_frames(&self) -> usize {
        lag_frames(
            self.rate,
            self.sep.alignment() + self.sep.granularity(),
            self.down.lookahead(),
            self.up.lookahead(),
        )
    }
}

/// See [`Pipeline::lag_frames`]: `model` frames of model delay and
/// granularity, `down` source frames and `up` model frames of look-ahead.
pub fn lag_frames(rate: u32, model: usize, down: usize, up: usize) -> usize {
    let r = f64::from(rate) / f64::from(MODEL_RATE);
    ((model + up) as f64 * r).ceil() as usize + down + 2
}

/// The look-ahead of the resamplers at `rate` (down in source frames, up
/// in model frames).
pub fn lookaheads(rate: u32) -> (usize, usize) {
    (
        Resampler::new(rate, MODEL_RATE, 2).lookahead(),
        Resampler::new(MODEL_RATE, rate, 2).lookahead(),
    )
}

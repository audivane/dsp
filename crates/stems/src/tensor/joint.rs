//! R48 joint decoder. One token per stem and band pair,
//! ordered stem first throughout the recurrent and attention passes.
mod attention;
mod lookahead;
mod recurrent;

use super::{
    Config, Kernels, Linear, Weights,
    memory::{dot, sigmoid, softmax},
    trunk::Norm,
};
use attention::Attention;
use lookahead::Lookahead;
use recurrent::Recurrent;

const STEMS: usize = 6;
const GROUPS: usize = 16;
const TOKENS: usize = GROUPS * STEMS;
const BANDS: usize = GROUPS * 2;
const COEFS: usize = 16;

pub(super) struct Joint {
    k: &'static Kernels,
    project_norm: Norm,
    project: Vec<f32>,
    project_bias: Vec<f32>,
    slots: Vec<f32>,
    past: Vec<f32>,
    tmp: Vec<f32>,
    memory: Recurrent,
    lookahead: Option<Lookahead>,
    joint: Attention,
    stem: Attention,
    norm: Norm,
    up: Linear,
    down: Linear,
    hidden: Vec<f32>,
    ff_logits: Vec<f32>,
    context: Vec<f32>,
    ownership: Ownership,
    head: Head,
}

impl Joint {
    pub(super) fn new(w: &mut Weights, c: Config, k: &'static Kernels) -> Result<Self, String> {
        let (width, dim, fast, slow) = if c.shared {
            (24, 12, 8, 40)
        } else {
            (48, 16, 24, 64)
        };
        Ok(Self {
            k,
            project_norm: Norm::new(w, "project.norm", c.width)?,
            project: w.take("project.weight", &[GROUPS, 2 * c.width, STEMS * width])?,
            project_bias: w.take("project.bias", &[GROUPS, STEMS * width])?,
            slots: vec![0.; super::BATCH * TOKENS * width * if c.lookahead() { 2 } else { 1 }],
            past: vec![0.; TOKENS * width],
            tmp: vec![0.; TOKENS * width],
            memory: Recurrent::new(w, width, fast, slow)?,
            lookahead: if c.lookahead() {
                Some(Lookahead::new(w, c.width, TOKENS * width)?)
            } else {
                None
            },
            joint: Attention::new(w, width, dim, false)?,
            stem: Attention::new(w, width, dim, true)?,
            norm: Norm::new(w, "passes.0.norm", width)?,
            up: Linear::new(w, "passes.0.ff.0", width, 2 * width, true)?,
            down: Linear::new(w, "passes.0.ff.2", 2 * width, width, true)?,
            hidden: vec![0.; TOKENS * 2 * width],
            ff_logits: w.take("passes.0.ff_logits", &[5])?,
            context: w.take("passes.0.ff_context", &[4, width])?,
            ownership: Ownership::new(w, width)?,
            head: Head::new(w, c, width)?,
        })
    }

    pub(super) fn reset(&mut self) {
        self.memory.reset();
        if let Some(delay) = &mut self.lookahead {
            delay.reset();
        }
    }

    fn project_slots(&mut self, h: &[f32], normalized: &mut [f32], batch: usize) {
        let k = self.k;
        let stride = h.len() / batch;
        let pair = stride / GROUPS;
        let d = self.tmp.len() / TOKENS;
        let out = STEMS * d;
        let causal = self
            .lookahead
            .as_ref()
            .map_or(&[][..], |delay| &delay.causal[..h.len()]);
        let rows = if causal.is_empty() { batch } else { 2 * batch };
        normalized.copy_from_slice(h);
        self.project_norm.run(normalized);

        // A group matrix can be larger than L1. Reuse it for the available
        // hops before advancing to the next pair of bands. Both decoder
        // scratch arrays are free during projection.
        let packed = &mut self.tmp[..rows * pair];
        let projected = &mut self.hidden[..rows * out];
        for g in 0..GROUPS {
            let weights = &self.project[g * pair * out..][..pair * out];
            let bias = &self.project_bias[g * out..][..out];
            if rows == 1 {
                (k.mv)(
                    &normalized[g * pair..][..pair],
                    weights,
                    Some(bias),
                    projected,
                );
            } else {
                for (dst, hop) in packed.chunks_exact_mut(pair).zip(
                    normalized
                        .chunks_exact(stride)
                        .chain(causal.chunks_exact(stride)),
                ) {
                    dst.copy_from_slice(&hop[g * pair..][..pair]);
                }
                (k.mm)(packed, rows, weights, bias, projected);
            }
            for (slots, row) in self
                .slots
                .chunks_exact_mut(TOKENS * d)
                .zip(projected.chunks_exact(out))
            {
                for (s, token) in row.chunks_exact(d).enumerate() {
                    slots[(s * GROUPS + g) * d..][..d].copy_from_slice(token);
                }
            }
        }
    }

    pub(super) fn run(
        &mut self,
        h: &mut [f32],
        normalized: &mut [f32],
        frames: &mut [super::Frame],
    ) {
        let k = self.k;
        let batch = frames.len();
        let stride = h.len() / batch;
        let d = self.tmp.len() / TOKENS;
        if let Some(delay) = &mut self.lookahead {
            // Project the original and delayed carriers together. They use
            // the same weights, but only the original drives the GRUs.
            let causal = &mut delay.causal[..h.len()];
            causal.copy_from_slice(h);
            self.project_norm.run(causal);
            for (hop, frame) in h.chunks_exact_mut(stride).zip(&mut *frames) {
                delay.exchange(hop, frame);
            }
        }
        self.project_slots(h, normalized, batch);
        let (decode, original) = self.slots.split_at_mut(batch * TOKENS * d);
        for (i, ((slots, h), frame)) in decode
            .chunks_exact_mut(TOKENS * d)
            .zip(h.chunks_exact(stride))
            .zip(frames)
            .enumerate()
        {
            let past = &mut self.past;
            if let Some(delay) = &mut self.lookahead {
                self.memory
                    .run(k, &original[i * TOKENS * d..][..TOKENS * d], past);
                delay.exchange_past(past);
            } else {
                self.memory.run(k, slots, past);
            }
            for (x, m) in slots.iter_mut().zip(past.iter()) {
                *x += m;
            }
            self.joint.run(k, slots, past, &mut self.tmp);
            self.stem.run(k, slots, past, &mut self.tmp);

            self.tmp.copy_from_slice(slots);
            self.norm.run(&mut self.tmp);
            self.up.run(k, &self.tmp, &mut self.hidden);
            (k.silu)(&mut self.hidden);
            // The old memory read is no longer needed.
            self.down.run(k, &self.hidden, past);
            for (i, ((row, z), delta)) in slots
                .chunks_exact_mut(d)
                .zip(self.tmp.chunks_exact(d))
                .zip(past.chunks_exact(d))
                .enumerate()
            {
                let gain = ff_gain(i / GROUPS, z, &self.ff_logits, &self.context);
                for (x, v) in row.iter_mut().zip(delta) {
                    *x += gain * v;
                }
            }
            self.tmp.copy_from_slice(slots);
            let gains = self.ownership.gains(&mut self.tmp);
            self.head
                .run(k, h, &frame.presence, slots, &gains, &mut frame.logits);
        }
    }
}

fn ff_gain(stem: usize, z: &[f32], logits: &[f32], context: &[f32]) -> f32 {
    // Only D, B, V and P have context rows. Guitar has a scalar logit.
    let shift = match stem {
        5 => return 0.5,
        3 => 0.,
        _ => {
            let offset = stem.min(3) * z.len();
            0.4 * dot(z, &context[offset..][..z.len()]).tanh()
        }
    };
    2. * sigmoid(logits[stem] + shift)
}

struct Ownership {
    norm: Norm,
    stem: Vec<f32>,
    bias: Vec<f32>,
    unclaimed: Vec<f32>,
    other: f32,
    strength: Vec<f32>,
}

impl Ownership {
    fn new(w: &mut Weights, d: usize) -> Result<Self, String> {
        let mut strength = w.take("ownership.strength_logits", &[STEMS])?;
        for x in &mut strength {
            *x = 0.5 * sigmoid(*x);
        }
        Ok(Self {
            norm: Norm::identity(d),
            stem: w.take("ownership.stem.weight", &[1, d])?,
            bias: w.take("ownership.stem_bias", &[STEMS, 1])?,
            unclaimed: w.take("ownership.unclaimed.weight", &[1, d])?,
            other: w.take("ownership.unclaimed.bias", &[1])?[0],
            strength,
        })
    }

    fn gains(&self, x: &mut [f32]) -> [f32; TOKENS] {
        self.norm.run(x);
        let d = self.stem.len();
        let mut gains = [0.; TOKENS];
        for g in 0..GROUPS {
            let mut p = [0.; STEMS + 1];
            let mut mean = [0.; 48];
            for (s, score) in p[..STEMS].iter_mut().enumerate() {
                let z = &x[(s * GROUPS + g) * d..][..d];
                *score = dot(z, &self.stem) + self.bias[s];
                for (m, v) in mean.iter_mut().zip(z) {
                    *m += v;
                }
            }
            for m in &mut mean[..d] {
                *m /= STEMS as f32;
            }
            p[STEMS] = dot(&mean[..d], &self.unclaimed) + self.other;
            softmax(&mut p);
            for s in 0..STEMS {
                gains[s * GROUPS + g] = (self.strength[s] * (7. * p[s] - 1.).tanh()).exp();
            }
        }
        gains
    }
}

struct Head {
    norm: Norm,
    project: Linear,
    carrier: Vec<f32>,
    z: Vec<f32>,
    inject: Vec<f32>,
    control: Linear,
    controls: Vec<f32>,
    mask: Vec<f32>,
    bias: Vec<f32>,
}

impl Head {
    fn new(w: &mut Weights, c: Config, width: usize) -> Result<Self, String> {
        let d = c.head;
        Ok(Self {
            norm: Norm::new(w, "head.0", c.width)?,
            project: Linear::new(w, "head.1", c.width, STEMS * d, true)?,
            carrier: vec![0.; BANDS * c.width],
            z: vec![0.; BANDS * STEMS * d],
            inject: w.take("presence.inject", &[STEMS, d])?,
            control: Linear::new(w, "control", width, 2 * (d + COEFS), true)?,
            controls: vec![0.; TOKENS * 2 * (d + COEFS)],
            mask: w.take("mask", &[STEMS, GROUPS, d, COEFS])?,
            bias: w.take("bias", &[STEMS, BANDS, COEFS])?,
        })
    }

    fn run(
        &mut self,
        k: &Kernels,
        h: &[f32],
        presence: &[f32; STEMS],
        slots: &[f32],
        gains: &[f32; TOKENS],
        logits: &mut [f32],
    ) {
        self.carrier.copy_from_slice(h);
        self.norm.run(&mut self.carrier);
        self.project.run(k, &self.carrier, &mut self.z);
        (k.silu)(&mut self.z);
        self.control.run(k, slots, &mut self.controls);
        let d = self.inject.len() / STEMS;
        for (s, p) in presence.iter().enumerate() {
            let drive = p.tanh();
            let inject = &self.inject[s * d..][..d];
            for b in 0..BANDS {
                let i = s * BANDS + b;
                let token = i / 2;
                let z = &mut self.z[(b * STEMS + s) * d..][..d];
                let (offset, direct) = self.controls[i * (d + COEFS)..][..d + COEFS].split_at(d);
                for ((v, w), o) in z.iter_mut().zip(inject).zip(offset) {
                    *v = (*v + drive * w) + o;
                }
                let mask = &self.mask[token * d * COEFS..][..d * COEFS];
                let y = &mut logits[i * COEFS..][..COEFS];
                (k.mv)(z, mask, None, y);
                for ((v, bias), a) in y.iter_mut().zip(&self.bias[i * COEFS..]).zip(direct) {
                    *v = (*v + bias + a) * gains[token];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guitar_is_scalar_piano_uses_fourth_context_row_and_other_is_fixed() {
        let logits = [0., 0., 0., 1., 0.];
        let context = [0., 0., 0., -1.];
        let gain = |stem| ff_gain(stem, &[1.], &logits, &context);
        assert_eq!(gain(3), 2. * sigmoid(1.));
        assert_eq!(gain(4), 2. * sigmoid(-0.4 * 1f32.tanh()));
        assert_eq!(gain(5), 0.5);
    }

    #[test]
    fn unclaimed_competes_with_all_six_stems() {
        let ownership = Ownership {
            norm: Norm::identity(1),
            stem: vec![0.],
            bias: vec![0.; STEMS],
            unclaimed: vec![0.],
            other: 8f32.ln(),
            strength: vec![0.25; STEMS],
        };
        let expected = (-0.25 * 0.5f32.tanh()).exp();
        for gain in ownership.gains(&mut [0.; TOKENS]) {
            assert!((gain - expected).abs() < 1e-6);
        }
    }
}

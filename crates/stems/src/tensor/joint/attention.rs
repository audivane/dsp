use super::{GROUPS, Kernels, Linear, Norm, STEMS, TOKENS, Weights};

pub(super) struct Attention {
    norm: Norm,
    project: Linear,
    memory: Option<Linear>,
    gain: Vec<f32>,
    out: Linear,
    dim: usize,
    qkv: Vec<f32>,
    extra: Vec<f32>,
    mixed: Vec<f32>,
    scratch: Scratch,
}

// Pack one head at a time, with K transposed for Q K^T.
struct Scratch {
    q: Vec<f32>,
    kt: Vec<f32>,
    v: Vec<f32>,
    scores: Vec<f32>,
    y: Vec<f32>,
}

impl Scratch {
    fn new(n: usize, d: usize) -> Self {
        Self {
            q: vec![0.; n * d],
            kt: vec![0.; n * d],
            v: vec![0.; n * d],
            scores: vec![0.; n * n],
            y: vec![0.; n * d],
        }
    }

    fn attend(&mut self, k: &Kernels, n: usize, d: usize) {
        let zero = [0.; TOKENS];
        (k.mm)(&self.q, n, &self.kt, &zero[..n], &mut self.scores);
        let scale = (d as f32).sqrt().recip();
        for row in self.scores.chunks_exact_mut(n) {
            for x in &mut *row {
                *x *= scale;
            }
            (k.softmax)(row);
        }
        (k.mm)(&self.scores, n, &self.v, &zero[..d], &mut self.y);
    }
}

impl Attention {
    pub(super) fn new(
        w: &mut Weights,
        width: usize,
        dim: usize,
        stem: bool,
    ) -> Result<Self, String> {
        let (name, heads, n) = if stem {
            ("passes.0.stem", 2, STEMS)
        } else {
            ("passes.0.joint", 3, TOKENS)
        };
        let inner = heads * dim;
        Ok(Self {
            norm: Norm::new(w, &format!("{name}.norm"), width)?,
            project: Linear::new(w, &format!("{name}.qkv"), width, 3 * inner, true)?,
            memory: if stem {
                Some(Linear::new(
                    w,
                    "passes.0.stem.memory_qkv",
                    width,
                    3 * inner,
                    false,
                )?)
            } else {
                None
            },
            gain: w.take(&format!("{name}.qk.gain"), &[2, heads, 1, dim])?,
            out: Linear::new(w, &format!("{name}.out"), inner, width, true)?,
            dim,
            qkv: vec![0.; TOKENS * 3 * inner],
            extra: if stem {
                vec![0.; TOKENS * 3 * inner]
            } else {
                Vec::new()
            },
            mixed: vec![0.; TOKENS * inner],
            scratch: Scratch::new(n, dim),
        })
    }

    pub(super) fn run(&mut self, k: &Kernels, slots: &mut [f32], past: &[f32], tmp: &mut [f32]) {
        tmp.copy_from_slice(slots);
        self.norm.run(tmp);
        self.project.run(k, tmp, &mut self.qkv);
        let stride = if let Some(memory) = &self.memory {
            memory.run(k, past, &mut self.extra);
            for (x, m) in self.qkv.iter_mut().zip(&self.extra) {
                *x += m;
            }
            GROUPS
        } else {
            1
        };
        let inner = self.gain.len() / 2;
        let d = self.dim;
        // The joint pass sees 96 tokens. The stem pass sees six tokens
        // strided by 16, once per frequency group.
        let n = TOKENS / stride;
        let a = &mut self.scratch;
        for group in 0..stride {
            for head in (0..inner).step_by(d) {
                for i in 0..n {
                    let token = group + i * stride;
                    let row = &self.qkv[3 * inner * token + head..];
                    a.q[i * d..][..d].copy_from_slice(&row[..d]);
                    a.y[i * d..][..d].copy_from_slice(&row[inner..][..d]);
                    a.v[i * d..][..d].copy_from_slice(&row[2 * inner..][..d]);
                }
                // Reuse the output buffer for K until its normalized rows are transposed.
                (k.rmsnorm)(&mut a.q, &self.gain[head..][..d]);
                (k.rmsnorm)(&mut a.y, &self.gain[inner + head..][..d]);
                for (i, key) in a.y.chunks_exact(d).enumerate() {
                    for (j, v) in key.iter().enumerate() {
                        a.kt[j * n + i] = *v;
                    }
                }
                a.attend(k, n, d);
                for (i, row) in a.y.chunks_exact(d).enumerate() {
                    let token = group + i * stride;
                    self.mixed[token * inner + head..][..d].copy_from_slice(row);
                }
            }
        }
        self.out.run(k, &self.mixed, tmp);
        for (s, x) in slots.iter_mut().zip(tmp) {
            *s += *x;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::kernels::SCALAR;

    #[test]
    fn attention_normalizes_each_query_across_keys_and_scales_by_head_width() {
        let mut a = Scratch::new(2, 4);
        a.q[0] = 2.;
        a.kt[1] = 3f32.ln();
        a.v[0] = 4.;
        a.v[5] = 8.;
        a.attend(&SCALAR, 2, 4);
        for (x, y) in a.y.iter().zip([1., 6., 0., 0., 2., 4., 0., 0.]) {
            assert!((x - y).abs() < 1e-5);
        }
    }
}

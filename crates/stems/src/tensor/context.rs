//! R48 context. Eight pooled hops form a token. Its FiLM starts to affect
//! the trunk on the next hop and reaches full strength eight hops later.
use super::{
    Config, Kernels, Linear, Weights,
    memory::{dot, softmax},
    trunk::Norm,
};

const HOPS: usize = 8;
const BANDS: usize = 32;
const HEADS: usize = 2;

struct Mlp {
    norm: Norm,
    up: Linear,
    down: Linear,
    hidden: Vec<f32>,
}

impl Mlp {
    fn new(
        w: &mut Weights,
        name: &str,
        norm: &str,
        d: usize,
        hidden: usize,
    ) -> Result<Self, String> {
        Ok(Self {
            norm: Norm::new(w, &format!("{name}.{norm}"), d)?,
            up: Linear::new(w, &format!("{name}.mlp.0"), d, hidden, true)?,
            down: Linear::new(w, &format!("{name}.mlp.2"), hidden, d, true)?,
            hidden: vec![0.; hidden],
        })
    }

    fn run(&mut self, k: &Kernels, x: &mut [f32], tmp: &mut [f32]) {
        tmp.copy_from_slice(x);
        self.norm.run(tmp);
        self.up.run(k, tmp, &mut self.hidden);
        (k.silu)(&mut self.hidden);
        self.down.run(k, &self.hidden, tmp);
        add(x, tmp);
    }
}

fn add(x: &mut [f32], y: &[f32]) {
    for (a, b) in x.iter_mut().zip(y) {
        *a += b;
    }
}

struct Conv {
    taps: Vec<f32>,
    history: Vec<f32>,
    mlp: Mlp,
}

impl Conv {
    fn run(&mut self, k: &Kernels, x: &mut [f32], tmp: &mut [f32]) {
        let d = x.len();
        let (old, recent) = self.history.split_at(self.history.len() / 2);
        let (a, rest) = self.taps.split_at(d);
        let (b, c) = rest.split_at(d);
        for i in 0..d {
            tmp[i] = x[i] + old[i] * a[i] + recent[i] * b[i] + x[i] * c[i];
        }
        // Each block caches its input, before either residual.
        self.history.copy_within(d.., 0);
        let last = self.history.len() - d;
        self.history[last..].copy_from_slice(x);
        x.copy_from_slice(tmp);
        self.mlp.run(k, x, tmp);
    }
}

struct Head {
    temperature: f32,
    slope: f32,
    sink: f32,
    keys: Vec<f32>,
    values: Vec<f32>,
    scores: Vec<f32>,
    next: usize,
    count: usize,
}

impl Head {
    fn new(dh: usize, window: usize, temperature: f32, slope: f32, sink: f32) -> Self {
        Self {
            temperature,
            slope,
            sink,
            keys: vec![0.; dh * window],
            values: vec![0.; dh * window],
            scores: vec![0.; window + 1],
            next: 0,
            count: 0,
        }
    }

    fn reset(&mut self) {
        self.next = 0;
        self.count = 0;
    }

    fn run(&mut self, q: &mut [f32], key: &mut [f32], value: &[f32], out: &mut [f32]) {
        for row in [&mut *q, &mut *key] {
            let norm = dot(row, row).sqrt().max(1e-12);
            for v in row {
                *v /= norm;
            }
        }
        let dh = q.len();
        let window = self.scores.len() - 1;
        let start = self.next * dh;
        self.keys[start..start + dh].copy_from_slice(key);
        self.values[start..start + dh].copy_from_slice(value);
        self.next = (self.next + 1) % window;
        self.count = (self.count + 1).min(window);

        // Score oldest through current. The final softmax entry carries no value.
        let oldest = self.next + window - self.count;
        let scores = &mut self.scores[..=self.count];
        for (i, score) in scores[..self.count].iter_mut().enumerate() {
            let offset = ((oldest + i) % window) * dh;
            let dist = self.count - 1 - i;
            *score = dot(q, &self.keys[offset..offset + dh]) * self.temperature
                - self.slope * dist as f32;
        }
        scores[self.count] = self.sink;
        softmax(scores);
        out.fill(0.);
        for (i, score) in scores[..self.count].iter().enumerate() {
            let offset = ((oldest + i) % window) * dh;
            for (dst, src) in out.iter_mut().zip(&self.values[offset..offset + dh]) {
                *dst += score * src;
            }
        }
    }
}

struct Attention {
    norm: Norm,
    qkv: Linear,
    packed: Vec<f32>,
    heads: [Head; HEADS],
    out: Linear,
    mlp: Mlp,
}

impl Attention {
    fn new(
        w: &mut Weights,
        index: usize,
        d: usize,
        hidden: usize,
        window: usize,
    ) -> Result<Self, String> {
        let name = format!("context.blocks.{index}");
        let temp = w.take(&format!("{name}.temp"), &[HEADS, 1, 1])?;
        let slope = w.take(&format!("{name}.slope"), &[HEADS, 1, 1])?;
        let sink = w.take(&format!("{name}.sink"), &[HEADS, 1, 1])?;
        Ok(Self {
            norm: Norm::new(w, &format!("{name}.norm"), d)?,
            qkv: Linear::new(w, &format!("{name}.qkv"), d, 3 * d, true)?,
            packed: vec![0.; 3 * d],
            heads: std::array::from_fn(|i| {
                Head::new(d / HEADS, window, temp[i].exp(), slope[i], sink[i])
            }),
            out: Linear::new(w, &format!("{name}.out"), d, d, true)?,
            mlp: Mlp::new(w, &name, "norm2", d, hidden)?,
        })
    }

    fn run(&mut self, k: &Kernels, x: &mut [f32], tmp: &mut [f32]) {
        tmp.copy_from_slice(x);
        self.norm.run(tmp);
        self.qkv.run(k, tmp, &mut self.packed);
        let d = x.len();
        let (q, kv) = self.packed.split_at_mut(d);
        let (keys, values) = kv.split_at_mut(d);
        let dh = d / HEADS;
        for (i, head) in self.heads.iter_mut().enumerate() {
            let r = i * dh..(i + 1) * dh;
            head.run(
                &mut q[r.clone()],
                &mut keys[r.clone()],
                &values[r.clone()],
                &mut tmp[r],
            );
        }
        self.out.run(k, tmp, q);
        add(x, q);
        self.mlp.run(k, x, tmp);
    }
}

pub(super) struct Context {
    k: &'static Kernels,
    inorm: Norm,
    pool: Linear,
    proj: Linear,
    conv: Vec<Conv>,
    attention: Attention,
    onorm: Norm,
    readout: Linear,
    film: Linear,
    films: Films,
    scratch: Vec<f32>,
    pooled: Vec<f32>,
    sum: Vec<f32>,
    token: Vec<f32>,
}

impl Context {
    pub(super) fn new(w: &mut Weights, c: Config, k: &'static Kernels) -> Result<Self, String> {
        // Both presets use the same per-band size for pooling and FiLM rank.
        let (rank, d, hidden, window, dilations): (_, _, _, _, &[usize]) = if c.shared {
            (4, 48, 96, 64, &[1, 3])
        } else {
            (8, 128, 512, 128, &[1, 2, 4])
        };
        let mut conv = Vec::new();
        for (i, &dilation) in dilations.iter().enumerate() {
            let name = format!("context.blocks.{i}");
            conv.push(Conv {
                taps: w.take(&format!("{name}.taps"), &[3, d])?,
                history: vec![0.; 2 * dilation * d],
                mlp: Mlp::new(w, &name, "norm", d, hidden)?,
            });
        }
        let size = BANDS * c.width;
        Ok(Self {
            k,
            inorm: Norm::new(w, "context.inorm", c.width)?,
            pool: Linear::new(w, "context.pool", c.width, rank, true)?,
            proj: Linear::new(w, "context.proj", BANDS * rank, d, true)?,
            conv,
            attention: Attention::new(w, dilations.len(), d, hidden, window)?,
            onorm: Norm::new(w, "context.onorm", d)?,
            readout: Linear::new(w, "context.readout", d, BANDS * rank, true)?,
            film: Linear::new(w, "context.film", rank, 2 * c.width, true)?,
            films: Films::new(2 * size),
            scratch: vec![0.; size],
            pooled: vec![0.; BANDS * rank],
            sum: vec![0.; BANDS * rank],
            token: vec![0.; d],
        })
    }

    pub(super) fn reset(&mut self) {
        self.films.reset();
        self.sum.fill(0.);
        for conv in &mut self.conv {
            conv.history.fill(0.);
        }
        for head in &mut self.attention.heads {
            head.reset();
        }
    }

    pub(super) fn run(&mut self, h: &[f32]) -> &[f32] {
        self.scratch.copy_from_slice(h);
        self.inorm.run(&mut self.scratch);
        self.pool.run(self.k, &self.scratch, &mut self.pooled);
        add(&mut self.sum, &self.pooled);
        if let Some(next) = self.films.advance() {
            for v in &mut self.sum {
                *v /= HOPS as f32;
            }
            self.proj.run(self.k, &self.sum, &mut self.token);
            self.sum.fill(0.);
            let tmp = &mut self.scratch[..self.token.len()];
            for conv in &mut self.conv {
                conv.run(self.k, &mut self.token, tmp);
            }
            self.attention.run(self.k, &mut self.token, tmp);
            self.onorm.run(&mut self.token);
            self.readout.run(self.k, &self.token, &mut self.pooled);
            self.film.run(self.k, &self.pooled, next);
        }
        &self.films.output
    }
}

struct Films {
    phase: usize,
    older: Vec<f32>,
    newer: Vec<f32>,
    output: Vec<f32>,
}

impl Films {
    fn new(size: usize) -> Self {
        Self {
            phase: 0,
            older: vec![0.; size],
            newer: vec![0.; size],
            output: vec![0.; size],
        }
    }

    fn reset(&mut self) {
        self.phase = 0;
        self.older.fill(0.);
        self.newer.fill(0.);
    }

    /// Produce this hop before making room for any newly completed token.
    fn advance(&mut self) -> Option<&mut [f32]> {
        self.phase += 1;
        if self.phase == HOPS {
            self.output.copy_from_slice(&self.newer);
            self.phase = 0;
            std::mem::swap(&mut self.older, &mut self.newer);
            Some(&mut self.newer)
        } else {
            let t = self.phase as f32 / HOPS as f32;
            for ((out, a), b) in self.output.iter_mut().zip(&self.older).zip(&self.newer) {
                *out = a + (b - a) * t;
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn film_starts_one_hop_after_token_closes() {
        let mut films = Films::new(1);
        for hop in 1..=25 {
            if let Some(next) = films.advance() {
                assert_eq!(hop % 8, 0);
                next[0] = hop as f32;
            }
            assert_eq!(films.output[0], (hop - 8).max(0) as f32);
        }
        films.reset();
        for _ in 0..7 {
            assert!(films.advance().is_none());
            assert_eq!(films.output, [0.]);
        }
        assert!(films.advance().is_some());
    }

    #[test]
    fn window_includes_current_and_sink_and_evicts_oldest() {
        let mut head = Head::new(1, 2, 1., 0., 0.);
        let mut out = [0.];
        for (value, expected) in [(6., 3.), (3., 3.), (9., 4.)] {
            head.run(&mut [0.], &mut [0.], &[value], &mut out);
            assert!((out[0] - expected).abs() < 1e-6);
        }
        head.reset();
        head.run(&mut [0.], &mut [0.], &[2.], &mut out);
        assert_eq!(out, [1.]);
    }

    #[test]
    fn normalized_attention_applies_temperature_and_distance() {
        let mut head = Head::new(2, 3, 2., 1., 0.);
        let mut out = [0.; 2];
        head.run(&mut [1., 0.], &mut [4., 0.], &[1., 0.], &mut out);
        head.run(&mut [3., 0.], &mut [0., 5.], &[0., 1.], &mut out);
        let e = std::f32::consts::E;
        assert!((out[0] - e / (e + 2.)).abs() < 1e-6);
        assert!((out[1] - 1. / (e + 2.)).abs() < 1e-6);
    }
}

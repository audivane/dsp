//! One causal hop of the post-R45 band network. Inputs and hidden rows are
//! band-major. The final logits are source-major, before complex mask limiting.
use super::{
    Config, Kernels, Linear, Memory, Splitter, Weights, context::Context, joint::Joint,
    timeline::Timeline,
};

const BANDS: usize = 32;
const FEATURES: usize = 19;
const COEFS: usize = 16;
const MASK: usize = BANDS * COEFS;
const DILATIONS: [usize; 8] = [1, 3, 9, 27, 1, 3, 9, 27];

pub(super) struct Norm {
    gain: Vec<f32>,
    bias: Vec<f32>,
}

impl Norm {
    pub(super) fn identity(width: usize) -> Self {
        Self {
            gain: vec![1.; width],
            bias: vec![0.; width],
        }
    }

    pub(super) fn new(w: &mut Weights, name: &str, width: usize) -> Result<Self, String> {
        Ok(Self {
            gain: w.take(&format!("{name}.weight"), &[width])?,
            bias: w.take(&format!("{name}.bias"), &[width])?,
        })
    }

    pub(super) fn run(&self, x: &mut [f32]) {
        let n = self.gain.len();
        for row in x.chunks_exact_mut(n) {
            let mean = row.iter().sum::<f32>() / n as f32;
            let var = row.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n as f32;
            let inv = (var + 1e-5).sqrt().recip();
            for ((v, gain), bias) in row.iter_mut().zip(&self.gain).zip(&self.bias) {
                *v = (*v - mean) * inv * gain + bias;
            }
        }
    }
}

/// Tiny and Small share each matrix among four consecutive bands. The
/// embedding always uses this format, including on Medium.
struct Banded {
    rows: usize,
    input: usize,
    output: usize,
    weight: Vec<f32>,
    bias: Vec<f32>,
}

impl Banded {
    fn new(
        w: &mut Weights,
        name: &str,
        input: usize,
        output: usize,
        shared: bool,
    ) -> Result<Self, String> {
        let (groups, weight, bias) = if shared {
            (8, "w", "b")
        } else {
            (BANDS, "weight", "bias")
        };
        Ok(Self {
            rows: BANDS / groups,
            input,
            output,
            weight: w.take(&format!("{name}.{weight}"), &[groups, input, output])?,
            bias: w.take(&format!("{name}.{bias}"), &[groups, 1, output])?,
        })
    }

    fn group(&self, k: &Kernels, band: usize, batch: usize, x: &[f32], y: &mut [f32]) {
        let stride = self.input * self.output;
        (k.mm)(
            x,
            batch,
            &self.weight[band * stride..][..stride],
            &self.bias[band * self.output..][..self.output],
            y,
        );
    }

    fn run(&self, k: &Kernels, x: &[f32], y: &mut [f32]) {
        debug_assert_eq!(x.len(), BANDS * self.input);
        debug_assert_eq!(y.len(), BANDS * self.output);
        let inputs = x.chunks_exact(self.rows * self.input);
        let outputs = y.chunks_exact_mut(self.rows * self.output);
        let weights = self.weight.chunks_exact(self.input * self.output);
        let biases = self.bias.chunks_exact(self.output);
        for (((a, b), weight), bias) in inputs.zip(outputs).zip(weights).zip(biases) {
            if self.rows == 1 {
                (k.mv)(a, weight, Some(bias), b);
            } else {
                (k.mm)(a, self.rows, weight, bias, b);
            }
        }
    }
}

struct Cross {
    norm: Norm,
    down: Banded,
    dense: Linear,
    up: Banded,
}

impl Cross {
    fn new(w: &mut Weights, c: Config, index: usize) -> Result<Self, String> {
        let name = format!("cross.{index}");
        let size = BANDS * c.k;
        Ok(Self {
            norm: Norm::new(w, &format!("{name}.norm"), c.width)?,
            down: Banded::new(w, &format!("{name}.down"), c.width, c.k, c.shared)?,
            dense: Linear::new(w, &format!("{name}.dense"), size, size, true)?,
            up: Banded::new(w, &format!("{name}.up"), c.k, c.width, c.shared)?,
        })
    }

    fn run(&self, k: &Kernels, h: &mut [f32], tmp: &mut [f32], hidden: &mut [f32]) {
        tmp.copy_from_slice(h);
        self.norm.run(tmp);
        // Pack the bottleneck vectors so one dense projection can reuse its
        // weights across all available hops. No temporal state lives here.
        let stride = self.down.input * BANDS;
        let n = self.down.output * BANDS;
        let packed = h.len() / stride * n;
        for (src, dst) in tmp.chunks_exact(stride).zip(hidden.chunks_exact_mut(n)) {
            self.down.run(k, src, dst);
        }
        self.dense.run(k, &hidden[..packed], &mut tmp[..packed]);
        (k.silu)(&mut tmp[..packed]);
        for (hop, src) in h
            .chunks_exact_mut(stride)
            .zip(tmp[..packed].chunks_exact(n))
        {
            self.up.run(k, src, &mut hidden[..stride]);
            add(hop, &hidden[..stride]);
        }
    }
}

fn add(x: &mut [f32], residual: &[f32]) {
    debug_assert_eq!(x.len(), residual.len());
    for (v, r) in x.iter_mut().zip(residual) {
        *v += r;
    }
}

struct Block {
    taps: Vec<f32>,
    band: Vec<f32>,
    norm: Norm,
    first: Banded,
    second: Banded,
    scale: Vec<f32>,
    cross: Option<Cross>,
    history: Vec<f32>,
    cursor: usize,
}

impl Block {
    fn new(w: &mut Weights, c: Config, index: usize, dilation: usize) -> Result<Self, String> {
        let name = format!("blocks.{index}");
        let width = c.width;
        Ok(Self {
            taps: w.take(&format!("{name}.taps"), &[3, width])?,
            band: w.take(&format!("{name}.band"), &[BANDS, BANDS])?,
            norm: Norm::new(w, &format!("{name}.norm"), width)?,
            first: Banded::new(w, &format!("{name}.mix.0"), width, c.hidden, c.shared)?,
            second: Banded::new(w, &format!("{name}.mix.2"), c.hidden, width, c.shared)?,
            scale: w.take(&format!("{name}.scale"), &[BANDS, width])?,
            cross: if index % 2 == 1 {
                Some(Cross::new(w, c, index)?)
            } else {
                None
            },
            history: vec![0.; 2 * dilation * BANDS * width],
            cursor: 0,
        })
    }

    fn temporal(&mut self, k: &Kernels, h: &mut [f32], tmp: &mut [f32], zeros: &[f32]) {
        // The ring retains inputs to this block, before temporal or band mixing.
        let width = self.first.input;
        let mid = (self.cursor + self.history.len() / 2) % self.history.len();
        let old = &self.history[self.cursor..self.cursor + h.len()];
        let recent = &self.history[mid..mid + h.len()];
        let (t0, rest) = self.taps.split_at(width);
        let (t1, t2) = rest.split_at(width);
        for (band, dst) in tmp.chunks_exact_mut(width).enumerate() {
            let start = band * width;
            for j in 0..width {
                let i = start + j;
                dst[j] = h[i] + old[i] * t0[j] + recent[i] * t1[j] + h[i] * t2[j];
            }
        }
        self.history[self.cursor..self.cursor + h.len()].copy_from_slice(h);
        self.cursor = (self.cursor + h.len()) % self.history.len();

        (k.mm)(&self.band, BANDS, tmp, zeros, h);
        add(h, tmp);
        tmp.copy_from_slice(h);
        self.norm.run(tmp);
    }

    fn run(
        &mut self,
        k: &Kernels,
        h: &mut [f32],
        tmp: &mut [f32],
        hidden: &mut [f32],
        zeros: &[f32],
    ) {
        let stride = self.scale.len();
        for (hop, scratch) in h.chunks_exact_mut(stride).zip(tmp.chunks_exact_mut(stride)) {
            self.temporal(k, hop, scratch, zeros);
        }
        let batch = h.len() / stride;
        if batch > 1 && self.first.rows == 1 {
            // The Medium model has a different pair of matrices at each
            // band. Visit all available hops before evicting those weights.
            let width = self.first.input;
            let mid = self.first.output;
            // Reuse the normal 32-band scratch for at most eight rows
            // of the hidden and the narrower input/output activations.
            let (inner, rest) = hidden.split_at_mut(batch * mid);
            let packed = &mut rest[..batch * width];
            for band in 0..BANDS {
                let start = band * width;
                for (row, hop) in packed.chunks_exact_mut(width).zip(tmp.chunks_exact(stride)) {
                    row.copy_from_slice(&hop[start..start + width]);
                }
                self.first.group(k, band, batch, packed, inner);
                (k.silu)(inner);
                self.second.group(k, band, batch, inner, packed);
                for (row, hop) in packed.chunks_exact(width).zip(h.chunks_exact_mut(stride)) {
                    for ((v, x), scale) in hop[start..start + width]
                        .iter_mut()
                        .zip(row)
                        .zip(&self.scale[start..])
                    {
                        *v += x * scale;
                    }
                }
            }
        } else {
            for (hop, scratch) in h.chunks_exact_mut(stride).zip(tmp.chunks_exact_mut(stride)) {
                self.first.run(k, scratch, hidden);
                (k.silu)(hidden);
                self.second.run(k, hidden, scratch);
                for ((v, residual), scale) in hop.iter_mut().zip(scratch.iter()).zip(&self.scale) {
                    *v += residual * scale;
                }
            }
        }
    }
}

struct Harmonics {
    left: Vec<usize>,
    frac: Vec<f32>,
    valid: Vec<f32>,
    encode: Linear,
    gate: Linear,
    out: Linear,
}

impl Harmonics {
    fn new(w: &mut Weights, width: usize) -> Result<Self, String> {
        let left = w.take("harmonics.left", &[MASK])?;
        if left
            .iter()
            .any(|v| !(0.0..127.0).contains(v) || v.fract() != 0.)
        {
            return Err("invalid harmonic interpolation index".into());
        }
        Ok(Self {
            left: left.into_iter().map(|i| i as usize).collect(),
            frac: w.take("harmonics.frac", &[MASK])?,
            valid: w.take("harmonics.valid", &[MASK])?,
            encode: Linear::new(w, "harmonics.encode", 16, 8, true)?,
            gate: Linear::new(w, "harmonics.gate", width, 8, true)?,
            out: Linear::new(w, "harmonics.out", 8, width, false)?,
        })
    }

    fn run(&self, k: &Kernels, main: &[f32], h: &mut [f32], tmp: &mut [f32]) {
        let mut fine = [0.; BANDS * 4];
        for (row, dst) in main
            .as_chunks::<FEATURES>()
            .0
            .iter()
            .zip(fine.as_chunks_mut::<4>().0.iter_mut())
        {
            dst.copy_from_slice(&row[12..16]);
        }
        let mut cues = [0.; MASK];
        for (i, cue) in cues.iter_mut().enumerate() {
            let j = self.left[i];
            *cue = (fine[j] + (fine[j + 1] - fine[j]) * self.frac[i]) * self.valid[i];
        }
        let mut encoded = [0.; BANDS * 8];
        let mut gate = [0.; BANDS * 8];
        self.encode.run(k, &cues, &mut encoded);
        self.gate.run(k, h, &mut gate);
        for (v, g) in encoded.iter_mut().zip(gate) {
            *v *= (1. + (-g).exp()).recip();
        }
        self.out.run(k, &encoded, tmp);
        add(h, tmp);
    }
}

/// The V7 splitter adds a cross-band residual and a slowly varying real gain
/// to each of the two secondary masks. The four primary masks are unaffected.
struct Gates {
    norm: Norm,
    pool: Linear,
    dense: Linear,
    writer: Linear,
    read: Linear,
    gate_add: Linear,
    rate: f32,
    slow: [f32; 16],
    normalized: Vec<f32>,
}

impl Gates {
    fn new(w: &mut Weights, split: usize) -> Result<Self, String> {
        let decay = w.take("splitter.decay_log", &[])?[0];
        if decay >= 0. {
            return Err("invalid splitter decay".into());
        }
        Ok(Self {
            norm: Norm::new(w, "splitter.pool.0", split)?,
            pool: Linear::new(w, "splitter.pool.1", split, 2, true)?,
            dense: Linear::new(w, "splitter.dense.0", 64, 64, true)?,
            writer: Linear::new(w, "splitter.writer.0", 64, 16, true)?,
            read: Linear::new(w, "splitter.read", 16, 64, false)?,
            gate_add: Linear::new(w, "splitter.gate_add", 2, 34, false)?,
            rate: -decay.exp_m1(),
            slow: [0.; 16],
            normalized: vec![0.; BANDS * split],
        })
    }

    fn run(&mut self, k: &Kernels, hidden: &[f32], local: &mut [f32]) {
        self.normalized.copy_from_slice(hidden);
        self.norm.run(&mut self.normalized);
        let mut pooled = [0.; 64];
        let mut writer = [0.; 16];
        let mut mixed = [0.; 64];
        let mut read = [0.; 64];
        let mut delta = [0.; 34 * BANDS];
        self.pool.run(k, &self.normalized, &mut pooled);
        self.writer.run(k, &pooled, &mut writer);
        for (s, u) in self.slow.iter_mut().zip(writer) {
            *s += self.rate * (u.tanh() - *s);
        }
        self.dense.run(k, &pooled, &mut mixed);
        (k.silu)(&mut mixed);
        self.read.run(k, &self.slow, &mut read);
        add(&mut mixed, &read);
        self.gate_add.run(k, &mixed, &mut delta);
        for (pair, cond) in local
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .zip(delta.as_chunks::<34>().0.iter())
        {
            for (stem, mask) in pair.as_chunks_mut::<COEFS>().0.iter_mut().enumerate() {
                let gain = 1. + cond[32 + stem].tanh();
                for (v, d) in mask.iter_mut().zip(&cond[stem * COEFS..]) {
                    *v = *v * gain + d;
                }
            }
        }
    }
}

/// A per-band MLP conditioned on normalized features and extra instrument cues.
struct Decoder {
    first: Linear,
    second: Linear,
    width: usize,
    input: Vec<f32>,
    hidden: Vec<f32>,
    output: Vec<f32>,
}

impl Decoder {
    fn new(
        w: &mut Weights,
        (first, second): (&str, &str),
        width: usize,
        inputs: usize,
        hidden: usize,
        outputs: usize,
        bands: usize,
    ) -> Result<Self, String> {
        Ok(Self {
            first: Linear::new(w, first, width + inputs, hidden, true)?,
            second: Linear::new(w, second, hidden, outputs, true)?,
            width,
            input: vec![0.; bands * (width + inputs)],
            hidden: vec![0.; bands * hidden],
            output: vec![0.; bands * outputs],
        })
    }

    fn run(&mut self, k: &Kernels, x: &[f32], cues: &[f32]) {
        let bands = x.len() / self.width;
        let extra = cues.len() / bands;
        for ((dst, base), cue) in self
            .input
            .chunks_exact_mut(self.width + extra)
            .zip(x.chunks_exact(self.width))
            .zip(cues.chunks_exact(extra))
        {
            dst[..self.width].copy_from_slice(base);
            dst[self.width..].copy_from_slice(cue);
        }
        self.first.run(k, &self.input, &mut self.hidden);
        (k.silu)(&mut self.hidden);
        self.second.run(k, &self.hidden, &mut self.output);
    }
}

struct Heads {
    norm: Norm,
    project: Linear,
    mask: Vec<f32>,
    bias: Vec<f32>,
    drum: Decoder,
    bass: Decoder,
    split: Option<Decoder>,
    gates: Option<Gates>,
    projected: Vec<f32>,
}

impl Heads {
    fn new(w: &mut Weights, c: Config) -> Result<Self, String> {
        let width = c.width;
        let (split, gates) = match c.splitter {
            Splitter::None => (None, None),
            Splitter::Plain => (
                Some(Decoder::new(
                    w,
                    ("splitter.0", "splitter.2"),
                    width,
                    16,
                    c.split,
                    32,
                    BANDS,
                )?),
                None,
            ),
            Splitter::Gated => (
                Some(Decoder::new(
                    w,
                    ("splitter.hidden.0", "splitter.out"),
                    width,
                    16,
                    c.split,
                    32,
                    BANDS,
                )?),
                Some(Gates::new(w, c.split)?),
            ),
        };
        Ok(Self {
            norm: Norm::new(w, "head.0", width)?,
            project: Linear::new(w, "head.1", width, 4 * c.head, true)?,
            mask: w.take("mask", &[4, c.head, COEFS])?,
            bias: w.take("bias", &[4, BANDS, COEFS])?,
            drum: Decoder::new(w, ("drum.0", "drum.2"), width, 1, c.drum, COEFS, BANDS)?,
            bass: Decoder::new(w, ("bass.0", "bass.2"), width, 8, c.bass, COEFS, 12)?,
            split,
            gates,
            projected: vec![0.; BANDS * 4 * c.head],
        })
    }

    fn run(&mut self, k: &Kernels, h: &mut [f32], onset: &[f32], low: &[f32], logits: &mut [f32]) {
        self.norm.run(h);
        self.project.run(k, h, &mut self.projected);
        (k.silu)(&mut self.projected);
        let head = self.projected.len() / (BANDS * 4);
        for (band, rows) in self.projected.chunks_exact(4 * head).enumerate() {
            for (stem, row) in rows.chunks_exact(head).enumerate() {
                let i = (stem * BANDS + band) * COEFS;
                let p = stem * head * COEFS;
                (k.mv)(
                    row,
                    &self.mask[p..p + head * COEFS],
                    Some(&self.bias[i..i + COEFS]),
                    &mut logits[i..i + COEFS],
                );
            }
        }
        self.drum.run(k, h, onset);
        self.bass.run(k, &h[..12 * self.bass.width], low);
        add(&mut logits[..MASK], &self.drum.output);
        add(&mut logits[MASK..MASK + 12 * COEFS], &self.bass.output);
        if let Some(split) = &mut self.split {
            split.run(k, h, &logits[3 * MASK..4 * MASK]);
            if let Some(gates) = &mut self.gates {
                gates.run(k, &split.hidden, &mut split.output);
            }
            for (band, pair) in split
                .output
                .as_chunks::<{ 2 * COEFS }>()
                .0
                .iter()
                .enumerate()
            {
                let i = 4 * MASK + band * COEFS;
                logits[i..i + COEFS].copy_from_slice(&pair[..COEFS]);
                logits[i + MASK..i + MASK + COEFS].copy_from_slice(&pair[COEFS..]);
            }
        }
    }
}

enum DecoderPath {
    Split {
        memory: Box<Memory>,
        heads: Box<Heads>,
    },
    Joint {
        context: Box<Context>,
        timeline: Box<Timeline>,
        heads: Box<Joint>,
    },
}

pub(super) struct Trunk {
    kernels: &'static Kernels,
    embed: Banded,
    blocks: Vec<Block>,
    harmonics: Harmonics,
    path: DecoderPath,
    h: Vec<f32>,
    tmp: Vec<f32>,
    hidden: Vec<f32>,
    cross_scratch: Vec<f32>,
    zeros: Vec<f32>,
}

impl Trunk {
    pub(super) fn new(w: &mut Weights, c: Config, k: &'static Kernels) -> Result<Self, String> {
        let blocks = DILATIONS
            .into_iter()
            .enumerate()
            .map(|(i, d)| Block::new(w, c, i, d))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            kernels: k,
            embed: Banded::new(w, "embed", FEATURES, c.width, true)?,
            blocks,
            harmonics: Harmonics::new(w, c.width)?,
            path: if c.joint.is_some() {
                DecoderPath::Joint {
                    context: Box::new(Context::new(w, c, k)?),
                    timeline: Box::new(Timeline::new(w, c, k)?),
                    heads: Box::new(Joint::new(w, c, k)?),
                }
            } else {
                DecoderPath::Split {
                    memory: Box::new(Memory::new(w, c, k)?),
                    heads: Box::new(Heads::new(w, c)?),
                }
            },
            h: vec![0.; super::BATCH * BANDS * c.width],
            tmp: vec![0.; super::BATCH * BANDS * c.width],
            hidden: vec![0.; BANDS * c.hidden],
            cross_scratch: vec![0.; BANDS * c.width.max(super::BATCH * c.k)],
            zeros: vec![0.; c.width],
        })
    }

    pub(super) fn reset(&mut self) {
        for block in &mut self.blocks {
            block.history.fill(0.);
            block.cursor = 0;
        }
        match &mut self.path {
            DecoderPath::Split { memory, heads } => {
                memory.reset();
                if let Some(gates) = &mut heads.gates {
                    gates.slow.fill(0.);
                }
            }
            DecoderPath::Joint {
                context,
                timeline,
                heads,
            } => {
                context.reset();
                timeline.reset();
                heads.reset();
            }
        }
    }

    pub(super) fn remove_splitter(&mut self) {
        if let DecoderPath::Split { heads, .. } = &mut self.path {
            heads.split = None;
            heads.gates = None;
        }
    }

    /// Visit one block at a time to reuse its weights while they are still
    /// in cache. Every temporal state sees the same chronological sequence.
    pub(super) fn run(&mut self, frames: &mut [super::Frame]) {
        let k = self.kernels;
        let stride = self.zeros.len() * BANDS;
        let len = frames.len() * stride;
        for (h, frame) in self.h.chunks_exact_mut(stride).zip(&*frames) {
            self.embed.run(k, &frame.main, h);
        }
        for (i, block) in self.blocks.iter_mut().enumerate() {
            block.run(
                k,
                &mut self.h[..len],
                &mut self.tmp[..len],
                &mut self.hidden,
                &self.zeros,
            );
            if let Some(cross) = &block.cross {
                cross.run(
                    k,
                    &mut self.h[..len],
                    &mut self.tmp[..len],
                    &mut self.cross_scratch,
                );
            }
            for (h, frame) in self.h.chunks_exact_mut(stride).zip(&mut *frames) {
                match i {
                    0 => self
                        .harmonics
                        .run(k, &frame.main, h, &mut self.tmp[..stride]),
                    1 => match &mut self.path {
                        DecoderPath::Split { memory, .. } => memory.run(h, &frame.onset),
                        DecoderPath::Joint {
                            context, timeline, ..
                        } => {
                            // Context reads the unmodified block-2 output, then
                            // modulates the timeline result at this same hop.
                            let film = context.run(h);
                            timeline.run(h, &frame.onset, &frame.main, &mut frame.presence);
                            let width = self.zeros.len();
                            for (row, coeff) in
                                h.chunks_exact_mut(width).zip(film.chunks_exact(2 * width))
                            {
                                let (gamma, beta) = coeff.split_at(width);
                                for ((v, g), b) in row.iter_mut().zip(gamma).zip(beta) {
                                    *v = *v * (1. + g) + b;
                                }
                            }
                        }
                    },
                    _ => (),
                }
            }
        }
        match &mut self.path {
            DecoderPath::Split { heads, .. } => {
                for (h, frame) in self.h.chunks_exact_mut(stride).zip(frames) {
                    heads.run(k, h, &frame.onset, &frame.low, &mut frame.logits);
                }
            }
            DecoderPath::Joint { heads, .. } => {
                heads.run(&mut self.h[..len], &mut self.tmp[..len], frames);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::kernels;

    #[test]
    fn batching_unshared_mixers_preserves_every_dilated_hop() {
        // A small deterministic block exercises wraparound within a batch
        // and a partial final group without installing a model.
        const W: usize = 16;
        const H: usize = 24;
        const D: usize = BANDS * W;
        let values = |n: usize| {
            (0..n)
                .map(|i| ((i * 73 % 127) as f32 - 63.) * 0.002)
                .collect::<Vec<_>>()
        };
        let layer = |input, output| Banded {
            rows: 1,
            input,
            output,
            weight: values(BANDS * input * output),
            bias: values(BANDS * output),
        };
        let block = || Block {
            taps: values(W * 3),
            band: values(BANDS * BANDS),
            norm: Norm {
                gain: vec![1.; W],
                bias: values(W),
            },
            first: layer(W, H),
            second: layer(H, W),
            scale: values(D),
            cross: None,
            history: vec![0.; 6 * D],
            cursor: 0,
        };
        let k = kernels::best().unwrap_or(&kernels::SCALAR);
        let input = values(23 * D);
        let render = |batch| {
            let mut b = block();
            let mut samples = input.clone();
            let mut tmp = vec![0.; batch * D];
            let mut hidden = vec![0.; H * BANDS];
            for hops in samples.chunks_mut(batch * D) {
                let len = hops.len();
                b.run(k, hops, &mut tmp[..len], &mut hidden, &[0.; W]);
            }
            samples
        };
        let expected = render(1);
        for batch in 2..=super::super::BATCH {
            assert_eq!(render(batch), expected, "batch {batch}");
        }
    }
}

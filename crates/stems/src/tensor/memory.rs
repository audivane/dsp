//! R45 timeline and shared R45/R48 evidence memory. Local history runs per band and hop. The shared delta
//! matrices and slot banks advance once per eight completed hops.
use super::{Config, Kernels, Linear, Weights};
use std::collections::VecDeque;

const BANDS: usize = 32;
const LOCAL: usize = 8;
const SHARED: usize = BANDS * 4;
const HOPS: usize = 8;
const BLOCK: usize = 8;
const HEADS: usize = 6;
const MAX_D: usize = 32;
const RECENT: usize = 96;
const ARCHIVE: usize = 56;

pub(super) struct Memory {
    k: &'static Kernels,
    writer: Linear,
    short: Linear,
    alpha: Vec<f32>,
    first: bool,
    history: Vec<f32>,
    written: Vec<f32>,
    local: Vec<f32>,
    residual: Vec<f32>,
    presence: Presence,
}

impl Memory {
    pub(super) fn new(w: &mut Weights, c: Config, k: &'static Kernels) -> Result<Self, String> {
        Ok(Self {
            k,
            writer: Linear::new(w, "writer", c.width, LOCAL, true)?,
            short: Linear::new(w, "short", 2 * LOCAL, c.width, false)?,
            alpha: w.take("alpha", &[2])?,
            first: true,
            history: vec![0.; BANDS * 2 * LOCAL],
            written: vec![0.; BANDS * LOCAL],
            local: vec![0.; BANDS * 2 * LOCAL],
            residual: vec![0.; BANDS * c.width],
            presence: Presence::new(w, c)?,
        })
    }

    pub(super) fn reset(&mut self) {
        self.first = true;
        self.presence.reset();
    }

    pub(super) fn run(&mut self, h: &mut [f32], onset: &[f32]) {
        self.writer.run(self.k, h, &mut self.written);
        let mut shared = [0.; SHARED];
        for (band, u) in self
            .written
            .as_chunks_mut::<LOCAL>()
            .0
            .iter_mut()
            .enumerate()
        {
            for x in &mut *u {
                *x = x.tanh();
            }
            shared[4 * band..4 * band + 4].copy_from_slice(&u[..4]);
            let speed = 1. + 3. * onset[band].clamp(0., 1.);
            for (i, alpha) in self.alpha.iter().enumerate() {
                let offset = (2 * band + i) * LOCAL;
                let hist = &mut self.history[offset..offset + LOCAL];
                if self.first {
                    hist.copy_from_slice(u);
                }
                let rate = speed * alpha;
                for j in 0..LOCAL {
                    hist[j] += rate * (u[j] - hist[j]);
                    self.local[offset + j] = u[j] - hist[j];
                }
            }
        }
        self.first = false;
        self.short.run(self.k, &self.local, &mut self.residual);
        let read = self.presence.run(self.k, &shared);
        for (row, short) in h
            .chunks_exact_mut(read.len())
            .zip(self.residual.chunks_exact(read.len()))
        {
            for ((x, s), r) in row.iter_mut().zip(short).zip(read) {
                *x = (*x + s) + r;
            }
        }
    }
}

struct Presence {
    memory: Evidence,
    read_delta: Linear,
    read_slots: Linear,
    fast: Vec<f32>,
    recall: Vec<f32>,
}

impl Presence {
    fn new(w: &mut Weights, c: Config) -> Result<Self, String> {
        let memory = Evidence::new(w, c, false)?;
        let d = memory.d;
        Ok(Self {
            memory,
            read_delta: Linear::new(w, "presence.read.0", HEADS * d, c.width, false)?,
            read_slots: Linear::new(w, "presence.read.1", d, c.width, false)?,
            fast: vec![0.; c.width],
            recall: vec![0.; c.width],
        })
    }

    fn reset(&mut self) {
        self.memory.reset();
    }

    fn run(&mut self, k: &Kernels, shared: &[f32]) -> &[f32] {
        let [_, delta, slots] = self.memory.run(k, shared).paths;
        self.read_delta.run(k, delta, &mut self.fast);
        self.read_slots.run(k, slots, &mut self.recall);
        for (x, r) in self.fast.iter_mut().zip(&self.recall) {
            *x += r;
        }
        &self.fast
    }
}

pub(super) struct Readout<'a> {
    pub(super) input: &'a [f32],
    pub(super) closed_token: bool,
    // Ramped GRU (empty on R45), delta and slot features.
    pub(super) paths: [&'a [f32]; 3],
}

pub(super) struct Evidence {
    d: usize,
    compress: Option<Linear>,
    delta: Linear,
    kv: Linear,
    importance: Linear,
    query: Linear,
    agreement: Linear,
    sink: f32,
    gru: Option<Gru>,
    compressed: [f32; 32],

    // Eight token rows, with the pending hop sum in row 'count'.
    block: Vec<f32>,
    count: usize,
    pending: usize,
    matrix: Vec<f32>,
    slots: Slots,
    prev: Vec<f32>,
    target: Vec<f32>,

    projected: Vec<f32>,
    evidence: Vec<f32>,
}

impl Evidence {
    pub(super) fn new(w: &mut Weights, c: Config, recurrent: bool) -> Result<Self, String> {
        let (code, d) = if c.shared { (32, 16) } else { (SHARED, 32) };
        let g = if recurrent { 2 * d } else { 0 };
        let features = g + (HEADS + 1) * d;
        Ok(Self {
            d,
            compress: if c.shared {
                Some(Linear::new(w, "presence.compress", SHARED, code, true)?)
            } else {
                None
            },
            delta: Linear::new(w, "presence.delta", code, HEADS * (3 * d + 2), true)?,
            kv: Linear::new(w, "presence.kv", code, d, true)?,
            importance: Linear::new(w, "presence.importance", code, 1, true)?,
            query: Linear::new(w, "presence.query", code, d, true)?,
            agreement: Linear::new(w, "presence.agreement", code, d, true)?,
            sink: w.take("presence.sink", &[1])?[0],
            gru: if recurrent {
                Some(Gru::new(w, code, g)?)
            } else {
                None
            },
            compressed: [0.; 32],
            block: vec![0.; BLOCK * code],
            count: 0,
            pending: 0,
            matrix: vec![0.; HEADS * d * d],
            slots: Slots::new(),
            prev: vec![0.; features],
            target: vec![0.; features],
            projected: vec![0.; HEADS * (3 * d + 2)],
            evidence: vec![0.; features],
        })
    }

    pub(super) fn reset(&mut self) {
        self.count = 0;
        self.pending = 0;
        self.block.fill(0.);
        self.matrix.fill(0.);
        self.slots.recent.clear();
        self.slots.archive.clear();
        self.prev.fill(0.);
        self.target.fill(0.);
    }

    pub(super) fn run<'a>(&'a mut self, k: &Kernels, shared: &'a [f32]) -> Readout<'a> {
        let input = if let Some(compress) = &self.compress {
            compress.run(k, shared, &mut self.compressed);
            &self.compressed[..]
        } else {
            shared
        };
        let start = self.count * input.len();
        let token = &mut self.block[start..start + input.len()];
        for (sum, x) in token.iter_mut().zip(input) {
            *sum += x;
        }
        self.pending += 1;

        // The closing hop still reads the old target. A new target ramps
        // from 1/8 to 8/8 over the *following* eight hops.
        let t = self.pending as f32 / HOPS as f32;
        for ((out, a), b) in self.evidence.iter_mut().zip(&self.prev).zip(&self.target) {
            *out = if t < 0.5 {
                a + t * (b - a)
            } else {
                b - (1. - t) * (b - a)
            };
        }
        if self.pending == HOPS {
            for x in token {
                *x /= HOPS as f32;
            }
            self.update(k);
            self.pending = 0;
        }
        let (gru, rest) = self
            .evidence
            .split_at(self.evidence.len() - (HEADS + 1) * self.d);
        let (delta, slots) = rest.split_at(HEADS * self.d);
        Readout {
            closed_token: self.pending == 0,
            input: if self.compress.is_some() {
                &self.compressed
            } else {
                shared
            },
            paths: [gru, delta, slots],
        }
    }

    fn update(&mut self, k: &Kernels) {
        let d = self.d;
        let code = self.block.len() / BLOCK;
        let token = &self.block[self.count * code..(self.count + 1) * code];
        std::mem::swap(&mut self.prev, &mut self.target);
        let (state, rest) = self.target.split_at_mut(self.prev.len() - (HEADS + 1) * d);
        if let Some(gru) = &self.gru {
            state.copy_from_slice(&self.prev[..state.len()]);
            let end = self.count + 1;
            if end.is_multiple_of(4) {
                gru.update(k, &self.block[(end - 4) * code..end * code], state);
            }
        }
        let (fast, recall) = rest.split_at_mut(HEADS * d);
        self.delta.run(k, token, &mut self.projected);
        for ((head, matrix), out) in self
            .projected
            .chunks_exact_mut(3 * d + 2)
            .zip(self.matrix.chunks_exact_mut(d * d))
            .zip(fast.chunks_exact_mut(d))
        {
            delta_step(head, matrix, out);
        }

        let mut query = [0.; MAX_D];
        let mut agreement = [0.; MAX_D];
        self.query.run(k, token, &mut query[..d]);
        self.agreement.run(k, token, &mut agreement[..d]);
        let mut recent = [0.; MAX_D];
        self.kv.run(k, token, &mut recent[..d]);

        self.count += 1;
        let archive = if self.count == BLOCK {
            let mut scores = [0.; BLOCK];
            self.importance.run(k, &self.block, &mut scores);
            softmax(&mut scores);
            let mut mean = [0.; SHARED];
            for (row, weight) in self.block.chunks_exact(code).zip(scores) {
                add_scaled(&mut mean[..code], row, weight);
            }
            let mut archived = [0.; MAX_D];
            self.kv.run(k, &mean[..code], &mut archived[..d]);
            self.block.fill(0.);
            self.count = 0;
            Some(archived)
        } else {
            None
        };
        self.slots.update(
            recent,
            archive,
            &mut query[..d],
            &mut agreement[..d],
            self.sink,
            recall,
        );
    }
}

struct Gru {
    input: Linear,
    hidden: Linear,
}

impl Gru {
    fn new(w: &mut Weights, code: usize, g: usize) -> Result<Self, String> {
        Ok(Self {
            input: Linear::from_names(
                w,
                "presence.gru.weight_ih",
                "presence.gru.bias_ih",
                code,
                3 * g,
            )?,
            hidden: Linear::from_names(
                w,
                "presence.gru.weight_hh",
                "presence.gru.bias_hh",
                g,
                3 * g,
            )?,
        })
    }

    fn update(&self, k: &Kernels, quad: &[f32], state: &mut [f32]) {
        let mut mean = [0.; SHARED];
        let mean = &mut mean[..quad.len() / 4];
        for token in quad.chunks_exact(mean.len()) {
            add_scaled(mean, token, 0.25);
        }
        let mut input = [0.; 6 * MAX_D];
        let mut hidden = [0.; 6 * MAX_D];
        let n = 3 * state.len();
        self.input.run(k, mean, &mut input[..n]);
        self.hidden.run(k, state, &mut hidden[..n]);
        gru_step(state, &input[..n], &hidden[..n]);
    }
}

fn gru_step(state: &mut [f32], input: &[f32], hidden: &[f32]) {
    let g = state.len();
    for (i, x) in state.iter_mut().enumerate() {
        let reset = sigmoid(input[i] + hidden[i]);
        let update = sigmoid(input[g + i] + hidden[g + i]);
        let candidate = (input[2 * g + i] + reset * hidden[2 * g + i]).tanh();
        *x = candidate + update * (*x - candidate);
    }
}

pub(super) fn sigmoid(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}

pub(super) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn unit(x: &mut [f32]) {
    let norm = dot(x, x).sqrt().max(1e-5);
    for v in x {
        *v /= norm;
    }
}

fn add_scaled(out: &mut [f32], src: &[f32], scale: f32) {
    for (y, x) in out.iter_mut().zip(src) {
        *y += scale * x;
    }
}

pub(super) fn softmax(scores: &mut [f32]) {
    let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.;
    for score in &mut *scores {
        *score = (*score - max).exp();
        sum += *score;
    }
    for score in scores {
        *score /= sum;
    }
}

/// One head of the reference delta loop. Predict with the decayed row,
/// then apply the rank-one correction before reading with the query.
fn delta_step(head: &mut [f32], matrix: &mut [f32], out: &mut [f32]) {
    let d = out.len();
    let (key, rest) = head.split_at_mut(d);
    let (query, rest) = rest.split_at_mut(d);
    let (values, gates) = rest.split_at(d);
    unit(key);
    unit(query);
    let decay = 0.90 + 0.099 * sigmoid(gates[0]);
    let beta = sigmoid(gates[1]);
    for ((row, v), y) in matrix.chunks_exact_mut(d).zip(values).zip(out) {
        for x in &mut *row {
            *x *= decay;
        }
        let error = v.tanh() - dot(row, key);
        add_scaled(row, key, beta * error);
        *y = dot(row, query);
    }
}

type Value = [f32; MAX_D];

struct Slot {
    key: Value,
    value: Value,
}

struct Slots {
    recent: VecDeque<Slot>,
    archive: VecDeque<Slot>,
}

impl Slots {
    fn new() -> Self {
        Self {
            recent: VecDeque::with_capacity(RECENT),
            archive: VecDeque::with_capacity(ARCHIVE),
        }
    }

    fn push(bank: &mut VecDeque<Slot>, limit: usize, value: Value) {
        if bank.len() == limit {
            bank.pop_front();
        }
        let mut key = value;
        unit(&mut key);
        bank.push_back(Slot { key, value });
    }

    fn update(
        &mut self,
        recent: Value,
        archive: Option<Value>,
        query: &mut [f32],
        agreement: &mut [f32],
        sink: f32,
        out: &mut [f32],
    ) {
        // A slot closed now participates immediately, but the current
        // token's own key only becomes visible on the next update.
        if let Some(slot) = archive {
            Self::push(&mut self.archive, ARCHIVE, slot);
        }
        unit(query);
        let scale = (out.len() as f32).sqrt();
        let bank = self.recent.iter().chain(&self.archive);
        let n = self.recent.len() + self.archive.len();
        let mut scores = [0.; RECENT + ARCHIVE + 1];
        for (score, slot) in scores.iter_mut().zip(bank.clone()) {
            *score = dot(query, &slot.key) * scale;
        }
        scores[n] = sink;
        softmax(&mut scores[..=n]);
        out.fill(0.);
        for (slot, &weight) in bank.zip(&scores) {
            add_scaled(out, &slot.value, weight);
        }
        unit(agreement);
        let mut direction = [0.; MAX_D];
        let direction = &mut direction[..out.len()];
        direction.copy_from_slice(out);
        unit(direction);
        let gate = sigmoid(scale * dot(agreement, direction));
        for x in out {
            *x *= gate;
        }
        Self::push(&mut self.recent, RECENT, recent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gru_reset_gates_only_hidden_candidate_and_update_retains_state() {
        let mut state = [0.25, -0.5];
        let log3 = 3_f32.ln();
        gru_step(
            &mut state,
            &[log3, 0., 0., -log3, 1., 2.],
            &[0., 0., log3, 0., -1., -4.],
        );
        assert!((state[0] - (0.25 * 0.25_f32.tanh() + 0.75 * 0.25)).abs() < 1e-6);
        assert!((state[1] + 0.125).abs() < 1e-6);
    }

    #[test]
    fn delta_predicts_after_decay_and_reads_after_correction() {
        // Normalized key [0,1], query [3/5,4/5], values [+0.5,-0.5].
        let v = 0.5_f32.atanh();
        let mut head = [0., 2., 3., 4., v, -v, 0., 0.];
        let mut matrix = [1., 2., 3., 4.];
        let mut out = [0.; 2];
        delta_step(&mut head, &mut matrix, &mut out);
        let a = 0.9495;
        let expected = [a, a + 0.25, 3. * a, 2. * a - 0.25];
        for (x, y) in matrix.iter().zip(expected) {
            assert!((x - y).abs() < 1e-6);
        }
        for (x, row) in out.iter().zip(expected.as_chunks::<2>().0) {
            assert!((x - (0.6 * row[0] + 0.8 * row[1])).abs() < 1e-6);
        }
    }

    fn value(x: f32) -> Value {
        let mut v = [0.; MAX_D];
        v[0] = x;
        v
    }

    #[test]
    fn recall_sees_just_closed_archive_but_excludes_current_token() {
        let mut slots = Slots::new();
        let mut out = [0.];
        slots.update(value(2.), None, &mut [3.], &mut [4.], 1., &mut out);
        assert_eq!(out, [0.]);
        slots.update(
            value(99.),
            Some(value(4.)),
            &mut [3.],
            &mut [4.],
            1.,
            &mut out,
        );
        // Both normalized keys and the sink score 1. Values stay unnormalized.
        assert!((out[0] - 2. * sigmoid(1.)).abs() < 1e-6);
    }

    #[test]
    fn both_windows_evict_oldest_without_growing() {
        let mut slots = Slots::new();
        for (bank, limit) in [(&mut slots.recent, RECENT), (&mut slots.archive, ARCHIVE)] {
            let capacity = bank.capacity();
            for i in 0..limit + 3 {
                Slots::push(bank, limit, value(i as f32));
            }
            assert_eq!(bank.capacity(), capacity);
            assert_eq!(bank.len(), limit);
            assert_eq!(bank[0].value[0], 3.);
            assert_eq!(bank[limit - 1].value[0], (limit + 2) as f32);
        }
    }
}

//! R48 causal timeline. The slow read changes on the closing
//! hop of a token, whereas the evidence ramp starts on the next hop.
use super::{
    Config, Kernels, Linear, Weights,
    memory::{Evidence, sigmoid},
};

const BANDS: usize = 32;
const LOCAL: usize = 4;
const SHARED: usize = BANDS * LOCAL;
const SLOW: usize = 3 * SHARED;

struct History {
    first: bool,
    fast: [f32; 2 * SHARED],
    slow: [f32; SLOW],
}

impl History {
    fn new() -> Self {
        Self {
            first: true,
            fast: [0.; 2 * SHARED],
            slow: [0.; SLOW],
        }
    }

    fn update(
        &mut self,
        u: &[f32; SHARED],
        speed: &[f32; BANDS],
        onset: &[f32],
        alpha: &[f32],
        local: &mut [f32; 2 * SHARED],
    ) {
        // Fast features are band-major, slow features are tier-major.
        for (band, row) in u.as_chunks::<LOCAL>().0.iter().enumerate() {
            let boost = 1. + 3. * onset[band].clamp(0., 1.);
            let scale = 1. + (1.5 * sigmoid(speed[band]) - 0.5);
            for (tier, a) in alpha[..2].iter().enumerate() {
                let rate = a * boost * scale;
                let base = (2 * band + tier) * LOCAL;
                for (i, &x) in row.iter().enumerate() {
                    let state = &mut self.fast[base + i];
                    if self.first {
                        *state = x;
                    }
                    *state += rate * (x - *state);
                    local[base + i] = x - *state;
                }
            }
        }
        self.first = false;
        for (row, a) in self
            .slow
            .as_chunks_mut::<SHARED>()
            .0
            .iter_mut()
            .zip(&alpha[2..])
        {
            for (state, &x) in row.iter_mut().zip(u) {
                *state += a * (x - *state);
            }
        }
    }
}

struct Path {
    read: Linear,
    logits: Linear,
}

impl Path {
    fn new(w: &mut Weights, i: usize, input: usize, width: usize) -> Result<Self, String> {
        Ok(Self {
            read: Linear::new(w, &format!("presence.read.{i}"), input, width, false)?,
            logits: Linear::new(w, &format!("presence.logits.{i}"), input, 6, false)?,
        })
    }
}

pub(super) struct Timeline {
    k: &'static Kernels,
    writer: Linear,
    speed: Linear,
    alpha: Vec<f32>,
    short: Linear,
    read: Linear,
    history: History,
    held: Vec<f32>,
    residual: Vec<f32>,
    memory: Evidence,
    local: Linear,
    balance: Linear,
    slow: Linear,
    paths: [Path; 3],
    extra: Vec<f32>,
    scratch: Vec<f32>,
}

impl Timeline {
    pub(super) fn new(w: &mut Weights, c: Config, k: &'static Kernels) -> Result<Self, String> {
        let (code, d) = if c.shared { (32, 16) } else { (SHARED, 32) };
        let width = c.width;
        Ok(Self {
            k,
            writer: Linear::new(w, "writer", width, LOCAL, true)?,
            speed: Linear::new(w, "speed", width, 1, true)?,
            alpha: w.take("alpha", &[5])?,
            short: Linear::new(w, "short", 2 * LOCAL, width, false)?,
            read: Linear::new(w, "read", SLOW, width, false)?,
            history: History::new(),
            held: vec![0.; width],
            residual: vec![0.; BANDS * width],
            memory: Evidence::new(w, c, true)?,
            local: Linear::new(w, "presence.local", code, 6, true)?,
            balance: Linear::new(w, "presence.balance", BANDS, 6, false)?,
            slow: Linear::new(w, "presence.slow", SLOW, 6, false)?,
            paths: [
                Path::new(w, 0, 2 * d, width)?,
                Path::new(w, 1, 6 * d, width)?,
                Path::new(w, 2, d, width)?,
            ],
            extra: vec![0.; width],
            scratch: vec![0.; width],
        })
    }

    pub(super) fn reset(&mut self) {
        self.history = History::new();
        self.held.fill(0.);
        self.memory.reset();
    }

    pub(super) fn run(
        &mut self,
        h: &mut [f32],
        onset: &[f32],
        main: &[f32],
        presence: &mut [f32; 6],
    ) {
        let k = self.k;
        let mut u = [0.; SHARED];
        let mut speed = [0.; BANDS];
        let mut local = [0.; 2 * SHARED];
        self.writer.run(k, h, &mut u);
        for x in &mut u {
            *x = x.tanh();
        }
        self.speed.run(k, h, &mut speed);
        self.history
            .update(&u, &speed, onset, &self.alpha, &mut local);
        self.short.run(k, &local, &mut self.residual);
        let evidence = self.memory.run(k, &u);
        if evidence.closed_token {
            self.read.run(k, &self.history.slow, &mut self.held);
        }
        let stereo: [f32; BANDS] = std::array::from_fn(|b| main[19 * b + 18]);
        self.local.run(k, evidence.input, presence);
        let mut add_logits = |projection: &Linear, input: &[f32]| {
            let mut logits = [0.; 6];
            projection.run(k, input, &mut logits);
            for (x, y) in presence.iter_mut().zip(logits) {
                *x += y;
            }
        };
        add_logits(&self.balance, &stereo);
        add_logits(&self.slow, &self.history.slow);
        self.extra.fill(0.);
        for (path, z) in self.paths.iter().zip(evidence.paths) {
            add_logits(&path.logits, z);
            path.read.run(k, z, &mut self.scratch);
            for (x, y) in self.extra.iter_mut().zip(&self.scratch) {
                *x += y;
            }
        }
        let width = self.held.len();
        for (row, short) in h
            .chunks_exact_mut(width)
            .zip(self.residual.chunks_exact(width))
        {
            for i in 0..width {
                row[i] = row[i] + short[i] + self.held[i] + self.extra[i];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_history_primes_from_first_hop_and_slow_history_starts_at_zero() {
        let mut history = History::new();
        let mut u = [0.; SHARED];
        u[LOCAL + 2] = 1.;
        let mut onset = [0.; BANDS];
        onset[1] = 2.;
        let speed = [0.; BANDS]; // learned speed factor 1.25
        let alpha = [0.125, 0.0625, 0.5, 0.25, 0.125];
        let mut local = [0.; 2 * SHARED];
        history.update(&u, &speed, &onset, &alpha, &mut local);
        assert_eq!(local, [0.; 2 * SHARED]);
        assert_eq!(history.slow[LOCAL + 2], 0.5);
        assert_eq!(history.slow[SHARED + LOCAL + 2], 0.25);
        assert_eq!(history.slow[2 * SHARED + LOCAL + 2], 0.125);
        u.fill(0.);
        history.update(&u, &speed, &onset, &alpha, &mut local);
        assert_eq!(local[2 * LOCAL + 2], -0.375);
        assert_eq!(local[3 * LOCAL + 2], -0.6875);
        assert_eq!(history.slow[SHARED + LOCAL + 2], 0.1875);
    }
}

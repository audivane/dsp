//! Fixed-coefficient PCM dither and feedback loops, in output LSB units.
use audivane_protocol::DitherKind;

#[derive(Clone, Debug)]
struct Kiss {
    x: u32,
    y: u32,
    z: u32,
    c: u32,
}

impl Kiss {
    fn new(seed: u64, channel: usize) -> Self {
        let k = (seed as u32).wrapping_add(channel as u32);
        let (x, y, z, c) = if k == 0 {
            // The engine seed replaces a time-dependent seed. Folding its
            // upper word also makes the zero-index case deterministic.
            let t = (seed >> 32) as u32;
            (
                2390734783 ^ t,
                3082164705 ^ t,
                1257101940 ^ t,
                3546005401 ^ t,
            )
        } else {
            (
                k ^ 2485140220,
                k ^ 1538284562,
                k ^ 1817825840,
                k ^ 1451305570,
            )
        };
        Self {
            x,
            y,
            z,
            c: c % 698769069,
        }
    }

    fn next(&mut self) -> u32 {
        self.x = self.x.wrapping_mul(69069).wrapping_add(12345);
        self.y ^= self.y << 13;
        self.y ^= self.y >> 17;
        self.y ^= self.y << 5;
        let t = 698769069u64 * u64::from(self.z) + u64::from(self.c);
        self.z = t as u32;
        self.c = (t >> 32) as u32;
        self.x.wrapping_add(self.y).wrapping_add(self.z)
    }

    fn uniform(&mut self) -> f64 {
        f64::from(self.next()) * (1.0 / 4294967296.0)
    }

    fn tpdf(&mut self) -> f64 {
        // Convert both draws before addition: no integer wraparound.
        self.uniform() + self.uniform() - 1.0
    }

    fn gaussian(&mut self) -> f64 {
        loop {
            let a = self.uniform() * 2.0 - 1.0;
            let b = self.uniform() * 2.0 - 1.0;
            let s = a * a + b * b;
            if s == 0.0 || s >= 1.0 {
                continue;
            }
            let g = (a / 3.0) * (-2.0 * s.ln() / s).sqrt();
            if g.abs() <= 1.0 {
                return g;
            }
        }
    }
}

pub(super) fn headroom(kind: DitherKind) -> f64 {
    match kind {
        DitherKind::Feedback1 | DitherKind::Resonant5 | DitherKind::Resonant9 => 4.0,
        DitherKind::Feedback5 => 2.0,
        DitherKind::Integrator15 => 16.0,
        _ => 1.0,
    }
}

fn order(kind: DitherKind) -> usize {
    match kind {
        DitherKind::Resonant5 => 5,
        DitherKind::Resonant9 => 9,
        DitherKind::Integrator15 => 15,
        _ => 0,
    }
}

const GAINS: [f64; 15] = [
    1.0,
    1.0 / 2.0,
    1.0 / 6.0,
    1.0 / 24.0,
    1.0 / 120.0,
    1.0 / 720.0,
    1.0 / 5040.0,
    1.0 / 40320.0,
    1.0 / 362880.0,
    1.0 / 3628800.0,
    1.0 / 39916800.0,
    1.0 / 479001600.0,
    1.0 / 6227020800.0,
    1.0 / 87178291200.0,
    1.0 / 1307674368000.0,
];
const HP_B: [f64; 7] = [1.0, -6.0, 15.0, -20.0, 15.0, -6.0, 1.0];
const HP_A: [f64; 7] = [
    1.0,
    2.6863369274708733,
    3.502210408461253,
    2.6178638043550397,
    1.1676663366598323,
    0.2900643727181562,
    0.031151133266637432,
];

pub(super) struct Channel {
    rng: Kiss,
    feedback: Feedback,
    hp_x: [f64; 6],
    hp_y: [f64; 6],
}

/// Same state transition is used by the nonlinear quantizer and linear
/// impulse-response tests. All right-hand sides use the previous states.
#[derive(Default)]
struct Feedback {
    s: [f64; 15],
    w: [f64; 5],
}

impl Feedback {
    fn advance(&mut self, kind: DitherKind) -> f64 {
        match kind {
            DitherKind::Feedback1 => 0.9 * self.w[0],
            DitherKind::Feedback5 => self
                .w
                .iter()
                .zip([1.0, 0.5, 0.25, 0.125, 0.0625])
                .map(|(w, c)| w * c)
                .sum(),
            _ => {
                let k = order(kind);
                if k == 0 {
                    return 0.0;
                }
                let old = self.s;
                let mut g = if kind == DitherKind::Integrator15 {
                    2.0
                } else {
                    1.0
                };
                self.s[0] += g * self.w[0];
                for i in 1..k {
                    g = if kind == DitherKind::Resonant5 {
                        g * 0.5
                    } else {
                        GAINS[i]
                            * if kind == DitherKind::Integrator15 {
                                2.0
                            } else {
                                1.0
                            }
                    };
                    self.s[i] += g * old[i - 1];
                }
                match kind {
                    DitherKind::Resonant5 => {
                        self.s[1] -= old[2] / 16.0;
                        self.s[2] -= old[3] / 8.0;
                    }
                    DitherKind::Resonant9 => {
                        self.s[1] -= old[2] / 2.0;
                        self.s[3] -= old[4] / 16.0;
                    }
                    _ => {}
                }
                self.s[..k].iter().sum()
            }
        }
    }

    fn store(&mut self, w: f64) {
        self.w.copy_within(..4, 1);
        self.w[0] = w;
    }
}

impl Channel {
    pub(super) fn new(seed: u64, ch: usize) -> Self {
        Self {
            rng: Kiss::new(seed, ch),
            feedback: Feedback::default(),
            hp_x: [0.0; 6],
            hp_y: [0.0; 6],
        }
    }

    pub(super) fn clear_filter(&mut self) {
        self.feedback = Feedback::default();
        self.hp_x = [0.0; 6];
        self.hp_y = [0.0; 6];
    }

    fn noise(&mut self, kind: DitherKind) -> f64 {
        match kind {
            DitherKind::Rectangular => self.rng.uniform() * 2.0 - 1.0,
            DitherKind::Gaussian => self.rng.gaussian(),
            DitherKind::Feedback1 => self.rng.tpdf() * 0.5,
            DitherKind::HighpassTpdf => {
                let x = self.rng.tpdf();
                let mut y = HP_B[0] * x * 0.0016681683413070879;
                for i in 0..6 {
                    y += HP_B[i + 1] * 0.0016681683413070879 * self.hp_x[i];
                    y -= HP_A[i + 1] * self.hp_y[i];
                }
                self.hp_x.copy_within(..5, 1);
                self.hp_y.copy_within(..5, 1);
                self.hp_x[0] = x;
                self.hp_y[0] = y;
                y
            }
            _ => self.rng.tpdf(),
        }
    }

    pub(super) fn sample(&mut self, kind: DitherKind, v: f64) -> f64 {
        let d = self.noise(kind);
        let q = (v + d + self.feedback.advance(kind)).round_ties_even();
        self.feedback.store(v - q);
        q
    }
}

#[cfg(test)]
mod tests;

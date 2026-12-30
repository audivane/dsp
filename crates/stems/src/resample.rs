//! Rate conversion between the source and the model (worker side, `f64`).
//!
//! Both directions use a zero-phase windowed-sinc kernel evaluated at exact
//! rational positions: model frame `j` is source time `j · r / 44100`, and
//! source frame `n` is model time `n · 44100 / r`. Nothing is delayed by
//! the filters; they only need look-ahead ([`Down::lookahead`],
//! [`Up::lookahead`]), which the stage's delay budgets. So stems resampled
//! back to the source rate stay aligned with the source to the sample, with
//! no fractional offset to carry.
//!
//! The kernel is flat to 20 kHz and stops from 24.1 kHz at 80 dB (Kaiser,
//! cutoff 22.05 kHz), so neither aliases into nor images over the audible
//! band. At the model rate both directions are exact pass-throughs. 80 dB
//! is the shortest look-ahead (it counts in the stage's delay) that keeps
//! the resampling error far below the separation's own: it only reaches the
//! output through the delta of a processed stem (a neutral stem's delta is
//! zero, so neutral output stays the delayed source bit for bit), where a
//! round trip stays within about -70 dB.

const CUTOFF_HZ: f64 = 22_050.0;
const TRANSITION_HZ: f64 = 4_100.0;
const STOP_DB: f64 = 80.0;

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..200 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// A polyphase table: `phases × taps` weights for positions `i + p/phases`,
/// taps at `i - half + 1 ..= i + half`, each phase normalized to unit DC
/// gain.
struct Table {
    taps: usize,
    half: usize,
    w: Vec<f64>,
}

impl Table {
    /// The kernel at `rate` (Hz of the grid the taps sit on).
    fn new(rate: f64, phases: usize) -> Table {
        let beta = 0.1102 * (STOP_DB - 8.7);
        let dw = std::f64::consts::TAU * TRANSITION_HZ / rate;
        let n = ((STOP_DB - 8.0) / (2.285 * dw)).ceil() as usize;
        let half = n.div_ceil(2).max(2);
        let taps = 2 * half;
        let fc = CUTOFF_HZ / rate; // cycles per sample
        let i0b = bessel_i0(beta);
        let mut w = vec![0.0; phases * taps];
        for p in 0..phases {
            let f = p as f64 / phases as f64;
            let row = &mut w[p * taps..(p + 1) * taps];
            for (a, v) in row.iter_mut().enumerate() {
                // tap at n = i - half + 1 + a; t = position - n
                let t = f + half as f64 - 1.0 - a as f64;
                let x = t / half as f64;
                if x.abs() >= 1.0 {
                    *v = 0.0;
                    continue;
                }
                let win = bessel_i0(beta * (1.0 - x * x).sqrt()) / i0b;
                let arg = 2.0 * fc * t;
                let sinc = if arg == 0.0 {
                    1.0
                } else {
                    (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg)
                };
                *v = 2.0 * fc * sinc * win;
            }
            let s: f64 = row.iter().sum();
            for v in row.iter_mut() {
                *v /= s;
            }
        }
        Table { taps, half, w }
    }
}

/// A stream of `channels`-wide frames resampled by the exact ratio
/// `num/den` of output positions per input frame: output `j` is input
/// position `j · den / num`.
pub struct Resampler {
    channels: usize,
    num: u64,
    den: u64,
    table: Option<Table>,
    /// Input frames held, from absolute input frame `base`.
    buf: Vec<f64>,
    base: u64,
    /// Input frames received.
    received: u64,
    /// Next output frame.
    next: u64,
}

impl Resampler {
    /// From `from` Hz to `to` Hz (`channels` per frame). The kernel sits on
    /// the input grid with its cutoff at 22.05 kHz either way.
    pub fn new(from: u32, to: u32, channels: usize) -> Resampler {
        let g = gcd(u64::from(from), u64::from(to));
        let (num, den) = (u64::from(to) / g, u64::from(from) / g);
        let table = (num != den).then(|| Table::new(f64::from(from), num as usize));
        Resampler {
            channels,
            num,
            den,
            table,
            buf: Vec::new(),
            base: 0,
            received: 0,
            next: 0,
        }
    }

    /// Input frames past an output's position it needs (the look-ahead).
    pub fn lookahead(&self) -> usize {
        self.table.as_ref().map_or(0, |t| t.half)
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.base = 0;
        self.received = 0;
        self.next = 0;
    }

    /// Feed `input` (`[frame][channel]`) and append every output frame it
    /// completes to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        let n = input.len() / ch;
        let Some(t) = &self.table else {
            out.extend_from_slice(&input[..n * ch]);
            self.received += n as u64;
            self.next += n as u64;
            return;
        };
        // At most this many new output positions can become ready. Grow
        // once per input block rather than at individual frame boundaries.
        out.reserve((n as u64 * self.num).div_ceil(self.den) as usize * ch);
        if self.received == 0 && self.buf.is_empty() {
            // History before the stream is silence.
            self.buf.resize((t.half - 1) * ch, 0.0);
            self.base = 0u64.wrapping_sub((t.half - 1) as u64);
        }
        self.buf
            .extend(input[..n * ch].iter().map(|&v| f64::from(v)));
        self.received += n as u64;
        loop {
            let pos = self.next * self.den;
            let i = pos / self.num;
            let phase = (pos % self.num) as usize;
            // Needs input up to i + half.
            if i + t.half as u64 >= self.received {
                break;
            }
            let first = i.wrapping_sub(t.half as u64 - 1);
            let off = first.wrapping_sub(self.base) as usize;
            let row = &t.w[phase * t.taps..(phase + 1) * t.taps];
            let samples = &self.buf[off * ch..(off + t.taps) * ch];
            match ch {
                8 => filter_frame::<8>(samples, row, out),
                12 => filter_frame::<12>(samples, row, out),
                _ => {
                    for c in 0..ch {
                        let mut acc = 0.0;
                        for (a, w) in row.iter().enumerate() {
                            acc += w * samples[a * ch + c];
                        }
                        out.push(acc as f32);
                    }
                }
            }
            self.next += 1;
        }
        // Drop input no later output needs.
        let pos = self.next * self.den;
        let first_needed = (pos / self.num).wrapping_sub(t.half as u64 - 1);
        let drop = first_needed.wrapping_sub(self.base) as usize;
        let drop = drop.min(self.buf.len() / ch);
        if drop > 4096 {
            self.buf.drain(..drop * ch);
            self.base = self.base.wrapping_add(drop as u64);
        }
    }
}

/// Vectorize across stems while retaining the scalar tap order in each lane.
#[inline]
fn filter_frame<const C: usize>(samples: &[f64], row: &[f64], out: &mut Vec<f32>) {
    let mut acc = [0.0; C];
    for (&w, frame) in row.iter().zip(samples.as_chunks::<C>().0) {
        for c in 0..C {
            acc[c] += w * frame[c];
        }
    }
    out.extend_from_slice(&acc.map(|v| v as f32));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::MODEL_RATE;

    #[test]
    fn interleaved_matches_separate_stereo_streams_bitwise() {
        let mut seed = 17u32;
        for stems in [4, 6] {
            let width = stems * 2;
            for rate in [44_100, 48_000, 96_000] {
                let mut up = Resampler::new(MODEL_RATE, rate, width);
                for _ in 0..2 {
                    // Compare a reused stream with fresh stereo resamplers,
                    // including the first output and the history drain at 4096.
                    up.reset();
                    let mut stereo: Vec<_> = (0..stems)
                        .map(|_| Resampler::new(MODEL_RATE, rate, 2))
                        .collect();
                    assert_eq!(up.lookahead(), stereo[0].lookahead());
                    for frames in [1, 7, 19, 2, 33, 127, 65, 512, 3371, 3, 95] {
                        let input: Vec<_> = (0..frames * width)
                            .map(|_| {
                                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                                seed as i32 as f32 / 2_147_483_648.0
                            })
                            .collect();
                        let mut actual = vec![-0.0];
                        up.process(&input, &mut actual);
                        assert_eq!(actual[0].to_bits(), (-0.0f32).to_bits());
                        for (s, old) in stereo.iter_mut().enumerate() {
                            let pairs: Vec<_> = input
                                .chunks_exact(width)
                                .flat_map(|f| [f[2 * s], f[2 * s + 1]])
                                .collect();
                            let mut expected = Vec::new();
                            old.process(&pairs, &mut expected);
                            assert_eq!(actual.len(), 1 + expected.len() * stems);
                            for (frame, pair) in actual[1..]
                                .chunks_exact(width)
                                .zip(expected.as_chunks::<2>().0.iter())
                            {
                                for c in 0..2 {
                                    assert_eq!(
                                        frame[2 * s + c].to_bits(),
                                        pair[c].to_bits(),
                                        "{rate} Hz, stem {s}, channel {c}, block {frames}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

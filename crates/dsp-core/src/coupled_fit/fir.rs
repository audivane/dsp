//! Causal filtering with no additional block delay. The partitioned convolver
//! starts at tap BLOCK. Its own BLOCK frames of latency put that tap exactly
//! where it belongs, including for single-frame callbacks.

use crate::Stage;
use crate::convolution::conv::Convolver;
use crate::math::dot::{Dot1, Dot2, Kernels};

pub(super) const BLOCK: usize = 64;
pub(super) type Stereo = [[f64; BLOCK]; 2];

#[derive(Clone, Copy)]
enum DirectKind {
    Shared { len: usize, dot2: Dot2 },
    Stereo { len: [usize; 2], dot1: Dot1 },
}

struct DirectHead {
    taps: Stereo,
    history: [[f64; 2 * BLOCK]; 2],
    pos: usize,
    kind: DirectKind,
}

pub(super) struct Fir {
    direct: Option<Box<DirectHead>>,
    tail: Option<Convolver>,
}

fn active_len(taps: &[f64; BLOCK]) -> usize {
    // Round up to a multiple of 16 so every dot kernel keeps its exact
    // 16-wide SIMD / 8-wide portable accumulation order with no scalar tail.
    taps.iter()
        .rposition(|&x| x != 0.0)
        .map_or(0, |last| (last + 1).next_multiple_of(16))
}

impl Fir {
    // Either a shared mono IR or one IR per channel.
    pub(super) fn new(irs: &[Vec<f64>]) -> Self {
        let mut taps = [[0.0; BLOCK]; 2];
        for (ch, row) in taps.iter_mut().enumerate() {
            let ir = &irs[ch % irs.len()];
            let n = ir.len().min(BLOCK);
            row[..n].copy_from_slice(&ir[..n]);
        }
        let len = [active_len(&taps[0]), active_len(&taps[1])];
        let direct = (len != [0, 0]).then(|| {
            let kernels = Kernels::detect();
            let kind = if taps[0]
                .iter()
                .zip(&taps[1])
                .all(|(a, b)| a.to_bits() == b.to_bits())
            {
                DirectKind::Shared {
                    len: len[0],
                    dot2: kernels.dot2,
                }
            } else {
                DirectKind::Stereo {
                    len,
                    dot1: kernels.dot1,
                }
            };
            Box::new(DirectHead {
                taps,
                history: [[0.0; 2 * BLOCK]; 2],
                pos: 0,
                kind,
            })
        });
        let tail = irs
            .iter()
            .any(|h| h.get(BLOCK..).is_some_and(|t| t.iter().any(|&x| x != 0.0)))
            .then(|| {
                let tails: Vec<_> = irs
                    .iter()
                    .map(|h| h.get(BLOCK..).unwrap_or(&[0.0]).to_vec())
                    .collect();
                Convolver::with_base_block(&tails, 2, BLOCK, BLOCK)
            });
        Self { direct, tail }
    }

    pub(super) fn filter(&mut self, samples: &mut Stereo, n: usize) {
        let Some(head) = &mut self.direct else {
            if let Some(tail) = &mut self.tail {
                let [left, right] = samples;
                tail.process(&mut [&mut left[..n], &mut right[..n]]);
            } else {
                samples[0][..n].fill(0.0);
                samples[1][..n].fill(0.0);
            }
            return;
        };

        let mut direct = [[0.0; BLOCK]; 2];
        match head.kind {
            DirectKind::Shared { len, dot2 } => {
                let [left_hist, right_hist] = &mut head.history;
                let [direct_l, direct_r] = &mut direct;
                let taps = &head.taps[0][..len];
                let mut pos = head.pos;
                for (((&l, &r), yl), yr) in samples[0][..n]
                    .iter()
                    .zip(&samples[1][..n])
                    .zip(&mut direct_l[..n])
                    .zip(&mut direct_r[..n])
                {
                    pos = pos.wrapping_sub(1) & (BLOCK - 1);
                    left_hist[pos] = l;
                    left_hist[pos + BLOCK] = l;
                    right_hist[pos] = r;
                    right_hist[pos + BLOCK] = r;
                    (*yl, *yr) = dot2(
                        taps,
                        &left_hist[pos..pos + len],
                        &right_hist[pos..pos + len],
                    );
                }
                head.pos = pos;
            }
            DirectKind::Stereo { len, dot1 } => {
                for ch in 0..2 {
                    let m = len[ch];
                    if m == 0 {
                        continue;
                    }
                    let history = &mut head.history[ch];
                    let taps = &head.taps[ch][..m];
                    let mut pos = head.pos;
                    for (&x, y) in samples[ch][..n].iter().zip(&mut direct[ch][..n]) {
                        pos = pos.wrapping_sub(1) & (BLOCK - 1);
                        history[pos] = x;
                        history[pos + BLOCK] = x;
                        *y = dot1(taps, &history[pos..pos + m]);
                    }
                }
                head.pos = head.pos.wrapping_sub(n) & (BLOCK - 1);
            }
        }
        if let Some(tail) = &mut self.tail {
            let [left, right] = samples;
            tail.process(&mut [&mut left[..n], &mut right[..n]]);
            for (row, src) in samples.iter_mut().zip(direct) {
                for (y, x) in row[..n].iter_mut().zip(src) {
                    *y += x;
                }
            }
        } else {
            *samples = direct;
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(direct) = &mut self.direct {
            direct.history.fill([0.0; 2 * BLOCK]);
            direct.pos = 0;
        }
        if let Some(tail) = &mut self.tail {
            tail.reset();
        }
    }
}

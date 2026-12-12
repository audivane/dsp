//! Offline arbitrary-ratio resampling (used for impulse responses), not real
//! time: the same filter at a new rate, an impulse response rescaled to keep
//! its DC gain.

use crate::math::window::bessel_i0;
use std::f64::consts::PI;

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn design_polyphase_row(
    alpha: f64,
    half_width: usize,
    beta: f64,
    i0_beta: f64,
    fc: f64,
    out: &mut [f64],
) {
    let hw_f = half_width as f64;
    let hw_i = half_width as isize;
    let mut sum = 0.0;
    for (j, slot) in out.iter_mut().enumerate() {
        let d = (j as isize - hw_i + 1) as f64;
        let u = d - alpha;
        let norm = u / hw_f;
        let arg = (1.0 - norm * norm).max(0.0).sqrt();
        let w = bessel_i0(beta * arg) / i0_beta;
        let sinc_val = if u == 0.0 {
            1.0
        } else {
            let s_arg = PI * fc * u;
            s_arg.sin() / s_arg
        };
        let val = w * fc * sinc_val;
        *slot = val;
        sum += val;
    }
    if sum.abs() > 0.0 {
        let inv = 1.0 / sum;
        for slot in out.iter_mut() {
            *slot *= inv;
        }
    }
}

/// An impulse response designed at `from_hz`, for use at `to_hz`: the
/// same filter (frequency response, DC gain), not the same sample values.
/// [`resample_offline`] keeps a signal's amplitude, so the taps' sum (the
/// DC gain) grows by `to / from` (+6.02 dB at 2x); the taps are scaled
/// back by `from / to`. Not real-time.
pub fn resample_ir(h: &[f64], from_hz: u32, to_hz: u32) -> Vec<f64> {
    let mut out = resample_offline(h, from_hz, to_hz);
    if from_hz != to_hz {
        let k = f64::from(from_hz) / f64::from(to_hz);
        for x in &mut out {
            *x *= k;
        }
    }
    out
}

/// L1 error from dropping `cut` native taps, at the target rate and
/// time-aligned to the cropped IR. Align the native reference's cut to a
/// target sample so both sides use the same interpolation phases. Beyond
/// the cut only the discarded taps can contribute to the difference.
pub fn ir_lead_error(h: &[f64], cut: usize, from_hz: u32, to_hz: u32) -> f64 {
    if cut == 0 {
        return 0.0;
    }
    if from_hz == to_hz {
        return h[..cut].iter().map(|x| x.abs()).sum();
    }
    let gcd = gcd_u32(from_hz, to_hz);
    let native_grid = (from_hz / gcd) as usize;
    let steps = cut.div_ceil(native_grid);
    let start = steps * native_grid;
    let at = steps * (to_hz / gcd) as usize;
    let width = ir_half_width(from_hz, to_hz);
    let mut reference = vec![0.0; start + width + native_grid];
    reference[start - cut..start].copy_from_slice(&h[..cut]);
    let discard = resample_ir(&reference, from_hz, to_hz);
    let after = (h.len() - cut).min(width);
    reference[start..start + after].copy_from_slice(&h[cut..cut + after]);
    let before = resample_ir(&reference[..start + after], from_hz, to_hz);
    before[..at]
        .iter()
        .chain(&discard[at..])
        .map(|x| x.abs())
        .sum()
}

fn ir_half_width(from_hz: u32, to_hz: u32) -> usize {
    let r_min = (f64::from(to_hz) / f64::from(from_hz)).min(1.0);
    ((128.0 / r_min).ceil() as usize).clamp(128, 16_384)
}

/// Offline high-quality resampling of a signal between arbitrary rates
/// (its amplitude kept; an impulse response takes [`resample_ir`]).
/// Output length is `round(x.len() * to / from)`. Not real-time.
pub fn resample_offline(x: &[f64], from_hz: u32, to_hz: u32) -> Vec<f64> {
    assert!(from_hz > 0 && to_hz > 0, "sample rates must be > 0");
    if x.is_empty() {
        return Vec::new();
    }
    if from_hz == to_hz {
        return x.to_vec();
    }

    let out_len =
        ((x.len() as u128 * to_hz as u128 + (from_hz as u128) / 2) / from_hz as u128) as usize;
    if out_len == 0 {
        return Vec::new();
    }

    let g = gcd_u32(from_hz, to_hz);
    let l = (to_hz / g) as usize;
    let m = (from_hz / g) as usize;

    let ratio = (l as f64) / (m as f64);
    let r_min = ratio.min(1.0);
    // beta = 13.5 gives ~137 dB stopband attenuation (well above >= 120 dB).
    let beta = 13.5_f64;
    let i0_beta = bessel_i0(beta);
    let cutoff_frac = 0.95_f64;
    let fc = cutoff_frac * r_min;
    let half_width = ir_half_width(from_hz, to_hz);
    let k_taps = 2 * half_width;
    let x_len = x.len() as isize;
    let hw_i = half_width as isize;

    let mut y = vec![0.0; out_len];

    if l <= 4096 {
        let mut taps = vec![0.0; l * k_taps];
        for p in 0..l {
            let alpha = (p as f64) / (l as f64);
            design_polyphase_row(
                alpha,
                half_width,
                beta,
                i0_beta,
                fc,
                &mut taps[p * k_taps..(p + 1) * k_taps],
            );
        }

        let l_u128 = l as u128;
        let m_u128 = m as u128;
        for (out_idx, out_sample) in y.iter_mut().enumerate() {
            let num = (out_idx as u128) * m_u128;
            let n0 = (num / l_u128) as isize;
            let p = (num % l_u128) as usize;
            let w_slice = &taps[p * k_taps..(p + 1) * k_taps];

            let first_in = n0 - hw_i + 1;
            let last_in_excl = first_in + k_taps as isize;

            if first_in >= 0 && last_in_excl <= x_len {
                let x_slice = &x[first_in as usize..last_in_excl as usize];
                let mut acc = 0.0;
                for i in 0..k_taps {
                    acc += x_slice[i] * w_slice[i];
                }
                *out_sample = acc;
            } else {
                let j_start = if first_in < 0 {
                    (-first_in) as usize
                } else {
                    0
                };
                let j_end = if last_in_excl > x_len {
                    (x_len - first_in).max(0) as usize
                } else {
                    k_taps
                };
                let mut acc = 0.0;
                for j in j_start..j_end {
                    acc += x[(first_in + j as isize) as usize] * w_slice[j];
                }
                *out_sample = acc;
            }
        }
    } else {
        // Fallback for non-standard coprime rates with very large L:
        // build a 4096-segment interpolated polyphase table.
        const GRID: usize = 4096;
        let mut taps = vec![0.0; (GRID + 1) * k_taps];
        for p in 0..=GRID {
            let alpha = (p as f64) / (GRID as f64);
            design_polyphase_row(
                alpha,
                half_width,
                beta,
                i0_beta,
                fc,
                &mut taps[p * k_taps..(p + 1) * k_taps],
            );
        }

        let l_f = l as f64;
        let l_u128 = l as u128;
        let m_u128 = m as u128;
        for (out_idx, out_sample) in y.iter_mut().enumerate() {
            let num = (out_idx as u128) * m_u128;
            let n0 = (num / l_u128) as isize;
            let rem = (num % l_u128) as f64;
            let pos = (rem / l_f) * (GRID as f64);
            let idx0 = (pos as usize).min(GRID - 1);
            let frac = pos - (idx0 as f64);
            let w0 = &taps[idx0 * k_taps..(idx0 + 1) * k_taps];
            let w1 = &taps[(idx0 + 1) * k_taps..(idx0 + 2) * k_taps];

            let first_in = n0 - hw_i + 1;
            let last_in_excl = first_in + k_taps as isize;
            let j_start = if first_in < 0 {
                (-first_in) as usize
            } else {
                0
            };
            let j_end = if last_in_excl > x_len {
                (x_len - first_in).max(0) as usize
            } else {
                k_taps
            };

            let mut acc = 0.0;
            for j in j_start..j_end {
                let w = w0[j] + frac * (w1[j] - w0[j]);
                acc += x[(first_in + j as isize) as usize] * w;
            }
            *out_sample = acc;
        }
    }

    y
}

#[cfg(test)]
mod lead_tests {
    use super::*;

    #[test]
    fn local_lead_bound_covers_the_full_aligned_resampling_error() {
        let mut ir = vec![0.0; 512];
        ir[31] = 0.00001;
        ir[123] = 0.00002;
        ir[136] = 0.2;
        ir[373] = 1.0;
        let cut = 125_usize;
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let gcd = gcd_u32(48_000, rate);
            let native_step = (48_000 / gcd) as usize;
            let grid = cut.div_ceil(native_step);
            let start = grid * native_step;
            let delay = grid * (rate / gcd) as usize;
            let padded = [vec![0.0; start - cut], ir.clone()].concat();
            let reference = resample_ir(&padded, 48_000, rate);
            let cropped = resample_ir(&ir[cut..], 48_000, rate);
            let actual_l1: f64 = reference
                .iter()
                .enumerate()
                .map(|(i, x)| {
                    (x - i
                        .checked_sub(delay)
                        .and_then(|j| cropped.get(j))
                        .copied()
                        .unwrap_or(0.0))
                    .abs()
                })
                .sum();
            let bound = ir_lead_error(&ir, cut, 48_000, rate);
            assert!(
                (bound - actual_l1).abs() < 1e-12,
                "{rate}: {bound}, {actual_l1}"
            );
        }
    }
}

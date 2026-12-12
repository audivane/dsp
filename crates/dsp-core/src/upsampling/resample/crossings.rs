//! The earliest frequency where the measured response falls below each
//! requested level: adaptive bracketing on the FFT grid, direct evaluation
//! of the candidate intervals and batched bisection.

use audivane_protocol::ipc::ResponseCrossing;

use super::dft::DirectDft;

/// Crossings are reported down to this far above the stopband level; the
/// last few dB before it are where the transition meets the first nulls.
pub(super) const CROSSING_STOPBAND_MARGIN_DB: f64 = 3.0;

/// Find the earliest crossing for each requested dB level (assumed descending
/// in dB) using adaptive bracketing on the FFT grid (`mag` + `phase_flip` with
/// bin spacing `bin_hz`), bounded iterative subdivision of candidate intervals
/// via direct DFT evaluation, and batched bisection.
pub(super) fn find_earliest_crossings(
    h: &DirectDft<'_>,
    rate: f64,
    gain: f64,
    mag: &[f64],
    phase_flip: &[u64],
    bin_hz: f64,
    levels: &[f64],
) -> Vec<ResponseCrossing> {
    const N_SUB: usize = 16;
    const INTERIOR: usize = N_SUB - 1;
    const BATCH_INTERVALS: usize = 32;

    let max_bin = mag.len().saturating_sub(1);
    if max_bin == 0 || levels.is_empty() {
        return Vec::new();
    }

    let is_phase_flip = |k: usize| -> bool { (phase_flip[k >> 6] >> (k & 63)) & 1 != 0 };

    // Because `levels` are strictly descending, each crossing frequency is >=
    // the previous crossing frequency; advancing `scan_start_bin` skips the
    // already-cleared passband/transition for all deeper levels.
    let mut scan_start_bin = 0usize;
    let mut scan_start_hz = 0.0_f64;
    let mut brackets: Vec<(f64, f64, f64)> = Vec::with_capacity(levels.len());

    for &level in levels {
        let threshold = crate::math::db::db_to_lin(level);
        let threshold_raw = threshold * gain;
        let first_search = scan_start_bin.max(1);
        let k_first_opt = (first_search..=max_bin).find(|&k| mag[k] <= threshold);
        let scan_end = k_first_opt.unwrap_or(max_bin);

        let mut candidates: Vec<usize> = Vec::new();
        for k in scan_start_bin..scan_end {
            let is_direct_bracket = k_first_opt.is_some_and(|kf| k + 1 == kf);
            if is_direct_bracket {
                candidates.push(k);
                continue;
            }
            let y0 = if k == 0 { mag[1] } else { mag[k - 1] };
            let y1 = mag[k];
            let y2 = mag[k + 1];
            let y3 = if k + 2 <= max_bin {
                mag[k + 2]
            } else {
                mag[max_bin - 1]
            };
            let y_min = y1.min(y2);
            let valley = y0 > y1 || y3 > y2;
            let is_candidate = if threshold >= 0.5 {
                let curv = (y0 - 2.0 * y1 + y2).max(y1 - 2.0 * y2 + y3).max(0.0);
                curv > 0.0 && y_min - 2.0 * curv <= threshold
            } else {
                is_phase_flip(k)
                    || (k - scan_start_bin < 32 && y_min <= threshold * 1024.0)
                    || (valley && y_min <= threshold * 64.0)
                    || y_min <= threshold * 16.0
            };
            if is_candidate {
                candidates.push(k);
            }
        }

        let mut found: Option<(f64, f64)> = None;
        'batches: for chunk in candidates.chunks(BATCH_INTERVALS) {
            let mut batch_freqs = Vec::with_capacity(chunk.len() * INTERIOR);
            for &k in chunk {
                let f_lo = (k as f64 * bin_hz).max(scan_start_hz);
                let f_hi = ((k + 1) as f64 * bin_hz).max(f_lo);
                let sub_step = (f_hi - f_lo) / N_SUB as f64;
                for j in 1..N_SUB {
                    batch_freqs.push(f_lo + sub_step * j as f64);
                }
            }
            let batch_mags = h.magnitudes(rate, &batch_freqs);

            // Track candidate sub-intervals from this batch in case a very
            // narrow null (< bin_hz / 16 wide) falls between sub-samples.
            let mut narrow_dips: Vec<(f64, f64, f64, f64)> = Vec::new();

            for (idx, &k) in chunk.iter().enumerate() {
                let f_lo_full = k as f64 * bin_hz;
                let f_lo = f_lo_full.max(scan_start_hz);
                let f_hi = ((k + 1) as f64 * bin_hz).max(f_lo);
                let sub_step = (f_hi - f_lo) / N_SUB as f64;
                let slice = &batch_mags[idx * INTERIOR..(idx + 1) * INTERIOR];

                let mut vals = [0.0_f64; N_SUB + 1];
                vals[0] = if f_lo == f_lo_full {
                    mag[k] * gain
                } else {
                    h.magnitudes(rate, &[f_lo])[0]
                };
                vals[1..N_SUB].copy_from_slice(slice);
                vals[N_SUB] = mag[k + 1] * gain;

                if vals[0] <= threshold_raw {
                    found = Some((f_lo, f_lo));
                    break 'batches;
                }
                for j in 0..N_SUB {
                    let fa = f_lo + sub_step * j as f64;
                    let fb = if j + 1 == N_SUB {
                        f_hi
                    } else {
                        f_lo + sub_step * (j + 1) as f64
                    };
                    if vals[j + 1] <= threshold_raw {
                        found = Some((fa, fb));
                        break 'batches;
                    }
                    if sub_step > 1.0e-5 {
                        let a = vals[j];
                        let b = vals[j + 1];
                        let prev_m = if j > 0 { vals[j - 1] } else { a };
                        let next_m = if j + 2 <= N_SUB { vals[j + 2] } else { b };
                        // At a local minimum inside `(fa, fb)` (excluding
                        // strictly interior monotone segments), check whether an
                        // intervening dip could drop below `threshold_raw`.
                        let strict_mono = (j > 0 && j + 2 <= N_SUB)
                            && ((prev_m > a && a > b && b > next_m)
                                || (prev_m < a && a < b && b < next_m));
                        if !strict_mono {
                            let curv = (prev_m - 2.0 * a + b).max(a - 2.0 * b + next_m).max(0.0);
                            let may_dip = if threshold >= 0.5 {
                                curv > 0.0 && a.min(b) - 2.0 * curv <= threshold_raw
                            } else {
                                a.min(b) <= threshold_raw * 32.0
                                    || (j == 0 && k_first_opt.is_some_and(|kf| k + 1 == kf))
                            };
                            if may_dip {
                                narrow_dips.push((fa, fb, a, b));
                            }
                        }
                    }
                }
                // Check narrow dips discovered inside this chunk before moving
                // to later chunks, so the earliest crossing wins.
                if !narrow_dips.is_empty() {
                    if let Some(bracket) = refine_narrow_dips(h, rate, threshold_raw, &narrow_dips)
                    {
                        found = Some(bracket);
                        break 'batches;
                    }
                    narrow_dips.clear();
                }
            }
        }

        let bracket = if let Some((lo, hi)) = found {
            (lo, hi)
        } else if let Some(kf) = k_first_opt {
            (
                ((kf - 1) as f64 * bin_hz).max(scan_start_hz),
                kf as f64 * bin_hz,
            )
        } else {
            continue;
        };

        // Refine this bracket via batched 16-way search so the next deeper
        // level starts tightly at the true earliest crossing.
        let mut lo = bracket.0;
        let mut hi = bracket.1;
        for _ in 0..8 {
            if hi - lo <= 1.0e-5 {
                break;
            }
            let step = (hi - lo) / N_SUB as f64;
            let freqs: Vec<f64> = (1..N_SUB).map(|j| lo + step * j as f64).collect();
            let vals = h.magnitudes(rate, &freqs);
            if let Some(j) = vals.iter().position(|&v| v <= threshold_raw) {
                lo += step * j as f64;
                hi = lo + step;
            } else {
                lo = hi - step;
            }
        }
        let crossing_hz = 0.5 * (lo + hi);
        scan_start_hz = lo;
        scan_start_bin = (lo / bin_hz).floor() as usize;
        brackets.push((level, crossing_hz, hi));
    }

    brackets
        .into_iter()
        .map(|(level_db, freq_hz, _)| ResponseCrossing { level_db, freq_hz })
        .collect()
}

/// Iteratively narrow a small set of sub-intervals `(fa, fb, ma, mb)` in
/// left-to-right order to catch ultra-narrow nulls without recursive blowup.
fn refine_narrow_dips(
    h: &DirectDft<'_>,
    rate: f64,
    threshold_raw: f64,
    initial: &[(f64, f64, f64, f64)],
) -> Option<(f64, f64)> {
    const N_SUB: usize = 8;
    const INTERIOR: usize = N_SUB - 1;
    const MAX_ACTIVE: usize = 16;
    const MAX_ROUNDS: usize = 4;

    let mut active: Vec<(f64, f64, f64, f64)> = initial.iter().copied().take(MAX_ACTIVE).collect();
    for _round in 0..MAX_ROUNDS {
        if active.is_empty() {
            return None;
        }
        let mut freqs = Vec::with_capacity(active.len() * INTERIOR);
        for &(fa, fb, _, _) in &active {
            let step = (fb - fa) / N_SUB as f64;
            for j in 1..N_SUB {
                freqs.push(fa + step * j as f64);
            }
        }
        let mags = h.magnitudes(rate, &freqs);
        let mut next_active = Vec::new();
        for (idx, &(fa, fb, ma, mb)) in active.iter().enumerate() {
            let step = (fb - fa) / N_SUB as f64;
            let slice = &mags[idx * INTERIOR..(idx + 1) * INTERIOR];
            let mut vals = [0.0_f64; N_SUB + 1];
            vals[0] = ma;
            vals[1..N_SUB].copy_from_slice(slice);
            vals[N_SUB] = mb;

            for j in 0..N_SUB {
                let sub_a = fa + step * j as f64;
                let sub_b = if j + 1 == N_SUB {
                    fb
                } else {
                    fa + step * (j + 1) as f64
                };
                if vals[j + 1] <= threshold_raw {
                    return Some((sub_a, sub_b));
                }
                if step > 1.0e-5 && next_active.len() < MAX_ACTIVE {
                    let prev_m = if j > 0 { vals[j - 1] } else { vals[j] };
                    let a = vals[j];
                    let b = vals[j + 1];
                    let next_m = if j + 2 <= N_SUB {
                        vals[j + 2]
                    } else {
                        vals[j + 1]
                    };
                    let strict_mono = (j > 0 && j + 2 <= N_SUB)
                        && ((prev_m > a && a > b && b > next_m)
                            || (prev_m < a && a < b && b < next_m));
                    if !strict_mono && a.min(b) <= threshold_raw * 32.0 {
                        next_active.push((sub_a, sub_b, a, b));
                    }
                }
            }
        }
        active = next_active;
    }
    None
}

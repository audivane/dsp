//! The playback continuity check: a device's readings against a steady
//! clock.

use audivane_protocol::ipc::MeasureContinuity;

/// A step (or a stray) in a device's playback position larger than this
/// gets a note, ms.
pub const CONTINUITY_NOTE_MS: f64 = 1.0;
/// The time after the file a device's readings are kept for (its tail, its
/// queue and the drain's margin), seconds.
pub(super) const READINGS_AFTER_S: f64 = 62.0;

/// Readings on either side a step must hold across ([`continuity`]).
const STEP_WINDOW: usize = 8;
/// A step or a stray counts only this many times the readings' jitter
/// above it.
const JITTER_FACTOR: f64 = 8.0;

/// The median of `x` (reordered; empty: 0).
fn median(x: &mut [f64]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let m = x.len() / 2;
    let (_, v, _) = x.select_nth_unstable_by(m, f64::total_cmp);
    *v
}

/// A least-squares quadratic through `(t, q)`: the value at each `t`.
fn quadratic_fit(pts: &[(f64, f64)]) -> Option<impl Fn(f64) -> f64> {
    let n = pts.len() as f64;
    if pts.len() < 3 {
        return None;
    }
    // Centred and scaled time keeps the normal equations well conditioned.
    let mt = pts.iter().map(|p| p.0).sum::<f64>() / n;
    let sc = pts
        .iter()
        .map(|p| (p.0 - mt).abs())
        .fold(0.0f64, f64::max)
        .max(1e-9);
    let mut s = [0.0f64; 5];
    let mut r = [0.0f64; 3];
    for &(t, q) in pts {
        let x = (t - mt) / sc;
        let mut xi = 1.0;
        for (k, sk) in s.iter_mut().enumerate() {
            *sk += xi;
            if k < 3 {
                r[k] += xi * q;
            }
            xi *= x;
        }
    }
    let m = [[s[0], s[1], s[2]], [s[1], s[2], s[3]], [s[2], s[3], s[4]]];
    let det = |m: [[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(m);
    if d.abs() < 1e-12 * s[0].powi(3) {
        return None;
    }
    let coef: [f64; 3] = std::array::from_fn(|c| {
        let mut mc = m;
        for (row, rv) in mc.iter_mut().zip(r) {
            row[c] = rv;
        }
        det(mc) / d
    });
    Some(move |t: f64| {
        let x = (t - mt) / sc;
        coef[0] + coef[1] * x + coef[2] * x * x
    })
}

/// The playback continuity check ([`MeasureContinuity`]) of `readings`
/// (DAC position, `CLOCK_MONOTONIC_RAW` ns) at the device's `rate`;
/// `t0_ns` is when the file's first frame reached the DAC (the jump's time
/// is from it; the first reading's without it). `None` with fewer than
/// three readings.
///
/// Robust to what a clean run has: the device's clock off the host's and
/// drifting slowly (a median rate takes the line out, a quadratic the
/// drift), timestamp jitter, and a lone reading off its neighbours (a
/// stray, set aside). A step is the difference of the medians of
/// `STEP_WINDOW` readings on either side: it must hold across most of
/// them, so a stray never reads as one.
pub fn continuity(
    readings: &[(i64, u64)],
    rate: u32,
    t0_ns: Option<u64>,
    dropped: u64,
) -> Option<MeasureContinuity> {
    let n = readings.len();
    if n < 3 {
        return None;
    }
    let (p0, s0) = readings[0];
    // Seconds and frames from the first reading (exact in f64 for a run).
    let pts: Vec<(f64, f64)> = readings
        .iter()
        .map(|&(p, t)| (t.saturating_sub(s0) as f64 * 1e-9, (p - p0) as f64))
        .collect();
    // The rate: the median slope over a few readings (a step or a stray
    // moves a handful of them).
    let lag = STEP_WINDOW.min((n - 1) / 2).max(1);
    let mut slopes: Vec<f64> = (lag..n)
        .filter_map(|i| {
            let dt = pts[i].0 - pts[i - lag].0;
            (dt > 0.0).then(|| (pts[i].1 - pts[i - lag].1) / dt)
        })
        .collect();
    let slope = median(&mut slopes);
    let q: Vec<f64> = pts.iter().map(|(t, p)| p - slope * t).collect();
    // The jitter: the spread of neighbouring differences (robust).
    let mut d: Vec<f64> = q.windows(2).map(|w| w[1] - w[0]).collect();
    let md = median(&mut d.clone());
    for x in &mut d {
        *x = (*x - md).abs();
    }
    let jitter = 1.4826 * median(&mut d) / 2f64.sqrt();
    let limit = (CONTINUITY_NOTE_MS * 1e-3 * f64::from(rate.max(1))).max(JITTER_FACTOR * jitter);
    // Strays: readings far off the running median around them.
    let w = STEP_WINDOW;
    let mut buf = Vec::with_capacity(2 * w + 1);
    let stray: Vec<bool> = (0..n)
        .map(|i| {
            buf.clear();
            buf.extend_from_slice(&q[i.saturating_sub(w)..(i + w + 1).min(n)]);
            (q[i] - median(&mut buf)).abs() > limit
        })
        .collect();
    let strays = stray.iter().filter(|s| **s).count();
    // The step: the medians of the readings on either side.
    let (mut jump, mut at) = (0.0f64, 0usize);
    if n > 2 * w {
        for k in w..=n - w {
            buf.clear();
            buf.extend_from_slice(&q[k..k + w]);
            let after = median(&mut buf);
            buf.clear();
            buf.extend_from_slice(&q[k - w..k]);
            let j = after - median(&mut buf);
            if j.abs() > jump.abs() {
                jump = j;
                at = k;
            }
        }
        // Where it steps: the largest neighbouring difference that way
        // around there.
        let sign = jump.signum();
        at = (at.saturating_sub(w / 2).max(1)..(at + w / 2).min(n - 1) + 1)
            .max_by(|&a, &b| ((q[a] - q[a - 1]) * sign).total_cmp(&((q[b] - q[b - 1]) * sign)))
            .unwrap_or(at);
    }
    // The residual: off a slowly drifting clock, the strays set aside.
    let kept: Vec<(f64, f64)> = pts
        .iter()
        .zip(&q)
        .zip(&stray)
        .filter(|(_, s)| !**s)
        .map(|((p, q), _)| (p.0, *q))
        .collect();
    let max_res = quadratic_fit(&kept).map_or(0.0, |f| {
        kept.iter()
            .fold(0.0f64, |m, &(t, q)| m.max((q - f(t)).abs()))
    });
    let us = |frames: f64| frames * 1e6 / f64::from(rate.max(1));
    let origin = t0_ns.unwrap_or(s0) as f64;
    Some(MeasureContinuity {
        readings: n.min(u32::MAX as usize) as u32,
        max_residual_frames: max_res,
        max_residual_us: us(max_res),
        jump_frames: jump,
        jump_us: us(jump),
        jump_at_s: (readings[at].1 as f64 - origin) * 1e-9,
        jitter_us: us(jitter),
        strays: strays.min(u32::MAX as usize) as u32,
        dropped,
    })
}

/// The note for a device whose check shows a step (or, without one, a
/// residual) larger than [`CONTINUITY_NOTE_MS`] and [`JITTER_FACTOR`]
/// times the readings' jitter.
pub(crate) fn continuity_note(device: &str, c: &MeasureContinuity) -> Option<String> {
    let limit = (CONTINUITY_NOTE_MS * 1e3).max(JITTER_FACTOR * c.jitter_us);
    if c.jump_us.abs() > limit {
        Some(format!(
            "{device}: its playback position jumped by {:.0} frames ({:.0} µs) at {:.3} s (from the file's start): the timeline after it is shifted",
            c.jump_frames, c.jump_us, c.jump_at_s
        ))
    } else if c.max_residual_us > limit {
        Some(format!(
            "{device}: its playback position strayed {:.0} frames ({:.0} µs) from a steady clock",
            c.max_residual_frames, c.max_residual_us
        ))
    } else {
        None
    }
}

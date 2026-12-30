//! Generates the native reference fixture for the app's measured A/B level
//! offset (`app/src/api/music/level.ts` ports it to TypeScript).
//!
//! The pair signals are built only from an integer LCG, exact f64
//! arithmetic (no transcendental calls at generation time) and, for the
//! programme pair, the real `set_amp` Harmonics stage.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::level::ab_measure::{AbHopMeter, HOP_SECONDS};
use audivane_dsp_daemon::control::ab_measure::Measurement;
use audivane_protocol::harmonics_system;
use serde_json::{Value, json};

/// Committed fixture, relative to `crates/daemon`.
pub const FIXTURE_PATH: &str = "../../app/src/api/music/__fixtures__/level-offset.json";

const LCG_MULTIPLIER: u64 = 1_664_525;
const LCG_INCREMENT: u64 = 1_013_904_223;
const LCG_MODULUS: u64 = 1 << 32;
const PINK_COEFFS: [f64; 3] = [0.25, 0.0625, 0.003_906_25];
const PINK_WEIGHTS: [f64; 3] = [0.5, 0.3125, 0.1875];

/// `10^(-3.7/20)`, as a full-precision f64 parameter in the JSON.
const GAIN_MINUS_3_7_DB: f64 = 0.653_130_552_647_472_3;

const SECONDS: usize = 4;
const STAGE_BLOCK: usize = 1024;

fn lcg(state: &mut u32) -> f64 {
    let next = (u64::from(*state) * LCG_MULTIPLIER + LCG_INCREMENT) % LCG_MODULUS;
    *state = next as u32;
    (f64::from(*state >> 8) - 8_388_608.0) / 8_388_608.0
}

/// Pink-ish filtered stereo noise from the documented integer LCG.
/// Frame-major, channel 0 then channel 1; each channel keeps its own three
/// one-pole low-pass states.
fn pink_noise(frames: usize, seed: u32) -> Vec<Vec<f64>> {
    let mut state = seed;
    let mut lp = [[0.0f64; 3]; 2];
    let mut out = vec![vec![0.0f64; frames]; 2];
    for i in 0..frames {
        for (c, chan) in out.iter_mut().enumerate() {
            let w = lcg(&mut state);
            for (lp, &coeff) in lp[c].iter_mut().zip(&PINK_COEFFS) {
                *lp += (w - *lp) * coeff;
            }
            let p = PINK_WEIGHTS[0] * lp[c][0]
                + PINK_WEIGHTS[1] * lp[c][1]
                + PINK_WEIGHTS[2] * lp[c][2];
            chan[i] = p;
        }
    }
    out
}

fn tone(rate: u32, frames: usize) -> (Vec<f64>, f64, f64) {
    let (two_cos, sin) = match rate {
        44_100 => (1.979_734_945_559_883_2, 0.141_994_317_957_626_76),
        48_000 => (1.982_889_722_747_620_8, 0.130_526_192_220_051_57),
        other => panic!("no tone constants for {other} Hz"),
    };
    let mut out = Vec::with_capacity(frames);
    let mut y_prev = 0.0;
    let mut y = sin;
    for _ in 0..frames {
        out.push(y);
        let next = two_cos * y - y_prev;
        y_prev = y;
        y = next;
    }
    (out, two_cos, sin)
}

fn scaled(a: &[Vec<f64>], gain: f64) -> Vec<Vec<f64>> {
    a.iter()
        .map(|ch| ch.iter().map(|&x| x * gain).collect())
        .collect()
}

fn trim_a(a: &[Vec<f64>], frames: usize) -> Vec<Vec<f64>> {
    a.iter().map(|ch| ch[..frames].to_vec()).collect()
}

fn trim_b(wet: &[Vec<f64>], latency: usize, frames: usize) -> Vec<Vec<f64>> {
    wet.iter().map(|ch| ch[latency..frames].to_vec()).collect()
}

/// The isolated `set_amp` stage as `crates/harmonics-wasm` builds it.
fn render_set_amp(rate: u32, a: &[Vec<f64>]) -> (Vec<Vec<f64>>, usize) {
    let stock = harmonics_system("set_amp").expect("stock set_amp system");
    let mut stage = Harmonics::try_new(&stock.config, f64::from(rate), 2).expect("set_amp stage");
    stage.set_source_clip(true);
    let latency = stage.latency_frames();
    let mut wet = a.to_vec();
    let frames = wet[0].len();
    let (left, right) = wet.split_at_mut(1);
    let left = &mut left[0];
    let right = &mut right[0];
    for (l, r) in left
        .chunks_mut(STAGE_BLOCK)
        .zip(right.chunks_mut(STAGE_BLOCK))
    {
        let n = l.len();
        stage.process(&mut [&mut l[..n], &mut r[..n]]);
    }
    let trimmed = trim_b(&wet, latency, frames);
    (trimmed, latency)
}

struct Outcome {
    offset_db: Option<f64>,
    kept_blocks: u64,
    total_blocks: u64,
    status: Value,
}

/// Meters both sides through the real audio-thread hop meter and control-plane
/// gating.
fn measure(rate: u32, a: &[Vec<f64>], b: &[Vec<f64>]) -> Outcome {
    let fs = f64::from(rate);
    let frames = a[0].len().min(b[0].len());
    assert_eq!(a[0].len(), b[0].len());
    let mut meter = AbHopMeter::new(fs, 2);
    meter.set_epoch(1);
    meter.push(a, b, frames);
    let mut measurement = Measurement::new(1, 60.0);
    let mut hops = Vec::new();
    while let Some(hop) = meter.pop() {
        hops.push(hop);
        measurement.push(hop);
    }
    let total_blocks = hops.len().saturating_sub(3) as u64;
    let kept_blocks = (measurement.seconds() / HOP_SECONDS).round() as u64;
    let offset_db = measurement.offset_db();
    let status = serde_json::to_value(measurement.status()).expect("serialize measuring status");
    Outcome {
        offset_db,
        kept_blocks,
        total_blocks,
        status,
    }
}

fn base_case(id: &str, pair: &str, rate: u32, frames: usize, signal: Value) -> Value {
    json!({
        "id": id,
        "pair": pair,
        "sample_rate": rate,
        "channels": 2,
        "frames": frames,
        "analyzed_frames": frames,
        "signal": signal,
    })
}

fn with_result(
    mut case: Value,
    frames: usize,
    analyzed_frames: usize,
    latency_frames: usize,
    outcome: Outcome,
) -> Value {
    let obj = case.as_object_mut().expect("case object");
    obj.insert("frames".into(), json!(frames));
    obj.insert("analyzed_frames".into(), json!(analyzed_frames));
    obj.insert("latency_frames".into(), json!(latency_frames));
    obj.insert("offset_db".into(), json!(outcome.offset_db));
    obj.insert("kept_blocks".into(), json!(outcome.kept_blocks));
    obj.insert("total_blocks".into(), json!(outcome.total_blocks));
    obj.insert("status".into(), outcome.status);
    case
}

fn generator() -> Value {
    json!({
        "name": "audivane-lcg-pink-tone-v1",
        "arithmetic": "IEEE-754 binary64 in the left-to-right order written; no fused multiply-add and no transcendental calls when generating samples",
        "lcg": {
            "formula": "state = (1664525 * state + 1013904223) mod 4294967296 (unsigned 32-bit wrapping)",
            "multiplier": LCG_MULTIPLIER,
            "increment": LCG_INCREMENT,
            "modulus": LCG_MODULUS,
            "shift_right": 8,
            "value_formula": "w = ((state >> 8) - 8388608) / 8388608",
            "draw_order": "for frame i = 0..frames-1, then channel c = 0,1: advance state once and use w"
        },
        "pink": {
            "formula": "per channel, lp_k starts at 0; for each sample: lp_k += (w - lp_k) * coefficient_k for k=0,1,2 in order; p = weight_0*lp_0 + weight_1*lp_1 + weight_2*lp_2 left to right",
            "coefficients": PINK_COEFFS,
            "weights": PINK_WEIGHTS
        },
        "tone": {
            "formula": "per channel y[-1]=0, y[0]=sin_omega; sample[n]=y[n]; y[n+1]=two_cos_omega*y[n]-y[n-1]",
            "constants_note": "two_cos_omega and sin_omega are stored as full-precision f64 parameters per case; use those values, not a trig call"
        }
    })
}

fn measurement_params() -> Value {
    json!({
        "hop_seconds": HOP_SECONDS,
        "block_seconds": 4.0 * HOP_SECONDS,
        "block_hops": 4,
        "absolute_gate_lufs": -70.0,
        "relative_gate_lu": 10.0,
        "loudness_offset": -0.691,
        "gate_side": "A",
        "offset_formula": "10*log10(sum(E_A)/sum(E_B)) over the kept 400 ms blocks"
    })
}

fn cases(rate: u32) -> Vec<Value> {
    let r = rate as usize;
    let frames = SECONDS * r;
    let mut out = Vec::new();

    // 1. Pink-ish noise vs the same at -3.7 dB.
    {
        let pair = "pink_noise_scaled";
        let id = format!("{pair}_{rate}");
        let seed = 305_419_896_u32;
        let amp = 0.8;
        let flat = pink_noise(frames, seed);
        let a: Vec<Vec<f64>> = flat
            .iter()
            .map(|ch| ch.iter().map(|&p| amp * p).collect())
            .collect();
        let b = scaled(&a, GAIN_MINUS_3_7_DB);
        let outcome = measure(rate, &a, &b);
        let case = base_case(
            &id,
            pair,
            rate,
            frames,
            json!({
                "kind": "pink_scaled",
                "lcg_seed": seed,
                "a_amplitude": amp,
                "b_gain": GAIN_MINUS_3_7_DB,
                "formula": "p = pink(w); A[c][i] = a_amplitude*p; B[c][i] = A[c][i]*b_gain"
            }),
        );
        out.push(with_result(case, frames, frames, 0, outcome));
    }

    // 2. Tone burst with silence gaps vs a quieter continuous tone.
    {
        let pair = "tone_burst_vs_quiet_tone";
        let id = format!("{pair}_{rate}");
        let (y, two_cos, sin) = tone(rate, frames);
        let period = r;
        let on = r / 4;
        let a_amp = 0.5;
        let b_amp = 0.125;
        let mut a = vec![vec![0.0f64; frames]; 2];
        let mut b = vec![vec![0.0f64; frames]; 2];
        for i in 0..frames {
            let active = i % period < on;
            for c in 0..2 {
                if active {
                    a[c][i] = a_amp * y[i];
                }
                b[c][i] = b_amp * y[i];
            }
        }
        let outcome = measure(rate, &a, &b);
        let case = base_case(
            &id,
            pair,
            rate,
            frames,
            json!({
                "kind": "tone_burst_vs_quiet_tone",
                "frequency_hz": 1000.0,
                "two_cos_omega": two_cos,
                "sin_omega": sin,
                "burst_period_frames": period,
                "burst_on_frames": on,
                "a_amplitude": a_amp,
                "b_amplitude": b_amp,
                "formula": "A[c][i] = (i % burst_period_frames < burst_on_frames ? a_amplitude : 0) * y[i]; B[c][i] = b_amplitude * y[i] (continuous)"
            }),
        );
        out.push(with_result(case, frames, frames, 0, outcome));
    }

    // 3. Noise with a quiet intro vs the same noise plus a loud burst.
    {
        let pair = "noise_vs_noise_plus_loud_burst";
        let id = format!("{pair}_{rate}");
        let seed = 195_948_557_u32;
        let amp = 0.8;
        let quiet_gain = 0.125;
        let burst_gain = 4.0;
        let tenth = r / 10;
        let quiet_frames = 12 * tenth;
        let burst_start = 20 * tenth;
        let burst_end = 28 * tenth;
        let p = pink_noise(frames, seed);
        let mut a = vec![vec![0.0f64; frames]; 2];
        let mut b = vec![vec![0.0f64; frames]; 2];
        for c in 0..2 {
            for i in 0..frames {
                let env_gain = if i < quiet_frames { quiet_gain } else { 1.0 };
                let av = (amp * env_gain) * p[c][i];
                a[c][i] = av;
                let burst = if (burst_start..burst_end).contains(&i) {
                    (amp * burst_gain) * p[c][i]
                } else {
                    0.0
                };
                b[c][i] = av + burst;
            }
        }
        let outcome = measure(rate, &a, &b);
        let case = base_case(
            &id,
            pair,
            rate,
            frames,
            json!({
                "kind": "noise_with_burst",
                "lcg_seed": seed,
                "a_amplitude": amp,
                "quiet_frames": quiet_frames,
                "quiet_gain": quiet_gain,
                "burst_start_frames": burst_start,
                "burst_end_frames": burst_end,
                "burst_gain": burst_gain,
                "formula": "p = pink(w); env = (i < quiet_frames ? quiet_gain : 1.0); A[c][i] = (a_amplitude*env)*p; B[c][i] = A[c][i] + ((burst_start_frames <= i < burst_end_frames) ? (a_amplitude*burst_gain)*p : 0)"
            }),
        );
        out.push(with_result(case, frames, frames, 0, outcome));
    }

    // 4. A silent below the absolute gate: no offset (null) and no kept blocks.
    {
        let pair = "silent_a_below_gate";
        let id = format!("{pair}_{rate}");
        let seed = 286_331_153_u32;
        let amp = 0.8;
        let a = vec![vec![0.0f64; frames]; 2];
        let b: Vec<Vec<f64>> = pink_noise(frames, seed)
            .iter()
            .map(|ch| ch.iter().map(|&p| amp * p).collect())
            .collect();
        let outcome = measure(rate, &a, &b);
        assert_eq!(outcome.offset_db, None);
        assert_eq!(outcome.kept_blocks, 0);
        let case = base_case(
            &id,
            pair,
            rate,
            frames,
            json!({
                "kind": "silent_a_noise_b",
                "lcg_seed": seed,
                "b_amplitude": amp,
                "formula": "A[c][i] = 0; p = pink(w); B[c][i] = b_amplitude*p"
            }),
        );
        out.push(with_result(case, frames, frames, 0, outcome));
    }

    // 5. Programme vs the latency-trimmed set_amp Harmonics stage render.
    {
        let pair = "programme_set_amp";
        let id = format!("{pair}_{rate}");
        let seed = 1_592_594_996_u32;
        let amp = 0.8;
        let env_low = 0.35;
        let env_high = 0.85;
        let env_period = r;
        let p = pink_noise(frames, seed);
        let mut a = vec![vec![0.0f64; frames]; 2];
        for c in 0..2 {
            for i in 0..frames {
                let x = (i % env_period) as f64 / env_period as f64;
                let tri = 1.0 - (2.0 * x - 1.0).abs();
                let env = env_low + (env_high - env_low) * tri;
                a[c][i] = (amp * env) * p[c][i];
            }
        }
        let (b_raw, latency) = render_set_amp(rate, &a);
        let analyzed = frames - latency;
        let a_trimmed = trim_a(&a, analyzed);
        let b_trimmed = b_raw;
        assert_eq!(b_trimmed[0].len(), analyzed);
        let outcome = measure(rate, &a_trimmed, &b_trimmed);
        let case = base_case(
            &id,
            pair,
            rate,
            frames,
            json!({
                "kind": "pink_triangle_programme",
                "lcg_seed": seed,
                "amplitude": amp,
                "envelope_low": env_low,
                "envelope_high": env_high,
                "envelope_period_frames": env_period,
                "formula": "p = pink(w); x = (i % envelope_period_frames)/envelope_period_frames; tri = 1-abs(2*x-1); env = envelope_low + (envelope_high-envelope_low)*tri; A[c][i] = (amplitude*env)*p",
                "stage": {
                    "kind": "harmonics_stage",
                    "system": "set_amp",
                    "source_clip": true,
                    "block_frames": STAGE_BLOCK,
                    "b_formula": "B = stage(A)[latency_frames..frames] after processing A in block_frames chunks with Harmonics::try_new(harmonics_system(\"set_amp\"), rate, 2), set_source_clip(true)",
                    "a_trim": "A_analyzed = A[0..analyzed_frames]",
                    "b_trim": "B_analyzed = B[latency_frames..frames]"
                }
            }),
        );
        out.push(with_result(case, frames, analyzed, latency, outcome));
    }

    out
}

/// The complete fixture JSON (pretty-printed, trailing newline).
pub fn fixture_json() -> String {
    let mut all = Vec::new();
    for rate in [44_100_u32, 48_000_u32] {
        all.extend(cases(rate));
    }
    let root = json!({
        "schema": "audivane-level-offset-1",
        "generator": generator(),
        "measurement": measurement_params(),
        "cases": all
    });
    let mut text = serde_json::to_string_pretty(&root).expect("serialize fixture");
    text.push('\n');
    text
}

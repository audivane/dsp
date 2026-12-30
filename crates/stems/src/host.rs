//! Building a stage for the control side: the plan a model runs on, the
//! delay per rate, the worker, and the deadline reported in status.
//!
//! **Run first.** A model plays as soon as it loads, with no timing or
//! functional check: a model the native engine recognises runs native
//! (Auto runs Efficient for ONNX and Full for tensor bundles), any other
//! on tract. The stage's runtime guard
//! (the daemon's control side) then steps up after sustained misses:
//! one thread to split threads ([`Steps::split`]), then one more quantum
//! of worker time ([`Steps::wait`]), then it turns the stage off.
//!
//! **Delay.** `D = Q + W + lag + F + post` ([`delay_frames`]): the
//! newest stems a callback can use come from the previous block, so one
//! quantum `Q` is the floor; `W` is 0, or `Q` after the guard's last step;
//! `lag` is the model's delay and hop and the resamplers' look-ahead
//! ([`lag_frames`]); `F` is the miss guard ([`crate::rt::guard_frames`],
//! the same function the audio thread checks with); `post` is any
//! latency after the separation (none). `D` depends only on the rate,
//! the quantum, the model and layout and `W`: per-stem edits never
//! change it.

use crate::manifest::{Manifest, Stage1};
use crate::model::{CheckedModel, EngineInfo, Plan, Separator, Threads, check_model};
use crate::pipeline::{self, Pipeline};
use crate::rt::{DelayTable, MAX_RATES, RateDelay, guard_frames, stage_delay};
use crate::worker::{RingSizes, RtEnds, Worker};
use audivane_protocol::ipc::{StemName, StemsEngineKind, StemsLayout, StemsPrecision};
use std::path::Path;

/// Source rates the stage runs at (the 44.1 and 48 kHz families up to ×4).
pub const SUPPORTED_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// Logical cores a split model leaves to the audio thread and the
/// chains' workers (its threads run only with this many more cores).
pub const SPLIT_SPARE_CORES: usize = 3;
/// The largest rate the rings are sized for.
const RING_RATE: f64 = 192_000.0;
const RING_SECONDS: f64 = 0.5;

/// Logical cores this machine grants: the host's CPU count on WASI
/// ([`audivane_platform::host::cpus`]), the platform's on native.
pub fn cores() -> usize {
    (audivane_platform::host::cpus() as usize).max(1)
}

/// Threads `m` runs on split: one per specialist, the coordinator
/// running the first (1 for a combined model).
pub fn split_threads(m: &Manifest) -> usize {
    match &m.stage1 {
        Stage1::Split { specialists, .. } => specialists.len().max(1),
        Stage1::Combined { .. } | Stage1::R45 | Stage1::R48 => 1,
    }
}

/// `threads` split threads fit: more than one, the machine has them and
/// [`SPLIT_SPARE_CORES`] more, and `budget` leaves them.
pub fn can_split(threads: usize, budget: usize) -> bool {
    threads > 1 && cores() >= threads + SPLIT_SPARE_CORES && budget >= threads
}

/// What the runtime guard has stepped up so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Steps {
    /// One thread moved to split threads.
    pub split: bool,
    /// One more quantum of worker time (`W = Q`).
    pub wait: bool,
}

/// What a stage is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub precision: StemsPrecision,
    pub layout: StemsLayout,
    pub steps: Steps,
    /// Cores a stage may use.
    pub budget: usize,
}

impl Default for Want {
    /// Auto, four stems, no steps, the whole machine.
    fn default() -> Want {
        Want {
            precision: StemsPrecision::Auto,
            layout: StemsLayout::Four,
            steps: Steps::default(),
            budget: cores(),
        }
    }
}

/// The plan `m` runs on. `native`: the native engine runs it on this CPU
/// (recognised), or why not. Native: the precision asked for (Auto:
/// Efficient), on split threads once the guard stepped there. Tract:
/// Full, a split model on its split threads where they fit. Native tensor
/// bundles run at Full on one thread. Returns the plan and any override reason.
pub fn plan_for(
    m: &Manifest,
    native: Result<(), String>,
    precision: StemsPrecision,
    steps: Steps,
    budget: usize,
) -> (Plan, Option<String>) {
    if m.stage1.is_native_bundle() {
        let reason = (precision == StemsPrecision::Efficient)
            .then(|| "Native tensor bundles run at full precision".into());
        return (Plan::native(StemsPrecision::Full, Threads::One), reason);
    }
    let n = split_threads(m);
    match native {
        Ok(()) => {
            let precision = match precision {
                StemsPrecision::Full => StemsPrecision::Full,
                _ => StemsPrecision::Efficient,
            };
            let threads = if steps.split && can_split(n, budget) {
                Threads::Split
            } else {
                Threads::One
            };
            (Plan::native(precision, threads), None)
        }
        Err(why) => {
            let threads = if can_split(n, budget) {
                Threads::Split
            } else {
                Threads::One
            };
            (Plan::tract(threads), Some(why))
        }
    }
}

/// The guard can still move `plan` to the model's [`split_threads`]
/// within `budget`.
pub fn can_step_split(split_threads: usize, plan: &Plan, budget: usize) -> bool {
    plan.threads == Threads::One && can_split(split_threads, budget)
}

/// The most threads loading `m` could take within `budget` (reserved
/// while it loads; recognition is only known once the graphs are read).
pub fn max_threads(m: &Manifest, budget: usize) -> usize {
    let n = split_threads(m);
    if can_split(n, budget) { n } else { 1 }
}

/// The stems' lag behind the source at `rate` (model delay and
/// granularity `model_frames` at 44.1 kHz, plus the resamplers).
pub fn lag_frames(rate: u32, model_frames: usize) -> usize {
    let (down, up) = pipeline::lookaheads(rate);
    pipeline::lag_frames(rate, model_frames, down, up)
}

/// Latency the worker adds after the separation for per-stem processing
/// at `rate` (none: every per-stem section runs on the audio thread at
/// zero latency). Fixed per rate, so per-stem edits never change `D`.
pub fn post_latency_frames(_rate: u32) -> usize {
    0
}

/// `D` past its quanta at `rate`: `lag + F + post`.
pub fn rest_frames(rate: u32, model_frames: usize) -> usize {
    lag_frames(rate, model_frames) + guard_frames(rate) + post_latency_frames(rate)
}

/// The stage's delay `D = Q + W + lag + F + post` at `rate` for a
/// quantum of `quantum` source frames, `W = Q` when `wait`.
pub fn delay_frames(rate: u32, quantum: u32, wait: bool, model_frames: usize) -> usize {
    stage_delay(
        quantum as usize,
        usize::from(wait),
        rest_frames(rate, model_frames),
    )
}

/// The worker's deadline per quantum (`D − lag − F − post = Q + W`), ms.
pub fn deadline_ms(rate: u32, quantum: u32, wait: bool) -> f64 {
    f64::from(quantum) * (1.0 + f64::from(u8::from(wait))) / f64::from(rate.max(1)) * 1000.0
}

/// The delay table for every supported rate. `quantum` is the graph
/// quantum at 48 kHz and scales with the rate (as PipeWire's does); the
/// stage follows the blocks it gets from there.
pub fn delay_table(quantum: u32, wait: bool, model_frames: usize) -> DelayTable {
    let mut t = DelayTable {
        wait: u32::from(wait),
        follow: true,
        ..DelayTable::default()
    };
    for (slot, &rate) in t
        .rates
        .iter_mut()
        .zip(SUPPORTED_RATES.iter())
        .take(MAX_RATES)
    {
        *slot = RateDelay {
            rate,
            quantum: scaled_quantum(quantum, rate),
            rest: rest_frames(rate, model_frames) as u32,
        };
    }
    t
}

/// The quantum at `rate` for a configured quantum (at 48 kHz).
pub fn scaled_quantum(quantum: u32, rate: u32) -> u32 {
    let mult = (rate / 44_100).max(1);
    quantum.max(64) * mult
}

/// A stage's worker for a stored model.
pub struct StageParts {
    pub worker: Worker,
    pub ends: Box<RtEnds>,
    pub stems: Vec<StemName>,
    /// Model delay and granularity at 44.1 kHz (for [`delay_table`]).
    pub model_frames: usize,
    /// What runs the first stage.
    pub engine: EngineInfo,
    pub plan: Plan,
    /// Why it runs on tract, if it does.
    pub reason: Option<String>,
    pub hop: usize,
}

/// Read `m` (stored in `dir`) for `want.layout`, choose its plan
/// ([`plan_for`]), build it and start its worker at `rate`. No check runs
/// the model first.
pub fn load_stage(dir: &Path, m: &Manifest, rate: u32, want: &Want) -> Result<StageParts, String> {
    let checked = read_for(dir, m, want.layout)?;
    let native = if m.stage1.is_native_bundle() {
        Ok(())
    } else {
        crate::native::kernels().and_then(|_| crate::native::recognize(&checked).map(|_| ()))
    };
    let (plan, reason) = plan_for(m, native, want.precision, want.steps, want.budget);
    log::info!(
        "stems: {} runs {:?} at {:?} on {:?} (budget {} cores){}",
        m.id,
        plan.kind,
        plan.precision,
        plan.threads,
        want.budget,
        reason
            .as_deref()
            .map(|r| format!(": {r}"))
            .unwrap_or_default()
    );
    build_checked(&checked, want.layout, rate, plan, reason)
}

/// Read `m`'s graphs in `dir` for `layout`.
fn read_for(dir: &Path, m: &Manifest, layout: StemsLayout) -> Result<CheckedModel, String> {
    if !m.layouts().contains(&layout) {
        return Err(format!("this model does not play the {layout:?} layout"));
    }
    check_model(dir, m, m.uses_partition(layout))
}

/// Build `m` (stored in `dir`) for `layout` on `plan` as given, and start
/// its worker at `rate` (tests choose the plan; [`load_stage`] otherwise).
pub fn build_stage(
    dir: &Path,
    m: &Manifest,
    layout: StemsLayout,
    rate: u32,
    plan: impl Into<Plan>,
) -> Result<StageParts, String> {
    let checked = read_for(dir, m, layout)?;
    build_checked(&checked, layout, rate, plan.into(), None)
}

fn build_checked(
    checked: &CheckedModel,
    layout: StemsLayout,
    rate: u32,
    plan: Plan,
    reason: Option<String>,
) -> Result<StageParts, String> {
    let m = &checked.manifest;
    let mut sep = Separator::build(checked, layout, plan)?;
    // Warm the runtime up (tract's first runs are slow; the native engine
    // and the partition only need their buffers touched), then start
    // clean.
    let warm = match sep.engine().kind {
        StemsEngineKind::Native => 2 * crate::manifest::PART_HOP.max(sep.hop()),
        StemsEngineKind::Tract => 8192,
    };
    sep.push(&vec![0.0f32; 2 * warm])?;
    sep.reset();
    let model_frames = sep.alignment() + sep.granularity();
    let hop = sep.hop();
    let engine = sep.engine();
    let stems = m.layout_stems(layout);
    if stems.len() != sep.stems() {
        return Err("the layout's stems do not match the model".into());
    }
    let frames = (RING_RATE * RING_SECONDS) as usize;
    let sizes = RingSizes {
        in_frames: frames,
        out_frames: frames,
        slots: sep.stems(),
    };
    let (worker, ends) = Worker::spawn(Pipeline::new(sep, rate), sizes)?;
    Ok(StageParts {
        worker,
        ends: Box::new(ends),
        stems,
        model_frames,
        engine,
        plan,
        reason,
        hop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_is_one_quantum_plus_the_wait_over_the_lag_and_the_guard() {
        for model in [256 + 128, 1024 + 128, 1536 + 512 + 128] {
            for rate in SUPPORTED_RATES {
                let mut q = 64;
                while q <= 8192 {
                    for wait in [false, true] {
                        let d = delay_frames(rate, q, wait, model);
                        let w = if wait { q as usize } else { 0 };
                        assert_eq!(
                            d - lag_frames(rate, model) - guard_frames(rate),
                            q as usize + w,
                            "rate {rate} q {q} wait {wait}"
                        );
                        let ms = (d - lag_frames(rate, model) - guard_frames(rate)) as f64
                            / f64::from(rate)
                            * 1000.0;
                        assert!((deadline_ms(rate, q, wait) - ms).abs() < 1e-9);
                    }
                    q *= 2;
                }
            }
        }
    }

    #[test]
    fn the_table_starts_from_the_scaled_quantum_and_follows_blocks() {
        let model = 384;
        let t = delay_table(1024, false, model);
        assert!(t.follow);
        for rate in SUPPORTED_RATES {
            let q = scaled_quantum(1024, rate);
            assert_eq!(t.get(rate, 0), delay_frames(rate, q, false, model));
            assert_eq!(t.get(rate, 256), delay_frames(rate, 256, false, model));
        }
        let w = delay_table(1024, true, model);
        assert_eq!(
            w.get(48_000, 512) - t.get(48_000, 512),
            512,
            "W is one followed quantum"
        );
        assert_eq!(t.get(32_000, 0), 0, "unsupported rates pass through");
    }
}

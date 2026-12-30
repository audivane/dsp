//! Local advisory timing of an electrically admitted custom circuit.
//!
//! This screen runs off the callback, using its own worker and two detached
//! players. Times include dispatch, solver-rate ticks and the worker handback,
//! excluding resampling and the rest of the graph. Only the caller knows the
//! route, worker policy and other DSP, and supplies their cache fingerprint.

use super::play::{Played, Player, Ready};
use crate::chain::workers::{Lane, LanePool, LaneWork};
use audivane_protocol::CustomMachineCheck;
use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CACHE_LEN: usize = 32;
const WINDOW: Duration = Duration::from_millis(350);
const NORMAL: usize = 64;
const WARM: usize = 4;
const EXTRA: usize = 16;
const STRESS: usize = 24;
const WARN: f64 = 0.65;

// Scale down the number of blocks at larger quanta. At 128/48k, the
// normal path is 64 blocks (~171 ms). Avoid treating a short schedule
// at 512 or 1024 frames as a timeout on an otherwise idle machine.
#[derive(Clone, Copy)]
struct Schedule {
    warm: usize,
    normal: usize,
    extra: usize,
    stress: usize,
}

impl Schedule {
    fn new(period: f64) -> Self {
        let scale = ((128.0 / 48_000.0) / period).min(1.0);
        let blocks = |n: usize| ((n as f64 * scale).round() as usize).max(1);
        Self {
            warm: blocks(WARM),
            normal: blocks(NORMAL),
            extra: blocks(EXTRA),
            stress: blocks(STRESS),
        }
    }

    fn measured(self, extended: bool) -> usize {
        self.normal
            + if extended {
                self.extra + self.stress
            } else {
                0
            }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    identity: u64,
    block: usize,
    rate: u32,
    context: u64,
    cpus: usize,
}

impl Key {
    fn new(ready: &Ready, block: usize, rate: u32, context: u64) -> Self {
        Self {
            identity: ready.identity,
            block,
            rate,
            context,
            cpus: std::thread::available_parallelism().map_or(0, usize::from),
        }
    }
}

static RESULTS: Mutex<VecDeque<(Key, CustomMachineCheck)>> = Mutex::new(VecDeque::new());

fn lookup(key: Key) -> Option<CustomMachineCheck> {
    let mut cache = RESULTS.lock().unwrap_or_else(|e| e.into_inner());
    let index = cache.iter().position(|entry| entry.0 == key)?;
    let entry = cache.remove(index)?;
    let report = entry.1;
    cache.push_back(entry);
    Some(report)
}

/// Off-thread cache lookup for edits that should not wait for a new screen.
pub fn cached(
    ready: &Ready,
    block: usize,
    output_rate: u32,
    context: u64,
) -> Option<CustomMachineCheck> {
    lookup(Key::new(ready, block, output_rate, context))
}

fn unavailable() -> CustomMachineCheck {
    CustomMachineCheck {
        normal_p99: 0.0,
        stress_p99: 0.0,
        worst: 0.0,
        misses: 0,
        late: 0,
        blocks: 0,
        warning: true,
        extended: false,
    }
}

/// Never reject an electrically valid circuit solely because of timing.
/// A warning with zero blocks indicates timing unavailable, never a free
/// circuit. Cancellation and actual numerical failures remain errors.
pub fn probe(
    ready: &Arc<Ready>,
    block: usize,
    output_rate: u32,
    context: u64,
    cancel: &AtomicBool,
) -> Result<CustomMachineCheck, String> {
    cancelled(cancel)?;
    let key = Key::new(ready, block, output_rate, context);
    if let Some(report) = lookup(key) {
        return Ok(report);
    }
    let deadline = Instant::now() + WINDOW;
    let rate = ready.admitted.compiled.rate();
    let period = block as f64 / f64::from(output_rate);
    if block == 0 || !period.is_finite() || period > 0.025 || !(1.0..=768000.0).contains(&rate) {
        return Ok(unavailable());
    }
    let Ok(pool) = LanePool::spawn(1, |_| ()) else {
        return Ok(unavailable());
    };
    if !pool.wait_started(Duration::from_millis(25)) {
        return Ok(unavailable());
    }
    let report = measure(ready, key, &pool, deadline, cancel)?;
    cancelled(cancel)?;
    let expected = Schedule::new(period).measured(report.extended);
    if report.blocks == expected as u32 {
        let mut cache = RESULTS.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|e| e.0 != key);
        if cache.len() >= CACHE_LEN {
            cache.pop_front();
        }
        cache.push_back((key, report));
    }
    Ok(report)
}

fn cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Expert timing check cancelled.".into());
    }
    Ok(())
}

struct Channel {
    player: Player,
    input: Vec<f64>,
    first: Option<f64>,
    signal: bool,
    invalid: bool,
    seed: u64,
    poles: [f64; 3],
}

impl Channel {
    fn new(ready: &Ready, size: usize, seed: u64) -> Self {
        Self {
            player: Player::new(ready),
            input: Vec::with_capacity(size),
            first: None,
            signal: false,
            invalid: false,
            seed,
            poles: [0.0; 3],
        }
    }

    // Generate outside the timed section. Two independent streams of
    // deterministic band-shaped noise, followed by a quadrature overload.
    fn prepare(&mut self, start: usize, end: usize, rate: f64, stress: bool, phase: f64) {
        let coeff = [40.0, 400.0, 4000.0].map(|hz| 1.0 - (-TAU * hz / rate).exp());
        self.input.clear();
        for t in start..end {
            let sample = if stress {
                2.0 * (TAU * 1000.0 * t as f64 / rate + phase).sin()
            } else {
                self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let white = (self.seed >> 11) as f64 / (1u64 << 52) as f64 - 1.0;
                for (v, k) in self.poles.iter_mut().zip(coeff) {
                    *v += k * (white - *v);
                }
                let [a, b, c] = self.poles;
                let noise = 4.0 * a + 1.3 * b + 0.4 * c + 0.05 * white;
                (noise * (rate / 192000.0).sqrt()).clamp(-1.0, 1.0)
            };
            self.input.push(sample);
        }
    }
}

impl LaneWork for Channel {
    fn run(&mut self) {
        for &input in &self.input {
            let (out, played) = self.player.sample(input);
            if played != Played::Solved || !out.is_finite() {
                self.invalid = true;
                break;
            }
            let first = *self.first.get_or_insert(out);
            self.signal |= (out - first).abs() > 1e-12;
        }
    }
}

fn p99(values: &mut [f64]) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    if values.is_empty() {
        0.0
    } else {
        values[(99 * values.len()).div_ceil(100) - 1]
    }
}

fn measure(
    ready: &Ready,
    key: Key,
    pool: &LanePool,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<CustomMachineCheck, String> {
    let rate = ready.admitted.compiled.rate();
    let seconds = key.block as f64 / f64::from(key.rate);
    let period = Duration::from_secs_f64(seconds);
    let schedule = Schedule::new(seconds);
    let ticks = rate * seconds;
    if ticks < 1.0 {
        return Ok(unavailable());
    }
    let capacity = ticks.ceil() as usize + 1;
    let mut left = Channel::new(ready, capacity, 113);
    let mut right = Lane::new(Channel::new(ready, capacity, 997));
    let mut normal = Vec::with_capacity(NORMAL + EXTRA);
    let mut stress = Vec::with_capacity(STRESS);
    let mut report = unavailable();
    let mut next = Instant::now();
    let mut signal = false;
    let mut complete = false;
    for i in 0..schedule.warm + schedule.measured(true) {
        cancelled(cancel)?;
        if next >= deadline || Instant::now() >= deadline {
            break;
        }
        let stressed = i >= schedule.warm + schedule.normal + schedule.extra;
        let from = (i as f64 * ticks).round() as usize;
        let to = ((i + 1) as f64 * ticks).round() as usize;
        let Some(channel) = right.get_mut() else {
            break;
        };
        channel.prepare(from, to, rate, stressed, TAU / 4.0);
        left.prepare(from, to, rate, stressed, 0.0);
        let wait = next.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        cancelled(cancel)?;
        let start = Instant::now();
        if start >= deadline || !pool.submit(0, &mut right) {
            break;
        }
        next = start + period;
        left.run();
        let handback = pool.deadline(start, key.block, key.rate).min(deadline);
        if !pool.wait(0, &right, handback) {
            report.late += 1;
            if !pool.wait(0, &right, deadline) {
                break;
            }
        }
        let fraction = start.elapsed().as_secs_f64() / seconds;
        if right.is_poisoned() {
            return Err("Expert timing worker failed.".into());
        }
        let Some(channel) = right.get_mut() else {
            break;
        };
        if left.invalid || channel.invalid {
            let reason = "Circuit failed a solve during the Expert timing check.";
            super::play::reject_probe(ready, reason);
            return Err(reason.into());
        }
        signal |= !stressed && left.signal && channel.signal;
        if i < schedule.warm {
            continue;
        }
        report.blocks += 1;
        report.misses += u32::from(fraction > 1.0);
        report.worst = report.worst.max(fraction);
        if stressed {
            stress.push(fraction);
            complete = stress.len() == schedule.stress;
        } else {
            normal.push(fraction);
            if normal.len() == schedule.normal {
                if report.worst < WARN && signal && report.late == 0 {
                    complete = true;
                    break;
                }
                report.extended = true;
            }
        }
    }
    report.normal_p99 = p99(&mut normal);
    report.stress_p99 = p99(&mut stress);
    report.warning = !complete || !signal || report.worst >= WARN || report.late > 0;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::circuit::custom::{TerminalLoad, fixtures, play};

    #[test]
    fn detached_stereo_probe_and_cancellation() {
        let deck = fixtures::otl().unwrap();
        let ready = play::verdict(&deck, &TerminalLoad::Resistor(300.0), 192_000.0).unwrap();
        let cancel = AtomicBool::new(false);
        let report = probe(&ready, 0, 48_000, 3, &cancel).unwrap();
        assert_eq!(report, unavailable());
        assert!(cached(&ready, 0, 48_000, 3).is_none());
        let report = probe(&ready, 128, 48_000, 3, &cancel).unwrap();
        if report.blocks == 0 {
            assert!(report.warning);
        } else {
            assert!(report.normal_p99.is_finite() && report.normal_p99 > 0.0);
            assert!(report.worst >= report.normal_p99);
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(probe(&ready, 128, 48_000, 3, &cancel).is_err());
    }
}

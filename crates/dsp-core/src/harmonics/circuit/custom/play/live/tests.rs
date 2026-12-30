//! Live value edits: coalescing, refusal, the crossfade and the serial
//! swap on bench lanes, and a stage's line worker across a swap.

use super::super::tests::registry;
use super::*;
use crate::harmonics::circuit::CircuitStage;
use crate::harmonics::circuit::channel::CircuitCounts;
use crate::harmonics::circuit::custom::fixtures::trimmed_output_stage;
use crate::harmonics::circuit::custom::play::{LaneLatch, lanes};
use crate::harmonics::circuit::policy::CircuitPolicy;
use crate::worker_gate::pausable_pool;
use audivane_protocol::{CircuitSolverRate, LoadRef};
use std::f64::consts::TAU;

const RATE: f64 = 192_000.0;
const MS: usize = (RATE / 1000.0) as usize;
const BLOCK: usize = 64;
const LOAD_OHM: f64 = 10e3;

fn load() -> TerminalLoad {
    TerminalLoad::Resistor(LOAD_OHM)
}

/// The trimmed tube output stage on an `r2` ohm plate resistor: every
/// value of `r2` is wired alike. The tests start from the largest, so an
/// edit never raises the ceiling the lanes were planned with.
fn deck(r2: f64) -> Deck {
    trimmed_output_stage(r2, 1e-9).unwrap()
}

/// `channels` lanes of `deck` playing for `device`, registered as a heard
/// stage's.
fn bench(device: &str, deck: &Deck, channels: usize) -> Vec<Player> {
    let ready = verdict(deck, &load(), RATE).unwrap();
    bench_lanes(device, deck, &ready, load(), channels)
}

/// Ticks `t0..t0 + n` of a 1 kHz sine at half the input peak, taking
/// posts at each block boundary.
fn play(p: &mut Player, t0: usize, n: usize) -> Vec<f64> {
    let w = TAU * 1000.0 / RATE;
    (t0..t0 + n)
        .map(|t| {
            if t.is_multiple_of(BLOCK) {
                p.block_boundary();
            }
            p.sample(0.5 * (w * t as f64).sin()).0
        })
        .collect()
}

fn max_step(y: &[f64]) -> f64 {
    y.windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f64::max)
}

fn peak(y: &[f64]) -> f64 {
    y.iter().fold(0.0, |a: f64, &b| a.max(b.abs()))
}

fn row(device: &str, channel: usize) -> LaneLatch {
    lanes()
        .into_iter()
        .find(|l| l.device == device && l.channel == channel)
        .expect("a heard lane")
}

/// Three edits before a block boundary: each lane takes the third, the
/// first two are dropped unplayed.
#[test]
fn rapid_stale_edits_coalesce_and_only_the_latest_plays() {
    let _registry = registry();
    let device = "live-coalesce";
    let mut lanes = bench(device, &deck(27e3), 2);
    for p in &mut lanes {
        play(p, 0, BLOCK);
    }
    for (revision, r2) in [(1, 22e3), (2, 18e3), (3, 15e3)] {
        let offered = offer(device, &deck(r2), false, revision).unwrap();
        assert_eq!(
            offered,
            Offered {
                revision,
                stages: 1,
                lanes: 2
            }
        );
    }
    assert_eq!(dropped(device), 4, "two stale revisions on each lane");
    for p in &mut lanes {
        play(p, BLOCK, BLOCK);
        assert!(p.swapping());
        assert!(!p.has_mail());
    }
    for channel in 0..2 {
        let r = row(device, channel);
        assert_eq!((r.revision, r.swap), (3, Some(Swap::Crossfade)));
    }
    let n = (WARM_MS + CROSS_MS) * MS + 2 * BLOCK;
    for p in &mut lanes {
        play(p, 2 * BLOCK, n);
        assert_eq!(p.revision(), 3);
        assert!(!p.swapping());
    }
    for channel in 0..2 {
        let r = row(device, channel);
        assert_eq!((r.revision, r.swap, r.latched), (3, None, None));
    }
    // An edit back to a dropped revision's values is a new revision.
    assert_eq!(offer(device, &deck(22e3), false, 4).unwrap().lanes, 2);
}

/// The crossfade has no step beyond the tone's own, and the new revision
/// plays after it.
#[test]
fn the_crossfade_is_continuous() {
    let _registry = registry();
    let device = "live-crossfade";
    let mut lane = bench(device, &deck(27e3), 1).pop().unwrap();
    let t0 = 50 * MS;
    assert_eq!(t0 % BLOCK, 0);
    let before = play(&mut lane, 0, t0);
    offer(device, &deck(15e3), false, 1).unwrap();
    let first = play(&mut lane, t0, BLOCK);
    assert_eq!(row(device, 0).swap, Some(Swap::Crossfade));
    let swap = (WARM_MS + CROSS_MS) * MS + BLOCK;
    let rest = play(&mut lane, t0 + BLOCK, swap);
    assert_eq!(lane.revision(), 1);
    assert_eq!(row(device, 0).swap, None);
    let after = play(&mut lane, t0 + BLOCK + swap, 20 * MS);
    let old = &before[t0 - 10 * MS..];
    let new = &after[10 * MS..];
    let steady = max_step(old).max(max_step(new));
    let joined = [&before[t0 - 1..], &first, &rest, &after[..1]].concat();
    let step = max_step(&joined);
    assert!(step <= 1.25 * steady + 1e-4, "{step} vs {steady}");
    assert!(
        (peak(new) - peak(old)).abs() > 0.03 * peak(old),
        "the new values play: {} vs {}",
        peak(new),
        peak(old)
    );
}

/// A stereo stage with its line worker renders exactly as one inline,
/// before, during (the copy is refused, the channel renders inline) and
/// after a live swap (the job plays the new revision's copy).
#[test]
fn worker_and_inline_render_identically_across_a_live_swap() {
    let _registry = registry();
    let (pool, _armed, _release) = pausable_pool();
    let rate = 48_000.0;
    let policy = CircuitPolicy::custom(CircuitSolverRate::Standard, rate).unwrap();
    let wired = LoadRef::Resistor { ohm: LOAD_OHM };
    let base = deck(27e3);
    let ready = verdict(&base, &load(), policy.solver_hz).unwrap();
    let stage = |device: &str| {
        let mut s =
            CircuitStage::from_ready(device, &base, &ready, policy, &wired, rate, 2).unwrap();
        s.share_counts(&Arc::new(CircuitCounts::default()));
        s
    };
    let devices = ["live-worker", "live-inline"];
    let (mut worker, mut inline) = (stage(devices[0]), stage(devices[1]));
    let len = 256;
    worker.attach_independent_line_worker(&pool, len);
    let peak_v = base.input().peak_v;
    let w = TAU * 1000.0 / rate;
    for block in 0..60 {
        if block == 10 {
            for device in devices {
                assert_eq!(offer(device, &deck(15e3), false, 1).unwrap().lanes, 2);
            }
        }
        let t0 = block * len;
        let tone = |phase: f64| {
            (t0..t0 + len)
                .map(|t| 0.5 * peak_v * (w * t as f64 + phase).sin())
                .collect::<Vec<_>>()
        };
        let (mut left, mut right) = (tone(0.0), tone(1.2));
        let (mut reference_l, mut reference_r) = (left.clone(), right.clone());
        worker.process(&mut [&mut left, &mut right]);
        inline.process_with_circuit_workers(&mut [&mut reference_l, &mut reference_r], false);
        assert_eq!(left, reference_l, "block {block}");
        assert_eq!(right, reference_r, "block {block}");
    }
    assert_eq!(worker.custom_revisions(), [1, 1]);
    assert_eq!(inline.custom_revisions(), [1, 1]);
    assert_eq!(worker.line_job_custom_revision(), Some(1));
}

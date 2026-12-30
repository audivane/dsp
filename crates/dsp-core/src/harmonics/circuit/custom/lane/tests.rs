//! The lane's trial validation, fault kinds, credit and the no-limit
//! specialisation.

use super::super::reference::archetype;
use super::super::{TerminalLoad, bjt, compile, fixtures};
use super::*;

fn stock(c: &Compiled) -> Box<StockLane> {
    let LaneBackend::Stock(lane) = Lane::new(c).backend else {
        panic!("expected stock DK")
    };
    lane
}

fn otl() -> Compiled {
    let load = TerminalLoad::Curve(archetype("headphone_dynamic_300").unwrap());
    compile(&fixtures::otl().unwrap(), &load, 192e3).unwrap()
}

/// Corrupt committed load history is refused explicitly (not read as a
/// zero source), marked a runaway, and changes nothing; restoring the
/// rest state recovers.
#[test]
fn corrupt_load_history_is_a_runaway_and_commits_nothing() {
    let c = otl();
    let mut lane = stock(&c);
    for t in 0..64 {
        lane.tick(0.1 * (t as f64 * 0.03).sin());
    }
    let n = lane.state_len();
    let mut x = vec![0.0; n];
    lane.read_state(&mut x);
    let ns = lane.dk.reactives();
    assert!(lane.load.flat_len() > 1, "the curve load has sections");
    x[ns + 1] = f64::NAN;
    lane.write_state(&x);
    let y = lane.output();
    let tick = lane.tick(0.1);
    assert_eq!(tick.kind, TickKind::Runaway, "{tick:?}");
    assert_eq!(tick.reason, Some(Invalid::History));
    assert_eq!((tick.out, lane.output()), (None, y));
    assert_eq!(lane.stats.runaway, 1);
    lane.restore();
    assert_eq!(lane.tick(0.0).kind, TickKind::Full);
}

/// A trial whose advanced load state is not finite is refused before it
/// commits: the history going in is finite but the section update
/// overflows.
#[test]
fn a_trial_with_an_overflowing_load_is_refused() {
    let c = otl();
    let mut lane = stock(&c);
    let ns = lane.dk.reactives();
    let n = lane.state_len();
    let mut x = vec![0.0; n];
    lane.read_state(&mut x);
    // A section current near the largest float: the history stays finite
    // (scaled by the section's weight) but the next update overflows, or
    // the history itself overflows. Either way nothing commits.
    for j in 1..lane.load.flat_len() {
        x[ns + j] = f64::MAX / 2.0;
    }
    lane.write_state(&x);
    let before: Vec<f64> = (0..lane.load.flat_len())
        .map(|j| lane.load.flat(j))
        .collect();
    let tick = lane.tick(0.0);
    assert!(tick.out.is_none(), "{tick:?}");
    assert!(
        matches!(
            tick.reason,
            Some(Invalid::History | Invalid::Load | Invalid::Output | Invalid::Port)
        ),
        "{tick:?}"
    );
    let after: Vec<f64> = (0..lane.load.flat_len())
        .map(|j| lane.load.flat(j))
        .collect();
    assert_eq!(before, after);
    assert!(after.iter().all(|x| x.is_finite()));
}

/// Only decks with limiting parts run the limiting hook, and the
/// specialisation without it is bit-identical.
#[test]
fn the_no_limit_specialisation_is_exact() {
    let c = otl();
    let follower = compile(
        &bjt::fixtures::follower().unwrap(),
        &TerminalLoad::Resistor(8.0),
        192e3,
    )
    .unwrap();
    assert!(!stock(&c).limits);
    assert!(stock(&follower).limits);
    let mut plain = stock(&c);
    let mut hooked = stock(&c);
    hooked.limits = true;
    let w = std::f64::consts::TAU * 3000.0 / 192e3;
    for t in 0..20_000 {
        let x = 0.7 * (w * t as f64).sin() + if t % 5000 == 0 { 1.0 } else { 0.0 };
        let (a, b) = (plain.tick(x), hooked.tick(x));
        assert_eq!(a.out.map(f64::to_bits), b.out.map(f64::to_bits), "{t}");
        assert_eq!(a.evals, b.evals, "{t}");
    }
}

#[test]
fn dk_nonfinite_trial_is_not_iteration_exhaustion_even_on_the_last_evaluation() {
    let c = otl();
    for (full, pair, expected) in [(1, 0, TickKind::Failed), (0, 2, TickKind::Runaway)] {
        let mut lane = stock(&c);
        lane.tick_evals = full;
        lane.pair_evals = pair;
        for j in 0..lane.dk.reactives() {
            lane.dk.set_reactive(j, f64::NAN, 0.);
        }
        let tick = lane.tick(0.1);
        assert_eq!(tick.kind, expected);
        assert_eq!(tick.invalid, 1);
        assert_eq!(tick.reason, Some(Invalid::Numerical));
    }
}

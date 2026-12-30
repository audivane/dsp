use super::super::{Lane, compile, offline::Renderer, text::parse_expert};
use super::*;
use audivane_protocol::CustomCircuitExpert;

const BANK: &str = include_str!("../../../../../tests/fixtures/expert-bank.txt");

fn bank() -> Deck {
    parse_expert(BANK, CustomCircuitExpert::Full).unwrap().deck
}

#[test]
fn sparse_output_matches_dense_reference_at_both_rates() {
    let deck = bank();
    let load = TerminalLoad::Resistor(8.);
    for rate in [176_400., 192_000.] {
        let c = compile(&deck, &load, rate).unwrap();
        assert!(c.uses_sparse());
        assert_eq!(c.operating_point().0.len(), 24);
        let mut reference = Renderer::new(&deck, &load, rate, &|| false).unwrap();
        let mut lane = Lane::new(&c);
        for i in 0..1024 {
            let x = 1.5 * (i as f64 * 0.025).sin();
            let expected = reference.tick(x).unwrap();
            let y = lane.tick(x).out.unwrap();
            assert!(
                (y - expected).abs() < 2e-5,
                "rate={rate} i={i} {y} vs {expected}"
            );
        }
    }
}

#[test]
fn failed_trials_leave_sparse_state_intact_and_copy_preserves_the_predictor() {
    let c = compile(&bank(), &TerminalLoad::Resistor(8.), 192e3).unwrap();
    let mut a = Lane::new(&c);
    for i in 0..64 {
        a.tick(i as f64 * 0.012).out.unwrap();
    }
    let mut b = Lane::new(&c);
    b.copy_state_from(&a);
    let mut state = vec![0.; a.state_len()];
    a.read_state(&mut state);
    let y = a.output();
    a = a.with_caps(0, 0);
    assert_eq!(a.tick(1.).kind, TickKind::Failed);
    assert_eq!(a.output(), y);
    let mut after = vec![0.; a.state_len()];
    a.read_state(&mut after);
    assert_eq!(state, after);
    a = a.with_caps(TICK_EVALS, PAIR_EVALS);
    for i in 0..32 {
        let x = i as f64 * -0.011;
        assert_eq!(a.tick(x).out, b.tick(x).out);
    }
    a.reset();
    assert_eq!(a.output(), c.rest_out);
    let mut retry = Lane::new(&c).with_caps(0, PAIR_EVALS);
    assert_eq!(retry.tick(0.01).kind, TickKind::Half);
}

#[test]
fn stiff_common_mode_step_requires_a_voltage_correction() {
    let mut text = String::from(
        ".in in 100k 1\n.out out line 1\nR1 in out 220k\nR2 a 0 47k\nV1 vp 0 dc 10\nD1 a vp silicon\n",
    );
    for i in 1..=9 {
        text.push_str(&format!("C{i} out a 10m\n"));
    }
    text.push_str(".end\n");
    let deck = parse_expert(&text, CustomCircuitExpert::Full).unwrap().deck;
    let load = TerminalLoad::Resistor(47_000.);
    let compiled = compile(&deck, &load, 192e3).unwrap();
    assert!(compiled.uses_sparse());
    let mut reference = Renderer::new(&deck, &load, 192e3, &|| false).unwrap();
    let expected = reference.tick(1.).unwrap();
    // On the first step the capacitor bank effectively shorts the two
    // 47k loads together behind the 220k series resistor.
    assert!((expected - 23.5 / 243.5).abs() < 1e-6, "{expected}");
    for linearization in [false, true] {
        let mut lane = Lane::new(&compiled);
        if linearization {
            lane.offline(200, 1e-13);
        }
        let tick = lane.tick(1.);
        assert!(tick.evals > 1);
        assert!(
            (tick.out.unwrap() - expected).abs() < 1e-6,
            "{tick:?} vs {expected}"
        );
    }
}

#[test]
fn second_half_failure_rolls_back_the_accepted_first_half() {
    let c = SparseCompiled::compile(
        &bank(),
        &TerminalLoad::Resistor(8.),
        192e3,
        Deadline::new(60., None),
    )
    .unwrap();
    let mut lane = SparseLane::new(&c);
    let mut control = lane.clone();
    // Determine the exact cost of the midpoint, then leave just one
    // evaluation for the second solve, which cannot reach the new endpoint.
    let mut midpoint = lane.half.clone();
    midpoint.copy_state_from(&lane.full);
    let (cost, result) = midpoint.solve(
        0.25,
        lane.fit_half.history(&lane.load),
        1.,
        &mut lane.devices.clone(),
        PAIR_EVALS,
    );
    assert!(result.is_ok());
    lane.set_caps(0, cost + 1);
    let tick = lane.tick(0.5);
    assert_eq!(tick.kind, TickKind::Failed);
    assert_eq!(tick.evals, cost + 1);
    assert_eq!(lane.half.port_v, midpoint.port_v);
    assert_ne!(lane.half.port_v, lane.full.port_v);
    assert_eq!(lane.devices, control.devices);
    assert_eq!(lane.load, control.load);
    assert_eq!(lane.output(), control.output());
    lane.set_caps(TICK_EVALS, PAIR_EVALS);
    for i in 1..=32 {
        let x = i as f64 * 0.01;
        assert_eq!(lane.tick(x), control.tick(x));
    }
}

#[test]
fn internal_supernode_histories_cannot_erase_a_small_input_current() {
    let mut text = String::from(
        ".in in 100k 1\n.out out line 1\nR1 in out 220k\nV1 a out dc 10\nD1 out a silicon\n",
    );
    for i in 1..=9 {
        text.push_str(&format!("C{i} a out 10m\n"));
    }
    text.push_str(".end\n");
    let deck = parse_expert(&text, CustomCircuitExpert::Full).unwrap().deck;
    let c = SparseCompiled::compile(
        &deck,
        &TerminalLoad::Resistor(47_000.),
        192e3,
        Deadline::new(60., None),
    )
    .unwrap();
    let mut lane = SparseLane::new(&c);
    // Each history is 38,400 A, the injected signal only 4.55 pA.
    // The voltage source fixes all branch voltages, so only the external
    // load and series resistor can affect the output.
    for input in [1e-6, -1e-6, 0.5, 0.] {
        let expected = input * 47. / 267.;
        let actual = lane.tick(input).out.unwrap();
        assert!((actual - expected).abs() < 1e-12, "{actual} vs {expected}");
        assert_eq!(lane.full.react.len(), 9);
        for branch in &lane.full.react {
            assert_eq!(branch.v, 10.);
            assert_eq!(branch.i, 0.);
        }
    }
}

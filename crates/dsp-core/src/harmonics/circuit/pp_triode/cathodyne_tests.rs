use super::*;

const CONFIG: PpTriodeCircuit = PpTriodeCircuit {
    phase_splitter: PpPhaseSplitter::Cathodyne,
    ..PP_TRIODE_REFERENCE
};

fn build() -> Amp {
    Amp::new(
        &CONFIG,
        &Load::from_ref(&audivane_protocol::LoadRef::Resistor { ohm: 8.0 }).unwrap(),
        48_000.0,
    )
    .unwrap()
}

#[test]
fn dc_feeds_and_opposite_small_signal_swings() {
    let mut amp = build();
    let dk = &amp.full.dk;
    let rail = amp.supply_voltage();
    assert!((340.0..355.0).contains(&rail));
    assert!((-4.0..-3.0).contains(&dk.port_voltage(2)));
    let cathode = dk.port_voltage(1) - dk.port_voltage(0) - dk.port_voltage(2);
    assert!((110.0..120.0).contains(&cathode));
    assert!((rail - dk.port_voltage(3) - 2.0 * cathode).abs() < 1e-4);
    let idle = HIGH_MU.ip(dk.port_voltage(0), dk.port_voltage(1)).0
        + MEDIUM_MU.ip(dk.port_voltage(2), dk.port_voltage(3)).0
        + LOW_MU_POWER.ip(dk.port_voltage(4), dk.port_voltage(6)).0
        + LOW_MU_POWER.ip(dk.port_voltage(5), dk.port_voltage(7)).0;
    assert!((idle - amp.idle_supply_draw()).abs() < 1e-7);
    for grid in [4, 5] {
        assert!((dk.port_voltage(grid) - CONFIG.bias_v).abs() < 1e-6);
    }
    let mut peak = 0.0_f64;
    for s in 0..4800 {
        let x = 0.001 * (TAU * s as f64 / 48.0).sin();
        amp.tick_with_rail(x, 1, ITER, 3 * ITER, Some(rail))
            .0
            .unwrap();
        if s >= 3840 {
            let [left, right] = [4, 5].map(|g| amp.full.dk.port_voltage(g) - CONFIG.bias_v);
            peak = peak.max(left.abs());
            assert!((left + right).abs() < 1e-6);
        }
    }
    assert!((peak - 0.001 * CONFIG.drive_v).abs() < 0.0002);
}

#[test]
fn splitter_compresses_before_input_grid_conduction() {
    let amp = build();
    for level in [0.8, 1.0] {
        let mut a = amp.clone();
        let mut sum = [0.0; 2];
        let mut peak = [-f64::INFINITY; 2];
        for s in 0..4800 {
            let (si, co) = (TAU * s as f64 / 48.0).sin_cos();
            let y = a.tick(si * level, 1, ITER, 3 * ITER).0.unwrap();
            if s >= 3840 {
                sum[0] += si * y;
                sum[1] += co * y;
                for (index, v) in peak.iter_mut().enumerate() {
                    *v = v.max(a.full.dk.port_voltage(2 * index));
                }
            }
        }
        let compression = -20.0 * (sum[0].hypot(sum[1]) / 480.0 / level).log10();
        assert_eq!(compression > 0.5, level == 1.0, "{compression} dB");
        assert!(peak[0] < HIGH_MU.vg0 && peak[1] > MEDIUM_MU.vg0);
    }
}

#[test]
fn overload_matches_dense_and_recovery_preserves_live_supply() {
    let mut amp = build();
    let rest = amp.snapshot();
    let mut dense = amp.clone();
    for solver in std::iter::once(&mut dense.full)
        .chain(&mut dense.subs)
        .chain(&mut dense.supers)
    {
        assert!(solver.triangular);
        solver.triangular = false;
    }
    let mut conducted = false;
    for s in 0..4800 {
        let x = 4.0 * (TAU * s as f64 / 48.0).sin();
        let lag = if s % 257 == 0 { 3 } else { 1 };
        let y = amp.tick(x, lag, ITER, 3 * ITER).0.unwrap();
        let reference = dense.tick(x, lag, ITER, 3 * ITER).0.unwrap();
        assert!(
            (y - reference).abs() < 1e-7,
            "sample {s}: {y} vs {reference}"
        );
        conducted |= amp.full.dk.port_voltage(4) > LOW_MU_POWER.vg0;
    }
    assert!(conducted);
    let live = amp.supply.history_bits();
    assert_ne!(live, rest.supply.history_bits());
    assert!(amp.tick(1.0, 1, 0, 0).0.is_none());
    let held = amp.supply.history_bits();
    amp.recover_signal(&rest);
    assert_eq!(held, amp.supply.history_bits());
    assert_eq!(amp.last_supply_draw, rest.last_supply_draw);
    amp.restore(&rest);
    assert_eq!(amp.supply.history_bits(), rest.supply.history_bits());
    assert!(amp.tick(0.0, 1, ITER, 3 * ITER).0.unwrap().abs() < 1e-6);
}

#[test]
fn stereo_worker_matches_inline_across_partial_blocks() {
    use super::super::{CircuitStage, HarmonicsCircuit};
    use crate::chain::workers::LanePool;
    use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};
    let circuit = HarmonicsCircuit {
        solver_rate: CircuitSolverRate::Standard,
        line_input: None,
        input_network: None,
        model: CircuitModel::PpTriode(CONFIG),
    };
    let mut inline = CircuitStage::new_wired(
        &circuit,
        &LoadRef::Resistor { ohm: 8.0 },
        None,
        None,
        48_000.0,
        2,
        2,
    )
    .unwrap();
    let mut worker = inline.clone();
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(5)));
    worker.attach_feedback_worker(&pool);
    for block in 0..12 {
        let mut signal = [0.0, 1.25].map(|phase| {
            std::array::from_fn::<_, 131, _>(|s| {
                1.5 * (TAU * (block * 131 + s) as f64 / 48.0 + phase).sin()
            })
        });
        let mut work = signal;
        let [l, r] = &mut signal;
        inline.process(&mut [l, r]);
        let [l, r] = &mut work;
        worker.process(&mut [l, r]);
        assert_eq!(signal, work);
    }
    #[cfg(feature = "test-worker-sync")]
    assert!(
        pool.stats()
            .test_feedback_replies
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    );
}

#[test]
fn block_step_matches_dense_with_grid_current_and_checks_isolation() {
    let (net, _) = netlist(&CONFIG, 350.0, 1.0 / (8.0 * 186.0));
    for rate in [192_000.0, 768_000.0] {
        for factor in [0.25, 0.5, 1.0, 2.0, 3.0, 4.0] {
            let dk = Dk::new(&net, factor / rate, Integrator::Trapezoidal).unwrap();
            let mut km = *dk.port_map();
            assert!(isolated_power(&km, 6));
            for grid in [0.0, 0.002] {
                let mut jd = [0.0001; MAXK];
                jd[4] = grid;
                jd[5] = grid * 0.5;
                let mut jo = [0.0; MAXOFF];
                jo[..4].copy_from_slice(&[0.002, 0.001, 0.004, 0.0044]);
                let mut dense = [0.7, 2.0, 1.0, -10.0, 8.0, -4.0, -15.0, 20.0, 17.0];
                let mut block = dense;
                assert!(dense_step(&km, &jd, &jo, &mut dense, &CATHODYNE_PORTS));
                assert!(cathodyne_step(&km, &jd, &jo, &mut block));
                for (a, b) in block.into_iter().zip(dense) {
                    assert!((a - b).abs() < 1e-10 * (1.0 + b.abs()), "{a} vs {b}");
                }
            }
            km[5][6] = 1e-15;
            assert!(!isolated_power(&km, 6));
        }
    }
}

fn assert_same_state(a: &Amp, b: &Amp) {
    assert_eq!(a.dev.splitter, b.dev.splitter);
    assert_eq!(a.dev.flux, b.dev.flux);
    assert_eq!(a.load, b.load);
    assert_eq!(a.supply.history_bits(), b.supply.history_bits());
    assert_eq!(a.last_supply_draw, b.last_supply_draw);
    assert_eq!((a.v_prev, a.y), (b.v_prev, b.y));
    for j in 0..a.full.dk.reactives() {
        assert_eq!(a.full.dk.reactive(j), b.full.dk.reactive(j));
    }
    for j in 0..2 * a.dev.offdiag().len() + 1 {
        assert_eq!(a.full.dk.port_voltage(j), b.full.dk.port_voltage(j));
    }
}

#[test]
fn different_splitters_reject_snapshots_and_lane_copies_before_mutation() {
    let mut cathodyne = build();
    let long_tail = Amp::new(
        &PP_TRIODE_REFERENCE,
        &Load::from_ref(&audivane_protocol::LoadRef::Resistor { ohm: 8.0 }).unwrap(),
        48_000.0,
    )
    .unwrap();
    cathodyne.tick(0.7, 1, ITER, 3 * ITER).0.unwrap();
    for (a, b) in [(&cathodyne, &long_tail), (&long_tail, &cathodyne)] {
        let mut target = a.clone();
        let other = b.snapshot();
        target.restore(&other);
        assert_same_state(&target, a);
        target.recover_signal(&other);
        assert_same_state(&target, a);
        target.copy_signal_state(b);
        assert_same_state(&target, a);
    }
}

#[test]
fn exhausted_budget_after_first_half_does_not_commit_partial_state() {
    let mut amp = build();
    let mut before = amp.clone();
    let mut half = amp.clone();
    let mut out = [0.0; O_COUNT];
    // Measure exactly the first half's budget with the same half-step solver.
    let (budget, ok) = half.retry(0, 1, 0.2, ITER, ITER, &mut out);
    assert!(ok);
    assert_ne!(half.dev.flux, amp.dev.flux);
    assert_eq!(
        amp.retry(0, 2, 0.4, ITER, budget, &mut out),
        (budget, false)
    );
    assert_eq!(amp.subs[0].dk.port_voltage(8), half.full.dk.port_voltage(8));
    assert_same_state(&amp, &before);
    assert_eq!(
        amp.tick(0.3, 1, ITER, 3 * ITER),
        before.tick(0.3, 1, ITER, 3 * ITER)
    );
    assert_same_state(&amp, &before);
}

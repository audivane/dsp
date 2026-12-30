#![cfg(all(feature = "coupled-fit", not(target_family = "wasm")))]

use audivane_dsp_core::Stage;
use audivane_dsp_core::coupled_fit::{CoupledFit, Fault};
use serde_json::{Value, json};

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

fn impulse(len: usize, pos: usize) -> Vec<f64> {
    let mut ir = vec![0.; len];
    ir[pos] = 1.;
    ir
}

fn fixture() -> Value {
    let ir = impulse(16512, 128);
    let mode = json!({
        "gain": [1,0], "feedback": [0,0],
        "inputs": [[1,0],[0,0],[0,0]],
        "outputs": [[1,0],[0,0],[0,0],[0,0],[0,0]]
    });
    let mut pair = mode.clone();
    pair["gain"] = json!([0, 0]);
    pair["feedback"] = json!([0.95, 0.1]);
    json!({
        "version": "coupled-fit-1", "rate":48000, "peak":0.5,
        "fir":{"woofer":ir,"tweeter":ir,"volts":ir},
        "weights":{"woofer":vec![0.;19]},
        "modes":[mode,pair], "feed":[0,1,0]
    })
}

fn load(p: &Value) -> CoupledFit {
    CoupledFit::from_json(&serde_json::to_vec(p).unwrap()).unwrap()
}

#[test]
fn cold_start_and_precursor_are_aligned() {
    // An input at frame 128 contributes to frame 0 via the first FIR tap.
    // An input at frame 0 must never prime the driver on negative-time taps.
    let mut p = fixture();
    p["fir"]["woofer"][0] = json!(0.125);
    p["fir"]["volts"][127] = json!(1);
    p["weights"]["woofer"][17] = json!(1); // force = current squared
    let mut stage = load(&p);
    assert_eq!(stage.latency_frames(), 128);
    let mut left = [0.; 512];
    let mut right = left;
    left[0] = 0.5;
    left[128] = 0.25;
    stage.process(&mut [&mut left, &mut right]);
    assert_eq!(&left[..128], &[0.; 128]);
    assert!((left[128] - (0.5 + 0.125 * 0.25 + 0.25)).abs() < 1e-12);
    assert!((left[129] - 0.25).abs() < 1e-12);
    assert_eq!(right, [0.; 512]);
    assert_eq!(stage.fault(), None);
}

fn two_way() -> Value {
    let mut p = fixture();
    p["low"] = json!(impulse(16384, 0));
    p["weights"]["tweeter"] = json!(vec![0; 7]);
    p["room"] = json!({
        "woofer":[[1], [2]],
        "tweeter":[impulse(513,64), impulse(513,512)]
    });
    p
}

#[test]
fn driver_gains_scale_only_the_final_pressure_and_survive_reset() {
    let mut p = two_way();
    p["weights"]["woofer"][17] = json!(1);
    let mut stage = load(&p);
    stage.set_driver_gains(-20., 6.).unwrap();
    assert!(stage.set_driver_gains(0., 6.01).is_err());
    stage.reset();
    let mut left = [0.; 1024];
    left[0] = 0.5;
    let mut right = left;
    stage.process(&mut [&mut left, &mut right]);
    // Quiet pressure plus the nonlinear current-squared residual.
    assert!((left[128] - 0.1 * (0.5 + 0.25)).abs() < 1e-12);
    assert!((right[128] - 2. * left[128]).abs() < 1e-12);
    let high = 0.5 * audivane_dsp_core::math::db::db_to_lin(6.);
    assert!((left[192] - high).abs() < 1e-12);
    assert!((right[640] - high).abs() < 1e-12);
    assert!(load(&fixture()).set_driver_gains(0., -1.).is_err());
}

#[test]
fn independent_room_paths_and_partition_boundary() {
    let mut stage = load(&two_way());
    let mut left = [0.; 1024];
    left[0] = 0.5;
    let mut right = left;
    stage.process(&mut [&mut left, &mut right]);
    for k in 0..left.len() {
        let l = if [128, 192].contains(&k) { 0.5 } else { 0. };
        let r = match k {
            128 => 1.,
            640 => 0.5,
            _ => 0.,
        };
        assert!((left[k] - l).abs() < 1e-12 && (right[k] - r).abs() < 1e-12);
    }
}

#[test]
fn streaming_and_reset_preserve_long_history_without_heap_operations() {
    let mut p = two_way();
    p["weights"]["woofer"] = json!(vec![0.125; 20]);
    p["weights"]["tweeter"] = json!(vec![-0.25; 7]);
    p["modes"][1]["gain"] = json!([0.125, 0.01]);
    p["modes"][1]["outputs"] = json!([[0.1, 0], [0.003, 0], [1, 0], [0.02, 0], [0.5, 0]]);
    p["modes"]
        .as_array_mut()
        .unwrap()
        .push(fixture()["modes"][1].clone());
    p["fir"]["woofer"][16511] = json!(-0.25);
    let mut stage = load(&p);
    let input: Vec<_> = (0..34567).map(|k| (k as f64 * 0.01).sin() * 0.25).collect();
    let (mut a, mut b) = (input.clone(), vec![0.; input.len()]);
    let (mut c, mut d) = (a.clone(), b.clone());
    no_alloc::arm();
    stage.process(&mut [&mut a, &mut b]);
    stage.reset();
    let mut pos = 0;
    for n in [0, 1, 127, 2, 64, 1025, 13, 37].into_iter().cycle() {
        let end = (pos + n).min(c.len());
        stage.process(&mut [&mut c[pos..end], &mut d[pos..end]]);
        pos = end;
        if end == c.len() {
            break;
        }
    }
    let ops = no_alloc::disarm();
    assert_eq!(ops, 0);
    assert_eq!(stage.fault(), None);
    assert_eq!(a, c);
    assert_eq!(b, d);
    assert!(a.iter().any(|x| x.abs() > 0.1));
    assert!(b.iter().all(|&x| x == 0.));
}

#[test]
fn faults_mute_at_the_bad_frame_until_reset() {
    let mut stage = load(&fixture());
    for (bad, fault) in [
        (f64::INFINITY, Fault::NonfiniteInput),
        (f64::NAN, Fault::NonfiniteInput),
        (-0.501, Fault::PeakExceeded),
    ] {
        let mut left = [0.5; 512];
        let mut right = left;
        right[333] = bad;
        no_alloc::arm();
        stage.process(&mut [&mut left, &mut right]);
        let ops = no_alloc::disarm();
        assert_eq!(ops, 0);
        assert_eq!(stage.fault(), Some(fault));
        assert!((left[332] - 0.5).abs() < 1e-12);
        assert!(left[333..].iter().chain(&right[333..]).all(|&x| x == 0.));
        stage.process(&mut [&mut left, &mut right]);
        assert_eq!(left, [0.; 512]);
        stage.reset();
        assert_eq!(stage.fault(), None);
    }
    let mut p = fixture();
    p["feed"][1] = json!(1e308);
    p["weights"]["woofer"][17] = json!(10);
    let mut stage = load(&p);
    let mut left = [0.5; 512];
    let mut right = left;
    stage.process(&mut [&mut left, &mut right]);
    assert_eq!(stage.fault(), Some(Fault::NonfiniteOutput));
    assert_eq!(left, [0.; 512]);
    assert_eq!(right, left);
}

#[test]
fn rejects_incompatible_profiles_before_playback() {
    for (path, bad) in [
        ("/version", json!("coupled-fit-2")),
        ("/rate", json!(44100)),
        ("/peak", json!(0)),
        ("/fir/volts", json!([])),
        ("/weights/woofer", json!([])),
        ("/modes/0/feedback", json!([1, 0])),
        ("/modes/1/feedback", json!([0, 0])),
        ("/low", json!(null)),
        ("/room/woofer/0", json!([])),
    ] {
        let mut p = two_way();
        *p.pointer_mut(path).unwrap() = bad;
        assert!(
            CoupledFit::from_json(&serde_json::to_vec(&p).unwrap()).is_err(),
            "{path}"
        );
    }
}

#[test]
fn finite_drain_at_a_partial_block_ends_excitation_but_keeps_driver_history() {
    let mut p = fixture();
    p["fir"]["woofer"][127] = json!(1);
    p["weights"]["woofer"][4] = json!(1); // squared bass
    p["weights"]["woofer"][17] = json!(1); // force = current squared
    let mut stage = load(&p);
    for drain in [true, false] {
        stage.reset();
        let mut left = [0.; 17];
        let mut right = left;
        left[16] = 0.5;
        stage.process(&mut [&mut left, &mut right]);
        assert_eq!(left, [0.; 17]);
        let mut out = [[0.; 128]; 2];
        no_alloc::arm();
        if drain {
            stage.drain(&mut out);
        } else {
            let [l, r] = &mut out;
            stage.process(&mut [l, r]);
        }
        let ops = no_alloc::disarm();
        assert_eq!(ops, 0);
        assert_eq!(stage.fault(), None);
        let b = 0.5 * (1.0 - (-std::f64::consts::TAU * 100.0 / 48000.0).exp());
        let end = if drain { 0.75 } else { 0.75 + b * b };
        assert_eq!(out[1], [0.; 128]);
        assert!((out[0][126] - 0.5).abs() < 1e-12);
        assert!((out[0][127] - end).abs() < 1e-12);
    }
}

#[test]
fn malformed_layout_latches_a_stereo_mute() {
    let mut stage = load(&fixture());
    let mut left = [0.25; 7];
    let mut right = [0.125; 8];
    stage.process(&mut [&mut left]);
    assert_eq!(stage.fault(), Some(Fault::InvalidLayout));
    assert_eq!(left, [0.; 7]);
    stage.reset();
    left.fill(0.5);
    stage.process(&mut [&mut left, &mut right]);
    assert_eq!(stage.fault(), Some(Fault::InvalidLayout));
    assert_eq!(left, [0.; 7]);
    assert_eq!(right, [0.; 8]);
}

fn convolve_ref(input: &[f64], ir: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0; input.len()];
    for (n, y) in out.iter_mut().enumerate() {
        let taps = ir.len().min(n + 1);
        let mut sum = 0.0;
        for (k, &h) in ir[..taps].iter().enumerate() {
            sum += h * input[n - k];
        }
        *y = sum;
    }
    out
}

fn process_chunks(stage: &mut CoupledFit, left: &mut [f64], right: &mut [f64], chunks: &[usize]) {
    let mut pos = 0;
    for &n in chunks.iter().cycle() {
        let end = (pos + n).min(left.len());
        stage.process(&mut [&mut left[pos..end], &mut right[pos..end]]);
        pos = end;
        if end == left.len() {
            break;
        }
    }
}

#[test]
fn woofer_only_skips_room_treble_path_while_preserving_output_and_validation() {
    let mut base = fixture();
    base["weights"]["woofer"] = json!(vec![0.125; 19]);
    base["modes"][1]["gain"] = json!([0.1, 0.02]);
    base["modes"][1]["outputs"] = json!([[0.1, 0], [0.003, 0], [1, 0], [0.02, 0], [0.5, 0]]);
    base["fir"]["woofer"][0] = json!(0.05);
    base["fir"]["woofer"][17] = json!(-0.02);
    base["fir"]["woofer"][250] = json!(0.1);
    base["fir"]["volts"][0] = json!(0.04);

    let mut room_w_l = vec![0.0; 200];
    room_w_l[64] = 0.75;
    room_w_l[130] = -0.25;
    let mut room_w_r = vec![0.0; 200];
    room_w_r[0] = 0.5;
    room_w_r[12] = 0.25;
    room_w_r[80] = -0.125;

    let mut p_small = base.clone();
    p_small["room"] = json!({
        "woofer": [room_w_l, room_w_r],
        "tweeter": [[1.0], [1.0]],
    });

    let mut bad = p_small.clone();
    bad["room"]["tweeter"][1] = json!([]);
    assert!(CoupledFit::from_json(&serde_json::to_vec(&bad).unwrap()).is_err());

    let mut loud_t_l = vec![0.0; 4096];
    loud_t_l[0] = 100.0;
    loud_t_l[64] = -50.0;
    loud_t_l[1024] = 25.0;
    let mut loud_t_r = vec![0.0; 4096];
    loud_t_r[5] = -75.0;
    loud_t_r[512] = 40.0;
    let mut p_large = p_small.clone();
    p_large["room"]["tweeter"] = json!([loud_t_l, loud_t_r]);

    let mut stage_small = load(&p_small);
    let mut stage_large = load(&p_large);

    let in_l: Vec<_> = (0..1024).map(|k| (k as f64 * 0.03).sin() * 0.25).collect();
    let in_r: Vec<_> = (0..1024)
        .map(|k| (k as f64 * 0.05 + 0.7).cos() * 0.2)
        .collect();
    let (mut l1, mut r1) = (in_l.clone(), in_r.clone());
    let (mut l2, mut r2) = (in_l, in_r);
    let mut drain1 = [[0.0; 128]; 2];
    let mut drain2 = [[0.0; 128]; 2];

    no_alloc::arm();
    process_chunks(&mut stage_small, &mut l1, &mut r1, &[1, 13, 64, 37, 127, 2]);
    stage_small.drain(&mut drain1);
    process_chunks(&mut stage_large, &mut l2, &mut r2, &[1, 13, 64, 37, 127, 2]);
    stage_large.drain(&mut drain2);
    let ops = no_alloc::disarm();

    assert_eq!(ops, 0);
    assert_eq!(stage_small.fault(), None);
    assert_eq!(stage_large.fault(), None);
    assert_eq!(l1, l2);
    assert_eq!(r1, r2);
    assert_eq!(drain1, drain2);
    assert!(l1.iter().any(|x| x.abs() > 0.02));
    assert!(r1.iter().any(|x| x.abs() > 0.02));
}

#[test]
fn zero_direct_head_preserves_exact_tail_latency_and_chunk_equivalence() {
    let mut fir_woofer = vec![0.0; 16512];
    fir_woofer[64] = 0.25;
    fir_woofer[65] = -0.125;
    fir_woofer[128] = 1.0;
    fir_woofer[195] = 0.375;

    let mut fir_tweeter = vec![0.0; 16512];
    fir_tweeter[128] = 0.5;
    fir_tweeter[260] = -0.25;

    let mut room_w_l = vec![0.0; 256];
    room_w_l[64] = 1.0;
    room_w_l[193] = -0.5;

    let mut room_w_r = vec![0.0; 256];
    room_w_r[0] = 0.5;
    room_w_r[17] = -0.25;
    room_w_r[70] = 0.75;

    let mut room_t_l = vec![0.0; 320];
    room_t_l[65] = 0.5;
    room_t_l[300] = 0.25;
    let room_t_r = vec![0.0; 100];

    let mut p = two_way();
    p["fir"]["woofer"] = json!(fir_woofer);
    p["fir"]["tweeter"] = json!(fir_tweeter);
    p["room"] = json!({
        "woofer": [room_w_l, room_w_r],
        "tweeter": [room_t_l, room_t_r],
    });

    let mut in_l = vec![0.0; 700];
    let mut in_r = vec![0.0; 700];
    in_l[0] = 0.4;
    in_r[0] = -0.3;
    for k in 10..700 {
        in_l[k] = (k as f64 * 0.041).sin() * 0.2;
        in_r[k] = (k as f64 * 0.029 + 0.5).cos() * 0.15;
    }

    let mut ext_l = in_l.clone();
    ext_l.extend(std::iter::repeat_n(0.0, 128));
    let mut ext_r = in_r.clone();
    ext_r.extend(std::iter::repeat_n(0.0, 128));

    let mut ref_wl = convolve_ref(&ext_l, &fir_woofer);
    let mut ref_wr = convolve_ref(&ext_r, &fir_woofer);
    let mut ref_tl = convolve_ref(&ext_l, &fir_tweeter);
    let mut ref_tr = convolve_ref(&ext_r, &fir_tweeter);
    for row in [&mut ref_wl, &mut ref_wr, &mut ref_tl, &mut ref_tr] {
        row[..128].fill(0.0);
    }
    let ref_wl = convolve_ref(&ref_wl, &room_w_l);
    let ref_wr = convolve_ref(&ref_wr, &room_w_r);
    let ref_tl = convolve_ref(&ref_tl, &room_t_l);
    let ref_tr = convolve_ref(&ref_tr, &room_t_r);
    let ref_l: Vec<_> = ref_wl.iter().zip(&ref_tl).map(|(a, b)| a + b).collect();
    let ref_r: Vec<_> = ref_wr.iter().zip(&ref_tr).map(|(a, b)| a + b).collect();

    let mut stage = load(&p);
    let (mut l1, mut r1) = (in_l.clone(), in_r.clone());
    let (mut l2, mut r2) = (in_l, in_r);
    let mut drain1 = [[0.0; 128]; 2];
    let mut drain2 = [[0.0; 128]; 2];

    no_alloc::arm();
    stage.process(&mut [&mut l1, &mut r1]);
    stage.drain(&mut drain1);
    stage.reset();
    process_chunks(&mut stage, &mut l2, &mut r2, &[1, 2, 3, 7, 17, 63, 64, 65]);
    stage.drain(&mut drain2);
    let ops = no_alloc::disarm();

    assert_eq!(ops, 0);
    assert_eq!(stage.fault(), None);
    assert_eq!(l1, l2);
    assert_eq!(r1, r2);
    assert_eq!(drain1, drain2);

    for (k, (&got, &want)) in l1.iter().chain(&drain1[0]).zip(&ref_l).enumerate() {
        assert!(
            (got - want).abs() < 1e-12,
            "left frame {k}: {got} vs {want}"
        );
    }
    for (k, (&got, &want)) in r1.iter().chain(&drain1[1]).zip(&ref_r).enumerate() {
        assert!(
            (got - want).abs() < 1e-12,
            "right frame {k}: {got} vs {want}"
        );
    }

    // All-zero room IRs exercise the zero-head + zero-tail path without allocation.
    let mut zero_room = two_way();
    zero_room["room"] = json!({
        "woofer": [vec![0.0; 100], vec![0.0; 100]],
        "tweeter": [vec![0.0; 10], vec![0.0; 10]],
    });
    let mut silent = load(&zero_room);
    let mut zl = [0.25; 256];
    let mut zr = [-0.25; 256];
    no_alloc::arm();
    silent.process(&mut [&mut zl, &mut zr]);
    let ops = no_alloc::disarm();
    assert_eq!(ops, 0);
    assert_eq!(zl, [0.0; 256]);
    assert_eq!(zr, [0.0; 256]);
}

#[test]
fn shared_ir_dot2_matches_mono_and_preserves_channel_swap_and_drain() {
    let make_ir = |len: usize, head: usize, phase: f64| {
        let mut ir = vec![0.0; len];
        for (k, tap) in ir[..head].iter_mut().enumerate() {
            *tap = ((k as f64 + 1.0) * phase).sin() * 0.02;
        }
        if len > 128 {
            ir[128] = 0.8;
        }
        if len > 220 {
            ir[220] = -0.15;
        }
        ir
    };

    let mut fir_woofer = make_ir(16512, 64, 0.37);
    fir_woofer[16511] = -0.125;
    let fir_tweeter = make_ir(16512, 64, 0.53);
    let fir_volts = make_ir(16512, 64, 0.29);
    // Nonzero only in 0..20: exercises trimmed shared head (len = 32) and no tail.
    let mut low = vec![0.0; 16384];
    for (k, tap) in low[..20].iter_mut().enumerate() {
        *tap = ((k as f64 + 1.0) * 0.23).cos() * 0.04;
    }

    // Symmetric stereo room woofer (shared head len = 48) + asymmetric room tweeter.
    let mut room_w = vec![0.0; 140];
    for (k, tap) in room_w[..40].iter_mut().enumerate() {
        *tap = ((k as f64 + 1.0) * 0.19).sin() * 0.03;
    }
    room_w[90] = 0.4;

    let mut room_tl = vec![0.0; 180];
    for (k, tap) in room_tl[..25].iter_mut().enumerate() {
        *tap = ((k as f64 + 1.0) * 0.31).cos() * 0.03;
    }
    room_tl[80] = 0.5;

    let mut room_tr = vec![0.0; 180];
    for (k, tap) in room_tr[..30].iter_mut().enumerate() {
        *tap = ((k as f64 + 1.0) * 0.43).sin() * 0.025;
    }
    room_tr[140] = -0.35;

    let mut p = two_way();
    p["fir"]["woofer"] = json!(fir_woofer);
    p["fir"]["tweeter"] = json!(fir_tweeter);
    p["fir"]["volts"] = json!(fir_volts);
    p["low"] = json!(low);
    p["weights"]["woofer"] = json!(vec![0.1; 20]);
    p["weights"]["tweeter"] = json!(vec![-0.2; 7]);
    p["modes"][1]["gain"] = json!([0.1, 0.015]);
    p["modes"][1]["outputs"] = json!([[0.1, 0], [0.003, 0], [1, 0], [0.02, 0], [0.5, 0]]);
    p["modes"]
        .as_array_mut()
        .unwrap()
        .push(fixture()["modes"][1].clone());
    p["room"] = json!({
        "woofer": [room_w, room_w],
        "tweeter": [room_tl, room_tr],
    });

    let mut p_swapped = p.clone();
    p_swapped["room"]["tweeter"] = json!([room_tr, room_tl]);

    let in_l: Vec<_> = (0..1000).map(|k| (k as f64 * 0.027).sin() * 0.25).collect();
    let in_r: Vec<_> = (0..1000)
        .map(|k| (k as f64 * 0.061 + 0.4).cos() * 0.2)
        .collect();
    let chunks = [1, 17, 64, 31];

    let mut stage = load(&p);
    let mut stage_swapped = load(&p_swapped);

    let (mut out_l, mut out_r) = (in_l.clone(), in_r.clone());
    let mut drain_stereo = [[0.0; 128]; 2];
    let (mut mono_l, mut mono_r) = (in_l.clone(), vec![0.0; in_l.len()]);
    let mut drain_mono = [[0.0; 128]; 2];
    let (mut swap_l, mut swap_r) = (in_r, in_l);
    let mut drain_swap = [[0.0; 128]; 2];

    no_alloc::arm();
    process_chunks(&mut stage, &mut out_l, &mut out_r, &chunks);
    stage.drain(&mut drain_stereo);
    stage.reset();
    process_chunks(&mut stage, &mut mono_l, &mut mono_r, &chunks);
    stage.drain(&mut drain_mono);
    process_chunks(&mut stage_swapped, &mut swap_l, &mut swap_r, &chunks);
    stage_swapped.drain(&mut drain_swap);
    let ops = no_alloc::disarm();

    assert_eq!(ops, 0);
    assert_eq!(stage.fault(), None);
    assert_eq!(stage_swapped.fault(), None);
    assert_eq!(out_l, mono_l);
    assert_eq!(drain_stereo[0], drain_mono[0]);
    assert!(mono_r.iter().chain(&drain_mono[1]).all(|&x| x == 0.0));
    assert_eq!(swap_l, out_r);
    assert_eq!(swap_r, out_l);
    assert_eq!(drain_swap[0], drain_stereo[1]);
    assert_eq!(drain_swap[1], drain_stereo[0]);
    assert!(out_l.iter().any(|x| x.abs() > 0.02));
    assert!(out_r.iter().any(|x| x.abs() > 0.02));
}

#[path = "coupled_fit/chain.rs"]
mod chain;

#[path = "coupled_fit/live_ab.rs"]
mod live_ab;

#[test]
fn model_response_preserves_relative_room_gain_delay_and_polarity() {
    use audivane_dsp_core::coupled_fit::response::measure;
    let mut p = fixture();
    p["room"] = json!({"woofer":[[1.0],[0.0,-0.5]], "tweeter":[[1.0],[1.0]]});
    let bytes = serde_json::to_vec(&p).unwrap();
    let response = measure(&bytes, -60., [0., 0.]).unwrap();
    assert!(!response.two_way);
    assert_eq!(response.room_taps, [2, 1]);
    for (i, hz) in response.hz.iter().enumerate() {
        assert!(response.db[0][i].abs() < 1e-7);
        assert!((response.db[1][i] + 6.020599913).abs() < 1e-7);
        assert!(response.phase[0][i].unwrap().abs() < 1e-7);
        assert!((response.phase[1][i].unwrap() - (180. - hz * 360. / 48000.)).abs() < 1e-7);
    }
    assert!(measure(&bytes, 1., [0., 0.]).is_err());
}

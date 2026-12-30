use audivane_live_codec::ldac::Ldac;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

const RATES: [u32; 3] = [330, 660, 990];

fn signal() -> [Vec<f64>; 2] {
    std::array::from_fn(|ch| {
        (0..8009)
            .map(|i| (i as f64 * [0.019, 0.101][ch]).sin() * 0.6)
            .collect()
    })
}

#[test]
fn stereo_impulses_measure_queue_and_overlap() {
    for rate in RATES {
        let mut codec = Ldac::new(rate).unwrap();
        assert_eq!(codec.latency_frames(), 256);
        let mut left = [0.; 1024];
        let mut right = left;
        left[107] = 0.75;
        right[384] = -0.75;
        assert!(codec.process(&mut left, &mut right));
        for (lane, position, sign) in [(left, 107, 1.), (right, 384, -1.)] {
            let (peak, sample) = lane
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                .unwrap();
            assert_eq!(peak, position + codec.latency_frames());
            assert!(sample * sign > 0.3);
        }
    }
}

#[test]
fn independent_streams_and_partial_packet_reset() {
    let input = signal();
    let mut previous = None;
    for rate in RATES {
        let mut codec = Ldac::new(rate).unwrap();
        let [mut x, mut y] = input.clone();
        assert!(codec.process(&mut x, &mut y));
        assert_ne!(previous.as_ref(), Some(&x));
        for (out, src) in [(&x, &input[0]), (&y, &input[1])] {
            assert!(out[..128].iter().all(|&s| s == 0.));
            let mse = out[256..]
                .iter()
                .zip(src)
                .map(|(a, b)| (a - b).powi(2))
                .sum::<f64>()
                / (out.len() - 256) as f64;
            assert!(mse > 0. && mse < 0.001, "{rate} kbps, MSE {mse}");
        }
        for size in [1, 127, 128, 513] {
            codec.reset();
            let [mut l, mut r] = input.clone();
            let mut other = Ldac::new(990).unwrap();
            for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
                assert!(codec.process(a, b));
                assert!(other.process(&mut [0.; 2], &mut [1.; 2]));
            }
            assert_eq!(l, x);
            assert_eq!(r, y);
        }
        previous = Some(x);
    }
}

#[test]
fn concurrent_construction_and_realtime_calls() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Ldac>();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(RATES.len()));
    let workers = RATES.map(|rate| {
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            let mut codec = Ldac::new(rate).unwrap();
            let [mut l, mut r] = signal();
            no_alloc::arm();
            let first = codec.process(&mut l, &mut r);
            codec.reset();
            let second = codec.process(&mut l, &mut r);
            let calls = no_alloc::disarm();
            assert!(first && second);
            assert_eq!(calls, 0);
            for _ in 0..16 {
                let mut other = Ldac::new(rate).unwrap();
                let mut silence = [0.; 513];
                let mut right = silence;
                assert!(other.process(&mut silence, &mut right));
                assert_eq!(silence, [0.; 513]);
                assert_eq!(right, silence);
            }
        })
    });
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn invalid_parameters_clipping_and_fault_latching() {
    for rate in [0, 329, 331, 500, 991, u32::MAX] {
        assert!(Ldac::new(rate).is_err());
    }
    let mut codec = Ldac::new(660).unwrap();
    let [mut l, mut r] = signal();
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        codec.reset();
        r[650] = invalid;
        assert!(!codec.process(&mut l, &mut r));
        assert!(l.iter().chain(&r).all(|&x| x == 0.));
        assert!(!codec.process(&mut l, &mut r));
    }
    codec.reset();
    assert!(!codec.process(&mut l[..32], &mut r));
    codec.reset();
    l.fill(1.);
    r.fill(-1.);
    assert!(codec.process(&mut l, &mut r));
    let [mut x, mut y] = signal();
    x.fill(f64::MAX);
    y.fill(-4.);
    codec.reset();
    assert!(codec.process(&mut x, &mut y));
    assert_eq!([l, r], [x, y]);
}

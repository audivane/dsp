use audivane_live_codec::Opus;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

fn test_signal() -> [Vec<f64>; 2] {
    std::array::from_fn(|ch| {
        (0..8009)
            .map(|i| (i as f64 * [0.019, 0.101][ch]).sin() * 0.6)
            .collect()
    })
}

#[test]
fn state_is_owned_and_realtime_calls_do_not_allocate() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Opus>();
    let mut codec = Opus::new(128).unwrap();
    let [mut l, mut r] = test_signal();
    no_alloc::arm();
    let first = codec.process(&mut l, &mut r);
    codec.reset();
    let second = codec.process(&mut l, &mut r);
    let calls = no_alloc::disarm();
    assert!(first && second);
    assert_eq!(calls, 0);
}

#[test]
fn packet_delay_matches_impulse_and_is_not_block_quantized() {
    let mut codec = Opus::new(192).unwrap();
    let mut left = vec![0.; 1300];
    let mut right = left.clone();
    left[107] = 0.75;
    right[107] = -0.75;
    assert!(codec.process(&mut left, &mut right));
    assert_eq!(codec.latency_frames(), 360);
    for lane in [left, right] {
        let (peak, sample) = lane
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert_eq!(peak, 107 + codec.latency_frames());
        assert!(sample.abs() > 0.2);
    }
}

#[test]
fn partition_invariant_after_a_partial_packet_and_reset() {
    let input = test_signal();
    let mut previous = None;
    for kbps in [32, 111, 256] {
        let mut codec = Opus::new(kbps).unwrap();
        let [mut x, mut y] = input.clone();
        assert!(codec.process(&mut x, &mut y));
        for size in [1, 127, 240, 512] {
            codec.reset();
            let [mut l, mut r] = input.clone();
            for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
                assert!(codec.process(a, b));
            }
            assert_eq!(l, x);
            assert_eq!(r, y);
        }
        assert!(x[..240].iter().all(|&sample| sample == 0.));
        assert!(x.iter().any(|sample| sample.abs() > 0.1));
        assert_ne!(previous.as_ref(), Some(&x));
        previous = Some(x);
    }
}

#[test]
fn invalid_parameters_and_fault_latching() {
    assert!(Opus::new(31).is_err());
    assert!(Opus::new(257).is_err());
    let mut codec = Opus::new(64).unwrap();
    let [mut l, mut r] = test_signal();
    l[650] = f64::INFINITY;
    assert!(!codec.process(&mut l, &mut r));
    assert!(l.iter().chain(&r).all(|&x| x == 0.));
    assert!(!codec.process(&mut l, &mut r));
    codec.reset();
    assert!(!codec.process(&mut l[..32], &mut r));
    codec.reset();
    l.fill(1.);
    r.fill(-1.);
    assert!(codec.process(&mut l, &mut r));
    let [mut x, mut y] = test_signal();
    x.fill(f64::MAX);
    y.fill(-4.);
    codec.reset();
    assert!(codec.process(&mut x, &mut y));
    assert_eq!([l, r], [x, y]);
}

use audivane_live_codec::lc3::Lc3;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

fn signal() -> [Vec<f64>; 2] {
    std::array::from_fn(|ch| {
        (0..8009)
            .map(|i| (i as f64 * [0.019, 0.101][ch]).sin() * 0.6)
            .collect()
    })
}

#[test]
fn impulse_delay_includes_packet_and_transform_overlap() {
    let mut codec = Lc3::new(192).unwrap();
    let mut left = vec![0.; 1600];
    let mut right = left.clone();
    left[107] = 0.75;
    right[493] = -0.75;
    assert!(codec.process(&mut left, &mut right));
    assert_eq!(codec.latency_frames(), 600);
    for (lane, offset) in [(left, 107), (right, 493)] {
        let (peak, sample) = lane
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert_eq!(peak, offset + codec.latency_frames());
        assert!(sample.abs() > 0.2);
    }
}

#[test]
fn cold_reset_and_host_partition_preserve_each_rate() {
    let input = signal();
    let mut previous = None;
    for kbps in [32, 48, 64, 96, 128, 160, 192, 256, 320] {
        let mut codec = Lc3::new(kbps).unwrap();
        let [mut x, mut y] = input.clone();
        assert!(codec.process(&mut x, &mut y));
        assert!(x[..480].iter().all(|&sample| sample == 0.));
        assert!(x.iter().any(|sample| sample.abs() > 0.1));
        assert_ne!(previous.as_ref(), Some(&x));
        for size in [1, 127, 480, 1024] {
            codec.reset();
            let [mut l, mut r] = input.clone();
            for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
                assert!(codec.process(a, b));
            }
            assert_eq!(l, x);
            assert_eq!(r, y);
        }
        previous = Some(x);
    }
}

#[test]
fn channels_and_interleaved_instances_have_independent_history() {
    let [mut x, mut y] = signal();
    let (mut a, mut b) = (x.clone(), y.clone());
    let mut silence_l = vec![0.; x.len()];
    let mut silence_r = silence_l.clone();
    let mut stereo = Lc3::new(128).unwrap();
    let mut first = Lc3::new(128).unwrap();
    let mut second = Lc3::new(128).unwrap();
    assert!(stereo.process(&mut x, &mut y));
    for start in (0..x.len()).step_by(317) {
        let range = start..(start + 317).min(x.len());
        assert!(first.process(&mut a[range.clone()], &mut silence_r[range.clone()]));
        assert!(second.process(&mut silence_l[range.clone()], &mut b[range]));
    }
    assert_eq!(x, a);
    assert_eq!(y, b);
    assert_eq!(silence_l, silence_r);
}

#[test]
fn processing_and_reset_do_not_allocate() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Lc3>();
    let mut codec = Lc3::new(320).unwrap();
    let [mut l, mut r] = signal();
    no_alloc::arm();
    let first = codec.process(&mut l, &mut r);
    codec.reset();
    let second = codec.process(&mut l, &mut r);
    let calls = no_alloc::disarm();
    assert!(first && second);
    assert_eq!(calls, 0);
}

#[test]
fn invalid_parameters_and_latched_faults() {
    for kbps in [0, 31, 33, 80, 319, 321, u32::MAX] {
        assert!(Lc3::new(kbps).is_err());
    }
    let mut codec = Lc3::new(64).unwrap();
    let [mut l, mut r] = signal();
    r[923] = f64::NAN;
    assert!(!codec.process(&mut l, &mut r));
    assert!(l.iter().chain(&r).all(|&x| x == 0.));
    l.fill(1.);
    assert!(!codec.process(&mut l, &mut r));
    assert!(l.iter().all(|&x| x == 0.));
    codec.reset();
    assert!(!codec.process(&mut l[..32], &mut r));
    assert!(!codec.process(&mut l, &mut r));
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

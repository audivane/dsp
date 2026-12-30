use audivane_live_codec::sbc::Sbc;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

const RATES: [u32; 6] = [96, 128, 160, 192, 256, 320];

fn signal() -> [Vec<f64>; 2] {
    let mut seed = 31u32;
    let mut left = Vec::new();
    let mut right = Vec::new();
    // Correlated, anti-correlated, independent and single-channel sections.
    for i in 0..1024 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let x = (f64::from(seed >> 17) - 16384.) / 32768.;
        let y = (f64::from(seed & 32767) - 16384.) / 32768.;
        left.push(x);
        right.push([x, -x, y, 0.][i / 256]);
    }
    [left, right]
}

#[test]
fn matches_offline_sbc_decode() {
    // FFmpeg 9.0.2, stereo 48 kHz f32le input, -c:a sbc -b:a <rate>k,
    // decoded to interleaved signed PCM16. Fold words in L/R order.
    for (kbps, expected) in RATES.into_iter().zip([
        0x1545530fbc159610,
        0xb7ce92bb5c6db08e,
        0xc70f9b0faf4c64ab,
        0xf6a973203ae1915e,
        0x80a1b98877986408,
        0xdcb3e89c3d98a26f,
    ]) {
        let mut codec = Sbc::new(kbps).unwrap();
        let [mut l, mut r] = signal();
        l.extend([0.; 128]);
        r.extend([0.; 128]);
        assert!(codec.process(&mut l, &mut r));
        assert!(l[..128].iter().chain(&r[..128]).all(|&x| x == 0.));
        let mut hash = 0xcbf29ce484222325u64;
        for (&a, &b) in l[128..].iter().zip(&r[128..]) {
            for sample in [a, b] {
                let pcm = (sample * 32768.) as i16;
                assert_eq!(sample, f64::from(pcm) / 32768.);
                hash = (hash ^ u64::from(pcm as u16)).wrapping_mul(0x100000001b3);
            }
        }
        assert_eq!(hash, expected, "{kbps} kbps");
    }
}

#[test]
fn impulse_delay_is_201_frames_at_every_rate() {
    for kbps in RATES {
        let mut codec = Sbc::new(kbps).unwrap();
        let mut l = [0.; 640];
        let mut r = l;
        l[107] = 0.75;
        r[107] = -0.75;
        assert!(codec.process(&mut l, &mut r));
        assert_eq!(codec.latency_frames(), 201);
        for lane in [l, r] {
            let (peak, sample) = lane
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                .unwrap();
            assert_eq!(peak, 107 + codec.latency_frames());
            assert!(sample.abs() > 0.2);
        }
    }
}

#[test]
fn streams_are_independent_across_partial_frames_and_resets() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Sbc>();
    let mut a = Sbc::new(128).unwrap();
    let mut b = Sbc::new(320).unwrap();
    let [mut x, mut y] = signal();
    let [mut u, mut v] = signal();
    assert!(a.process(&mut x, &mut y));
    assert!(b.process(&mut v, &mut u));
    assert_ne!(x, u);
    for size in [1, 127, 128, 257] {
        assert!(a.process(&mut [0.5; 73], &mut [-0.5; 73]));
        a.reset();
        b.reset();
        let [mut l, mut r] = signal();
        let [mut p, mut q] = signal();
        for start in (0..l.len()).step_by(size) {
            let end = (start + size).min(l.len());
            assert!(a.process(&mut l[start..end], &mut r[start..end]));
            assert!(b.process(&mut q[start..end], &mut p[start..end]));
        }
        assert_eq!(l, x);
        assert_eq!(r, y);
        assert_eq!(p, u);
        assert_eq!(q, v);
    }
}

#[test]
fn realtime_calls_do_not_allocate() {
    let mut codec = Sbc::new(160).unwrap();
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
fn rejects_invalid_rates_latches_faults_and_clamps_pcm() {
    for rate in [0, 95, 127, 224, 321, u32::MAX] {
        assert!(Sbc::new(rate).is_err());
    }
    let mut codec = Sbc::new(96).unwrap();
    let [mut l, mut r] = signal();
    r[813] = f64::NAN;
    assert!(!codec.process(&mut l, &mut r));
    assert!(l.iter().chain(&r).all(|&x| x == 0.));
    l.fill(1.);
    assert!(!codec.process(&mut l, &mut r));
    assert!(l.iter().all(|&x| x == 0.));
    codec.reset();
    r.fill(1.);
    assert!(!codec.process(&mut l[..5], &mut r));
    assert!(r.iter().all(|&x| x == 0.));
    codec.reset();
    l.fill(1.);
    r.fill(-1.);
    assert!(codec.process(&mut l, &mut r));
    let [mut x, mut y] = signal();
    x.fill(f64::MAX);
    y.fill(f64::MIN);
    codec.reset();
    assert!(codec.process(&mut x, &mut y));
    assert_eq!([x, y], [l, r]);
}

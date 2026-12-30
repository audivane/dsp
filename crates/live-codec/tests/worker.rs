#![cfg(target_os = "linux")]

use audivane_live_codec::worker::{Worker, available};

#[test]
fn invalid_configuration_and_uninstalled_backend_fail_at_construction() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Worker>();
    for (kind, rate) in [(0, 128), (5, 128), (1, 0), (1, u32::MAX), (2, 48)] {
        assert!(Worker::new(kind, rate).is_err());
    }
    for period in [0, 4097, usize::MAX] {
        assert!(Worker::with_period(1, 128, period).is_err());
    }
    if !available() {
        assert!(Worker::new(1, 128).is_err());
    }
}

/// Run the test binary from an installed prefix's bin directory to exercise
/// the packaged library, including the low-rate MP3 bit reservoir.
#[test]
fn installed_codecs_play_at_the_declared_delay_after_seek() {
    if !available() {
        return;
    }
    for (kind, kbps, pending) in [
        (1, 128, 3072),
        (2, 64, 8145),
        (2, 96, 6993),
        (2, 128, 5841),
        (2, 160, 5841),
        (2, 192, 4689),
        (2, 256, 4689),
        (2, 320, 4689),
        (3, 128, 1761),
        (4, 128, 3776),
    ] {
        for period in [1, 2048, 4096] {
            let mut worker = if period == 2048 {
                Worker::new(kind, kbps)
            } else {
                Worker::with_period(kind, kbps, period)
            }
            .unwrap();
            worker.set_offline();
            let latency = worker.latency_frames();
            assert_eq!(
                latency,
                (pending - 1 + period.max(512) + period).div_ceil(256) * 256
            );
            let signal: Vec<_> = (0..65539)
                .map(|i| {
                    let t = i as f64 / 48000.;
                    0.25 * (std::f64::consts::TAU * (300. + 1100. * t) * t).sin()
                })
                .collect();
            for gain in [1., -1.] {
                worker.reset();
                let mut l: Vec<_> = signal.iter().map(|s| s * gain).collect();
                let mut r = l.clone();
                for (a, b) in l.chunks_mut(173).zip(r.chunks_mut(173)) {
                    assert!(worker.process(a, b), "kind {kind}");
                }
                for lane in [l, r] {
                    assert!(lane[..latency].iter().all(|&s| s == 0.));
                    let dot: f64 = lane[latency..]
                        .iter()
                        .zip(&signal)
                        .map(|(a, b)| a * b * gain)
                        .sum();
                    assert!(dot > 500., "kind {kind} correlation {dot}");
                }
            }
        }
    }
}

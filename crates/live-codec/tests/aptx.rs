use audivane_live_codec::aptx::Aptx;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(None);

fn signal(frames: usize) -> [Vec<f64>; 2] {
    let mut seed = 1_234_567_u32;
    let mut planes = [vec![0.; frames], vec![0.; frames]];
    for i in 0..frames {
        for lane in &mut planes {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let sample = ((seed ^ 0x8000_0000) as i32) >> 8;
            lane[i] = f64::from(sample) / 8_388_608.;
        }
    }
    planes
}

#[test]
fn matches_offline_ffmpeg_9_0_2() {
    // Encode signal(8192) as 48 kHz stereo s32le through the reference
    // aptx / aptx_hd muxer, demux and decode to s32le. FNV-1a covers every
    // interleaved PCM byte. The live path needs four extra frames to drain.
    for (rate, expected) in [(384, 0xae9e_f987_5d28_cbf6), (576, 0x9630_deb5_6435_2eb2)] {
        let mut codec = Aptx::new(rate).unwrap();
        let [mut l, mut r] = signal(8192 + 4);
        assert!(codec.process(&mut l, &mut r));
        assert_eq!(&l[..4], &[0.; 4]);
        assert_eq!(&r[..4], &[0.; 4]);
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for (&a, &b) in l[4..].iter().zip(&r[4..]) {
            for sample in [a, b] {
                let pcm = (sample * 2_147_483_648.) as i32;
                for byte in pcm.to_le_bytes() {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                }
            }
        }
        assert_eq!(hash, expected, "{rate} kbps");
    }
}

#[test]
fn impulse_delay_at_every_packet_phase() {
    for rate in [384, 576] {
        let mut codec = Aptx::new(rate).unwrap();
        assert_eq!(codec.latency_frames(), 94);
        for at in 1024..1028 {
            codec.reset();
            let [mut l, mut r] = [[0.; 1536]; 2];
            l[at] = 0.75;
            r[at] = -0.75;
            assert!(codec.process(&mut l, &mut r));
            for lane in [&l, &r] {
                let (peak, value) = lane
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                    .unwrap();
                assert_eq!(peak, at + codec.latency_frames());
                assert!(value.abs() > 0.1);
            }
        }
    }
}

#[test]
fn reset_and_partitioning_preserve_independent_streams() {
    for rate in [384, 576] {
        let mut codec = Aptx::new(rate).unwrap();
        let mut other = Aptx::new(rate).unwrap();
        let [mut x, mut y] = signal(2035);
        assert!(codec.process(&mut x, &mut y));
        for size in [1, 3, 4, 127, 512] {
            codec.reset();
            let [mut l, mut r] = signal(2035);
            for (a, b) in l.chunks_mut(size).zip(r.chunks_mut(size)) {
                assert!(codec.process(a, b));
                assert!(other.process(&mut [0.5; 5], &mut [-0.5; 5]));
            }
            assert_eq!(l, x);
            assert_eq!(r, y);
        }
    }
}

#[test]
fn invalid_rates_fault_latch_and_input_clipping() {
    for rate in [0, 352, 383, 385, 575, 577] {
        assert!(Aptx::new(rate).is_err());
    }
    for rate in [384, 576] {
        let mut codec = Aptx::new(rate).unwrap();
        let [mut l, mut r] = signal(513);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            codec.reset();
            r[512] = bad;
            assert!(!codec.process(&mut l, &mut r));
            assert!(l.iter().chain(&r).all(|&x| x == 0.));
            l.fill(1.);
            assert!(!codec.process(&mut l, &mut r));
            assert!(l.iter().all(|&x| x == 0.));
        }
        codec.reset();
        l.fill(1.);
        r.fill(-1.);
        assert!(!codec.process(&mut l[..200], &mut r));
        assert!(l[..200].iter().chain(&r).all(|&x| x == 0.));
        assert!(!codec.process(&mut [], &mut []));
        codec.reset();
        assert!(codec.process(&mut [], &mut []));
        l.fill(1.);
        r.fill(-1.);
        assert!(codec.process(&mut l, &mut r));
        let mut x = vec![f64::MAX; 513];
        let mut y = vec![f64::MIN; 513];
        codec.reset();
        assert!(codec.process(&mut x, &mut y));
        assert_eq!([l, r], [x, y]);
    }
}

#[test]
fn processing_and_reset_do_not_allocate() {
    fn must_be_send<T: Send>() {}
    must_be_send::<Aptx>();
    for rate in [384, 576] {
        let mut codec = Aptx::new(rate).unwrap();
        let [mut l, mut r] = signal(1025);
        no_alloc::arm();
        let first = codec.process(&mut l, &mut r);
        codec.reset();
        let second = codec.process(&mut l, &mut r);
        let calls = no_alloc::disarm();
        assert!(first && second);
        assert_eq!(calls, 0);
    }
}

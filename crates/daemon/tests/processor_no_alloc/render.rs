use super::{assert_no_alloc, make_eq_chain};
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_daemon::engine::processor::{DaemonProcessor, MeterBank};
use audivane_dsp_daemon::engine::spectrum::SpectrumRt;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ChainConfig;
use audivane_protocol::RateRatio;
use audivane_protocol::ipc::SinkChoice;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

#[test]
fn rt_spectrum_taps_never_allocate_and_drop_when_full() {
    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);
    let (spectrum, worker) = SpectrumRt::create(2).expect("spectrum rings");
    worker.set_enabled(true);

    let mut proc = DaemonProcessor::new(
        make_eq_chain(0.0, 1, 16, false),
        true,
        2,
        512,
        16,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    )
    .with_spectrum(spectrum);

    let inp = vec![0.25_f32; 512 * 2];
    let mut out = vec![0_i32; 512 * 2];

    // Enough blocks to overrun both preallocated rings several times: a full
    // ring must drop samples, never allocate.
    assert_no_alloc("spectrum tap copies, drops and direct path", || {
        for _ in 0..128 {
            proc.poll_updates(SinkChoice::Dsp, 48_000, RateRatio::integer(1), true);
            proc.process_block(
                SinkChoice::Dsp,
                &inp,
                &inp,
                &mut out,
                2,
                RateRatio::integer(1),
                48_000,
                0,
            );
        }
        for _ in 0..16 {
            proc.poll_updates(SinkChoice::Direct, 48_000, RateRatio::integer(1), true);
            proc.process_block(
                SinkChoice::Direct,
                &inp,
                &inp,
                &mut out,
                2,
                RateRatio::integer(1),
                48_000,
                0,
            );
        }
    });
}

#[test]
fn rt_harmonics_tap_with_applied_config_never_allocates() {
    use audivane_dsp_daemon::engine::harmonics_live;
    use std::time::{Duration, Instant};

    let (mut live, worker) = harmonics_live::create().unwrap();
    worker.poll();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !live.is_enabled() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(live.is_enabled());

    let mut chain = Chain::new(ChainSpec {
        config: ChainConfig {
            harmonics: audivane_protocol::HarmonicsConfig::from_preset("se_triode_high_mu"),
            ..ChainConfig::neutral()
        },
        sample_rate: 96_000,
        channels: 2,
        max_block: 256,
        irs: None,
    });
    chain.set_harmonics_tap(true);
    assert_no_alloc("Harmonics tap and applied config reference", || {
        chain.process_f32(&[0.25; 512], &mut [0; 512]);
        let tap = chain.harmonics_tap().expect("a rendered Harmonics block");
        assert!(tap.dc.is_some());
        live.push(Some(tap), true, 96_000, Some(chain.harmonics_tap_config()));
        live.push(None, false, 96_000, None);
    });
}

#[test]
fn rt_volume_balance_and_mute_updates_never_allocate() {
    use audivane_dsp_daemon::engine::processor::VolumeTarget;

    let (_cmd_tx, cmd_rx) = rtrb::RingBuffer::new(16);
    let (_swap_tx, swap_rx) = rtrb::RingBuffer::new(16);
    let (recycle_tx, _recycle_rx) = rtrb::RingBuffer::new(8);
    let ab_side = Arc::new(AtomicU8::new(0));
    let meters = MeterBank::new(2);

    let mut proc = DaemonProcessor::new(
        make_eq_chain(0.0, 1, 16, false),
        true,
        2,
        512,
        16,
        48_000,
        ab_side,
        meters,
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    let shared_vol = proc.volume_handle();

    let inp = vec![0.25_f32; 512 * 2];
    let mut out = vec![0_i32; 512 * 2];

    let targets = [
        VolumeTarget {
            volume_db: -12.0,
            balance_db: -3.5,
            muted: false,
            knob_db: -12.0,
        },
        VolumeTarget {
            volume_db: -12.0,
            balance_db: 4.0,
            muted: true,
            knob_db: -12.0,
        },
        VolumeTarget {
            volume_db: -6.0,
            balance_db: 0.0,
            muted: false,
            knob_db: -6.0,
        },
        VolumeTarget::default(),
    ];

    assert_no_alloc("volume/balance/mute RT updates and ramps", || {
        for target in targets {
            shared_vol.store(target);
            for sink in [SinkChoice::Dsp, SinkChoice::Direct] {
                for _ in 0..4 {
                    proc.poll_updates(sink, 48_000, RateRatio::integer(1), true);
                    proc.process_block(
                        sink,
                        &inp,
                        &inp,
                        &mut out,
                        2,
                        RateRatio::integer(1),
                        48_000,
                        0,
                    );
                }
            }
        }
    });
}

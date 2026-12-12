//! Counting-allocator verification that `DaemonProcessor` performs zero heap
//! allocations or deallocations on the RT audio thread (`poll_updates`,
//! `process_block`, `reset_dsp_state`, `latency_out_frames`), even when the
//! recycle queue is full ("reaper paused") and long-filter swaps are spammed.

#[path = "processor_no_alloc/follower.rs"]
mod follower;
#[path = "processor_no_alloc/measurement.rs"]
mod measurement;
#[path = "processor_no_alloc/render.rs"]
mod render;
#[path = "processor_no_alloc/swap.rs"]
mod swap;
#[path = "processor_no_alloc/varispeed.rs"]
mod varispeed;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_daemon::engine::processor::ActiveChain;
use audivane_protocol::{Band, ChainConfig, ConvolutionConfig, EqProfile, FilterType, RateTarget};
use std::cell::Cell;

thread_local! {
    /// A channel worker's thread (counted in [`WORKER_COUNT`]).
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Heap operations on channel worker threads since their start.
static WORKER_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_worker_operation() {
    let _ = WORKER.try_with(|worker| {
        if worker.get() {
            WORKER_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(Some(note_worker_operation));

fn assert_no_alloc<R>(what: &str, f: impl FnOnce() -> R) -> R {
    no_alloc::arm();
    let result = f();
    let count = no_alloc::disarm();
    assert_eq!(
        count, 0,
        "{what}: {count} heap alloc/dealloc operations on RT path"
    );
    result
}

fn make_eq_chain(preamp_db: f64, ratio: u32, taps: usize, conv: bool) -> ActiveChain {
    ActiveChain::Single(Box::new(Chain::new(ChainSpec {
        config: ChainConfig {
            eq: Some(EqProfile {
                name: "test".into(),
                preamp_db,
                bands: vec![Band {
                    kind: FilterType::Peaking,
                    freq_hz: 1000.0,
                    gain_db: 2.0,
                    q: 1.0,
                    enabled: true,
                }],
                left: Some(audivane_protocol::ChannelEq {
                    enabled: true,
                    preamp_db: preamp_db - 0.5,
                    bands: vec![Band {
                        kind: FilterType::Peaking,
                        freq_hz: 250.0,
                        gain_db: -1.0,
                        q: 1.5,
                        enabled: true,
                    }],
                }),
                right: Some(audivane_protocol::ChannelEq {
                    enabled: true,
                    preamp_db: preamp_db - 1.0,
                    bands: vec![Band {
                        kind: FilterType::Peaking,
                        freq_hz: 2000.0,
                        gain_db: -2.0,
                        q: 1.0,
                        enabled: true,
                    }],
                }),
                ..Default::default()
            }),
            convolution: if conv {
                vec![ConvolutionConfig {
                    name: Some("ir".into()),
                    enabled: true,
                    ir_path: "unused".into(),
                    gain_db: 0.0,
                    matrix: None,
                    calibration: false,
                    ir_lead: None,
                }]
            } else {
                Vec::new()
            },
            upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
                target: if ratio <= 1 {
                    RateTarget::Off
                } else {
                    RateTarget::Ratio(ratio)
                },
                taps,
                ..Default::default()
            }
            .into_upsampler_config()
            .unwrap(),
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 1024,
        irs: if conv {
            // A compact IR (a short decay, as a calibration's): an EQ
            // edit's fade bound lets it take the playing chain over.
            Some(
                vec![
                    (0..2048)
                        .map(|i| 0.1 * 0.9f64.powi(i))
                        .collect::<Vec<f64>>(),
                ]
                .into(),
            )
        } else {
            None
        },
    })))
}

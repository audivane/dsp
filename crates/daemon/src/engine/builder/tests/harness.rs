//! Builder and processor wiring, with fixtures shared by the builder tests.

use crate::engine::*;
use audivane_protocol::{Band, EqProfile, FilterType};
use std::path::PathBuf;

pub(in crate::engine) fn test_cfg() -> EngineConfig {
    EngineConfig {
        device: "hw:Loopback,0,0".into(),
        chain: ChainConfig::neutral(),
        ..Default::default()
    }
}

pub(in crate::engine) struct BuilderProcHarness {
    pub(in crate::engine) state: BuilderState,
    pub(in crate::engine) mirror: SharedMirror,
    pub(in crate::engine) ab_atomic: Arc<AtomicU8>,
    pub(in crate::engine) proc: DaemonProcessor,
    pub(in crate::engine) recycle_rx: rtrb::Consumer<ActiveChain>,
    #[allow(dead_code)] // held so the other end stays connected
    pub(in crate::engine) gen_handle: Arc<AtomicU64>,
    pub(in crate::engine) varispeed_applied: Arc<varispeed::VarispeedApplied>,
    pub(in crate::engine) vs_recycle_rx:
        Option<rtrb::Consumer<Box<audivane_dsp_core::time::varispeed::Varispeed>>>,
}

impl BuilderProcHarness {
    /// Negotiate an open as the driver does: when the engine bypass
    /// resampler's design is still running, the driver falls back and
    /// comes back once it is done, negotiating again.
    pub(in crate::engine) fn negotiate(
        &mut self,
        graph_rate: u32,
        ratio: RateRatio,
        sink: SinkChoice,
        format: SampleFormat,
    ) -> NegotiatedChain {
        let n = self.state.apply_negotiated(
            graph_rate,
            ratio,
            sink,
            format,
            &self.mirror,
            &self.ab_atomic,
            None,
        );
        if !n.bypass_pending {
            return n;
        }
        self.wait_bypass_designs();
        self.state.apply_negotiated(
            graph_rate,
            ratio,
            sink,
            format,
            &self.mirror,
            &self.ab_atomic,
            None,
        )
    }

    /// Wait for the engine bypass resampler's designs in flight, and
    /// commit what an edit waited for (the engine's designer callback
    /// does that).
    pub(in crate::engine) fn wait_bypass_designs(&mut self) {
        self.state.designer.wait_idle();
        self.state.commit_designed(&self.mirror, None);
    }

    pub(in crate::engine) fn new(init_cfg: EngineConfig) -> Self {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(32);
        let (swap_tx, swap_rx) = rtrb::RingBuffer::new(32);
        let (recycle_tx, recycle_rx) = rtrb::RingBuffer::new(32);
        let mirror = SharedMirror::new(&init_cfg);
        let ab_atomic = Arc::new(AtomicU8::new(0));
        let meters = MeterBank::new(2);
        let mut proc = DaemonProcessor::new(
            ActiveChain::Bypass,
            init_cfg.dsp_enabled,
            2,
            1024,
            16,
            48_000,
            Arc::clone(&ab_atomic),
            meters,
            cmd_rx,
            swap_rx,
            recycle_tx,
        )
        .with_requested_swap_seq(Arc::clone(&mirror.requested_swap_seq))
        .with_initial_volume(initial_volume_target(&init_cfg));
        let shared_volume = proc.volume_handle();
        let gen_handle = proc.active_generation_handle();
        let swap_state = proc.swap_state_handle();
        let varispeed_applied = proc.varispeed_applied();
        let initial_software_db = initial_volume_target(&init_cfg).volume_db;
        let rate_plan = Arc::new(Mutex::new(crate::api::RatePlan::default()));
        let state = BuilderState {
            cfg: init_cfg,
            ir_cache: IrCache::new(),
            built_convolution: None,
            ab_side: AbSide::A,
            incoming_ab_side: Arc::clone(&ab_atomic),
            ab_selects: proc.bind_ab_selects(),
            ab_gains: None,
            landing: builder::NegotiatedLanding::new(48_000, RateRatio::ONE),
            out_format: None,
            output_request: 0,
            awaiting_output: false,
            publication: builder::Publication::new(
                RateRatio::ONE,
                swap_tx,
                swap_state,
                Arc::new(AtomicBool::new(false)),
            ),
            varispeed_applied: Arc::clone(&varispeed_applied),
            shared_volume,
            hardware_switch: Arc::new(|_: &str| None),
            hardware_muted: false,
            amp_clip: amp_clip::AmpClipProber::new(Arc::clone(&mirror.amp_clips)),
            // No measurements.
            load_cal: load_cal::LoadCalibrator::new(Arc::new(|_, _, _| None)),
            load_requested: [None; 2],
            load_sent: [(0, None); 2],
            software_db: initial_software_db,
            dac_bits: proc.dac_bits_handle(),
            clock: Arc::new(Instant::now),
            sink_port: None,
            cmd_tx,
            designer: bypass_design::BypassDesigner::new(bypass_chain_builder()),
            pending_resample: None,
            designing: None,
            bypass_notify: None,
            negotiation_seq: 0,
            design_epoch: 0,
            design_requests: Vec::new(),
            varispeed: varispeed::VarispeedHost::detached(),
            varispeed_speed: 1.0,
            varispeed_requests: 0,
            varispeed_hold: Default::default(),
            varispeed_hold_seq: 0,
            tee: tee::TeeHost::detached(),
            followers: follower_host(Arc::clone(&rate_plan)),
            align: follower::AlignControl::default(),
            comp: follower::CompControl::default(),
            align_t0: Instant::now(),
            rate_plan,
            built_substitute: None,
        };
        Self {
            state,
            mirror,
            ab_atomic,
            proc,
            recycle_rx,
            gen_handle,
            varispeed_applied,
            vs_recycle_rx: None,
        }
    }

    /// Harness with a real `VarispeedHost` / `VarispeedRt` pair connected
    /// through a command ring of `queue_cap` slots.
    pub(in crate::engine) fn with_varispeed(init_cfg: EngineConfig, queue_cap: usize) -> Self {
        let mut h = Self::new(init_cfg);
        let (vs_tx, vs_rx) = rtrb::RingBuffer::new(queue_cap);
        let (vs_recycle_tx, vs_recycle_rx) = rtrb::RingBuffer::new(16);
        h.proc = h
            .proc
            .with_varispeed(vs_rx, vs_recycle_tx, DEFAULT_CHANNELS);
        h.varispeed_applied = h.proc.varispeed_applied();
        h.state.varispeed_applied = Arc::clone(&h.varispeed_applied);
        h.state.varispeed = varispeed::VarispeedHost::new(vs_tx, DEFAULT_CHANNELS);
        h.vs_recycle_rx = Some(vs_recycle_rx);
        h
    }

    pub(in crate::engine) fn measure_1khz_peak_db(&mut self, ratio: u32) -> f64 {
        use std::f64::consts::PI;
        let block_in = 1024usize;
        let amp = 10.0_f64.powf(-6.0 / 20.0);
        let step = 2.0 * PI * 1000.0 / 48_000.0;
        let mut phase = 0.0_f64;
        let mut out = vec![0_i32; block_in * (ratio as usize) * 2];
        let mut last_peak = 0.0_f64;
        for b in 0..40 {
            let mut inp = Vec::with_capacity(block_in * 2);
            for _ in 0..block_in {
                let s = (phase.sin() * amp) as f32;
                inp.push(s);
                inp.push(s);
                phase += step;
            }
            audivane_io_core::driver::EngineAudioProcessor::poll_updates(
                &mut self.proc,
                SinkChoice::Dsp,
                48_000,
                RateRatio::integer(ratio),
                true,
            );
            audivane_io_core::driver::EngineAudioProcessor::process_block(
                &mut self.proc,
                SinkChoice::Dsp,
                &inp,
                &inp,
                &mut out,
                2,
                RateRatio::integer(ratio),
                48_000,
                0,
            );
            if b == 39 {
                for &s in out.iter().step_by(2) {
                    last_peak = last_peak.max((s as f64).abs() / 2_147_483_648.0);
                }
            }
        }
        while self.recycle_rx.pop().is_ok() {}
        20.0 * last_peak.log10()
    }
}

pub(super) fn eq_profile(preamp_db: f64, gain_db: f64) -> EqProfile {
    EqProfile {
        name: "test".into(),
        preamp_db,
        bands: vec![Band {
            kind: FilterType::Peaking,
            freq_hz: 1000.0,
            gain_db,
            q: 2.0,
            enabled: true,
        }],
        ..Default::default()
    }
}

/// Run a quiet 1 kHz tone through the published chain and return the output.
pub(super) fn render_quiet_tone(h: &mut BuilderProcHarness) -> Vec<i32> {
    let block_in = 1024usize;
    let amp = 10.0_f64.powf(-70.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0;
    let mut phase = 0.0_f64;
    let mut all = Vec::new();
    let mut out = vec![0_i32; block_in * 2];
    for _ in 0..8 {
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            SinkChoice::Dsp,
            48_000,
            RateRatio::integer(1),
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            SinkChoice::Dsp,
            &inp,
            &inp,
            &mut out,
            2,
            RateRatio::integer(1),
            48_000,
            0,
        );
        all.extend_from_slice(&out);
    }
    while h.recycle_rx.pop().is_ok() {}
    all
}

/// What a -6 dBFS 1 kHz tone at 44.1 kHz played to `sink` at `ratio`
/// gives ([`tone_at`]): peak (dBFS) of the last block, whether a block
/// was silent.
pub(super) fn tone_peak_44k(
    h: &mut BuilderProcHarness,
    sink: SinkChoice,
    ratio: RateRatio,
) -> (f64, bool) {
    let t = tone_at(h, 44_100, sink, ratio);
    (t.peak_db, t.silent)
}

pub(super) struct Tone {
    pub(super) peak_db: f64,
    pub(super) silent: bool,
    /// The last block repeats every frame `ratio` times (sample and
    /// hold instead of a resampler).
    pub(super) repeated: bool,
}

/// A -6 dBFS 1 kHz tone at `rate` played to `sink` at `ratio`.
pub(super) fn tone_at(
    h: &mut BuilderProcHarness,
    rate: u32,
    sink: SinkChoice,
    ratio: RateRatio,
) -> Tone {
    let block_in = 1024usize;
    let amp = 10.0_f64.powf(-6.0 / 20.0);
    let step = 2.0 * std::f64::consts::PI * 1000.0 / f64::from(rate);
    let mut phase = 0.0_f64;
    let mut pos = 0u64;
    let mut peak = 0.0_f64;
    let mut silent = false;
    let mut repeated = false;
    for b in 0..40 {
        let mut inp = Vec::with_capacity(block_in * 2);
        for _ in 0..block_in {
            let s = (phase.sin() * amp) as f32;
            inp.push(s);
            inp.push(s);
            phase += step;
        }
        let mut out = vec![0_i32; ratio.frames_out(pos, block_in) * 2];
        audivane_io_core::driver::EngineAudioProcessor::poll_updates(
            &mut h.proc,
            sink,
            rate,
            ratio,
            true,
        );
        audivane_io_core::driver::EngineAudioProcessor::process_block(
            &mut h.proc,
            sink,
            &inp,
            &inp,
            &mut out,
            2,
            ratio,
            rate,
            pos,
        );
        pos += block_in as u64;
        // The filter delay fills the first blocks with its ramp-in.
        if b >= 4 {
            silent |= out.iter().all(|&v| v == 0);
        }
        if b == 39 {
            for &v in out.iter().step_by(2) {
                peak = peak.max((v as f64).abs() / 2_147_483_648.0);
            }
            let k = ratio.up as usize;
            repeated = ratio.down == 1
                && k > 1
                && out
                    .chunks(2 * k)
                    .all(|f| f.chunks(2).all(|frame| frame == &f[..2]));
        }
    }
    while h.recycle_rx.pop().is_ok() {}
    Tone {
        peak_db: 20.0 * peak.log10(),
        silent,
        repeated,
    }
}

/// The key of an open on the probed device `caps` (any format).
pub(super) fn probed(caps: &audivane_protocol::ipc::DeviceCapabilities) -> NegotiatedKey {
    NegotiatedKey {
        period_out: None,
        graph_rate: 0,
        rates: audivane_io_core::lifecycle::DeviceRates::playable(Some(caps), &[]),
        refused: Rungs::EMPTY,
        transient: Rungs::EMPTY,
        generation: 0,
        session: 0,
    }
}

pub(super) fn dac(rates: &[u32]) -> audivane_protocol::ipc::DeviceCapabilities {
    use audivane_protocol::ipc::{FormatCapability, RateCapability};
    audivane_protocol::ipc::DeviceCapabilities {
        device: "hw:Loopback,0,0".into(),
        channels: 2,
        channels_min: 2,
        channels_max: 2,
        rates: rates
            .iter()
            .map(|&rate| RateCapability {
                rate,
                formats: vec![FormatCapability {
                    format: SampleFormat::S32,
                    sbits: Some(32),
                }],
            })
            .collect(),
        rate_min: rates.iter().copied().min().unwrap_or(0),
        rate_max: rates.iter().copied().max().unwrap_or(0),
        formats: vec![SampleFormat::S32],
        modes: Vec::new(),
    }
}

pub(super) fn temp_engine_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "audivane_engine_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

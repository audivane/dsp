//! State shared between the engine and its driver callbacks: the status
//! mirror and the A/B side conversion.
use super::*;

pub(crate) struct SharedMirror {
    /// Generation of the last config `apply` accepted (the chain the
    /// audio thread runs reaches it once it is built and swapped in).
    pub(crate) config_generation: AtomicU64,
    pub(crate) dsp_has_effect: AtomicBool,
    /// The master volume has a digital part (gain or balance), which every
    /// path applies, Direct and bypass included.
    pub(crate) digital_gain: AtomicBool,
    /// Configured `chain.output.bits` ("Dither to"), before the format cap.
    pub(crate) output_bits: AtomicU32,
    /// Configured `ab.chain_b.output.bits`, before the format cap; 0 when A/B is off.
    pub(crate) output_bits_b: AtomicU32,
    pub(crate) ab_enabled: AtomicBool,
    /// A/B is configured, but the published fallback runs chain A alone.
    pub(crate) ab_unavailable: AtomicBool,
    /// Swap sequence of the latest requested chain, including held builds.
    pub(crate) requested_swap_seq: Arc<AtomicU64>,
    pub(crate) ab_side: AtomicU8,
    /// The running pair's gains; `None` until one is published (status
    /// then estimates them from the config).
    pub(crate) ab_gains: Mutex<Option<AbGains>>,
    /// What `Status.volume` reports, and a generation bumped whenever it
    /// changes (see [`Engine::volume_state`]).
    pub(crate) volume_status: Mutex<(VolumeStatus, u64)>,
    /// Where each side's Harmonics amp clips on the volume, dB (A, B), as
    /// the background measurement finds it ([`super::amp_clip`]); status
    /// reports the selected side's. Not part of the level's generation.
    pub(crate) amp_clips: super::amp_clip::AmpClips,
    pub(crate) chain_error: Mutex<Option<String>>,
    /// The generation still waiting for a load calibration, or 0.
    pub(crate) load_calibration_held_generation: AtomicU64,
    /// Each requested Harmonics side's correction and pending state.
    pub(crate) load_calibration: super::load_cal::LoadStatus,
    /// `rate.bypass_resampler: engine` and `dsp_enabled` of the applied
    /// config, for the bypass resampler's status.
    pub(crate) bypass_engine: AtomicBool,
    pub(crate) dsp_enabled: AtomicBool,
    /// Why the engine bypass resampler last fell back to PipeWire at run
    /// time (its chain failed to build); cleared by a build or an edit.
    pub(crate) bypass_failure: Mutex<Option<String>>,
    /// The pair whose chain is still being built while PipeWire converts
    /// (a negotiation fell back for it), as status says it.
    pub(crate) bypass_designing: Mutex<Option<String>>,
    /// Why the last varispeed stage build was refused (budget, design).
    pub(crate) varispeed_error: Mutex<Option<String>>,
    /// The convolution guards' warnings of the config validated last.
    pub(crate) conv_warnings: Mutex<Vec<audivane_protocol::ipc::ConvWarning>>,
    /// A floor-bound circuit that plays although it was timed above real
    /// time ([`audivane_protocol::ipc::Status::circuit_floor`]).
    pub(crate) circuit_floor: super::floor::FloorWatch,
    /// Accepted host-side varispeed request `(enabled, speed)` stored together
    /// under one lock so status never observes a torn pair across concurrent
    /// requests (independent of RT-applied state while idle, on Direct, with
    /// DSP off, or under an underfeed/overload hold).
    pub(crate) varispeed_request: Mutex<(bool, f64)>,
    /// Keep pitch as the host accepted it (status' `varispeed.keep_pitch`).
    pub(crate) varispeed_keep_pitch: AtomicBool,
}

impl SharedMirror {
    pub(crate) fn new(cfg: &EngineConfig) -> Self {
        let has_effect = dsp_has_effect(cfg, volume::target_db(&cfg.volume));
        Self {
            config_generation: AtomicU64::new(0),
            dsp_has_effect: AtomicBool::new(has_effect),
            digital_gain: AtomicBool::new(
                volume::target_db(&cfg.volume) != 0.0
                    || cfg.volume.balance_db != 0.0
                    || cfg.volume.muted,
            ),
            output_bits: AtomicU32::new(cfg.chain.output.bits),
            output_bits_b: AtomicU32::new(cfg.ab.as_ref().map_or(0, |ab| ab.chain_b.output.bits)),
            requested_swap_seq: Arc::default(),
            ab_enabled: AtomicBool::new(cfg.ab.is_some()),
            ab_unavailable: AtomicBool::new(false),
            ab_side: AtomicU8::new(0),
            ab_gains: Mutex::new(None),
            volume_status: Mutex::new((VolumeStatus::from_config(&cfg.volume), 0)),
            amp_clips: Arc::default(),
            chain_error: Mutex::new(None),
            load_calibration_held_generation: AtomicU64::new(0),
            load_calibration: Default::default(),
            bypass_engine: AtomicBool::new(cfg.rate.bypass_resampler == BypassResampler::Engine),
            dsp_enabled: AtomicBool::new(cfg.dsp_enabled),
            bypass_failure: Mutex::new(None),
            bypass_designing: Mutex::new(None),
            varispeed_error: Mutex::new(None),
            conv_warnings: Mutex::new(Vec::new()),
            circuit_floor: super::floor::FloorWatch::default(),
            varispeed_request: Mutex::new((cfg.varispeed.enabled, cfg.varispeed.speed)),
            varispeed_keep_pitch: AtomicBool::new(cfg.varispeed.keep_pitch),
        }
    }

    pub(crate) fn set_varispeed_request(&self, enabled: bool, speed: f64) {
        if let Ok(mut g) = self.varispeed_request.lock() {
            *g = (enabled, speed);
        }
    }

    pub(crate) fn set_varispeed_keep_pitch(&self, on: bool) {
        self.varispeed_keep_pitch.store(on, Ordering::Release);
    }

    pub(crate) fn varispeed_request(&self) -> (bool, f64) {
        self.varispeed_request
            .lock()
            .map(|g| *g)
            .unwrap_or((false, 1.0))
    }

    pub(crate) fn set_varispeed_error(&self, err: Option<String>) {
        if let Ok(mut g) = self.varispeed_error.lock() {
            *g = err;
        }
    }

    pub(crate) fn varispeed_error(&self) -> Option<String> {
        self.varispeed_error.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn set_bypass_config(&self, cfg: &EngineConfig) {
        let engine = cfg.rate.bypass_resampler == BypassResampler::Engine;
        let was_engine = self.bypass_engine.swap(engine, Ordering::AcqRel);
        let was_on = self.dsp_enabled.swap(cfg.dsp_enabled, Ordering::AcqRel);
        if was_engine != engine || was_on != cfg.dsp_enabled {
            self.set_bypass_failure(None);
        }
    }

    pub(crate) fn set_bypass_failure(&self, msg: Option<String>) {
        if let Ok(mut g) = self.bypass_failure.lock() {
            *g = msg;
        }
    }

    pub(crate) fn set_bypass_designing(&self, msg: Option<String>) {
        if let Ok(mut g) = self.bypass_designing.lock() {
            *g = msg;
        }
    }

    /// The engine bypass resampler in status, from what the driver runs
    /// (`state`, whether a format is open, the sink and the device ratio)
    /// and whether its chain plays (`muted`: the resample-only mode is
    /// silent, waiting for it). `None` while no device is open.
    pub(crate) fn bypass_status(
        &self,
        state: EngineState,
        open: bool,
        active_sink: Option<SinkChoice>,
        ratio: RateRatio,
        muted: bool,
    ) -> Option<BypassResamplerStatus> {
        if state == EngineState::Idle || !open {
            return None;
        }
        let mode = if self.bypass_engine.load(Ordering::Acquire) {
            BypassResampler::Engine
        } else {
            BypassResampler::Pipewire
        };
        let bypass_path =
            active_sink == Some(SinkChoice::Direct) || !self.dsp_enabled.load(Ordering::Acquire);
        let away = bypass_path && !ratio.is_unity();
        let active = away && state == EngineState::Playing && !muted;
        let reason = if active || mode == BypassResampler::Pipewire || !bypass_path {
            None
        } else if away {
            Some("waiting for the engine's resampler chain".to_string())
        } else {
            self.bypass_designing
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .or_else(|| self.bypass_failure.lock().ok().and_then(|g| g.clone()))
        };
        Some(BypassResamplerStatus {
            mode,
            active,
            reason,
        })
    }

    pub(crate) fn set_volume(&self, status: VolumeStatus) {
        if let Ok(mut g) = self.volume_status.lock()
            && g.0 != status
        {
            g.0 = status;
            g.1 += 1;
        }
    }

    pub(crate) fn volume_status(&self) -> VolumeStatus {
        self.volume_state().0
    }

    pub(crate) fn volume_state(&self) -> (VolumeStatus, u64) {
        let (mut status, generation) = self
            .volume_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| (VolumeStatus::from_config(&Default::default()), 0));
        status.amp_clip_db = self.clip_on_volume(status.max_db);
        (status, generation)
    }

    /// The master volume at which the selected side's amp reaches its clip
    /// point: the clip point less that side's A/B level gain (a cut at its
    /// volume point, so the amp clips that much higher on the master).
    /// `None` without one, or at or above `max_db` (the slider never gets
    /// past it there).
    fn clip_on_volume(&self, max_db: f64) -> Option<f64> {
        let ab =
            self.ab_enabled.load(Ordering::Acquire) && !self.ab_unavailable.load(Ordering::Acquire);
        let b = ab && u8_to_side(self.ab_side.load(Ordering::Acquire)) == AbSide::B;
        let clip = self
            .amp_clips
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clips[usize::from(b)]?;
        let gain = if ab {
            (*self.ab_gains.lock().unwrap_or_else(|e| e.into_inner()))
                .map_or(0.0, |g| if b { g.gain_b_db } else { g.gain_a_db })
        } else {
            0.0
        };
        let at = clip - gain;
        (at.is_finite() && at < max_db).then_some(at)
    }

    pub(crate) fn set_ab(&self, enabled: bool, side: AbSide, gains: Option<AbGains>) {
        self.ab_enabled.store(enabled, Ordering::Release);
        self.ab_side.store(side_to_u8(side), Ordering::Release);
        *self.ab_gains.lock().unwrap_or_else(|e| e.into_inner()) = gains;
    }

    /// Record a chain rebuild failure that kept audio alive on a fallback
    /// chain (or in `Error`). Surfaced through the engine snapshot error.
    pub(crate) fn set_chain_error(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.chain_error.lock() {
            *g = Some(msg.into());
        }
    }

    pub(crate) fn clear_chain_error(&self) {
        if let Ok(mut g) = self.chain_error.lock() {
            *g = None;
        }
    }

    pub(crate) fn chain_error(&self) -> Option<String> {
        self.chain_error.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn ab_status(&self) -> Option<AbStatus> {
        if !self.ab_enabled.load(Ordering::Acquire) {
            return None;
        }
        if self.ab_unavailable.load(Ordering::Acquire) {
            return Some(AbStatus {
                enabled: false,
                current: Some(AbSide::A),
                ..Default::default()
            });
        }
        let gains = (*self.ab_gains.lock().unwrap_or_else(|e| e.into_inner()))?;
        Some(ab_status(
            u8_to_side(self.ab_side.load(Ordering::Acquire)),
            gains,
        ))
    }
}

/// Engine A/B status for `side` and the pair's gains (overs are filled in
/// from the meters).
pub(crate) fn ab_status(side: AbSide, gains: AbGains) -> AbStatus {
    AbStatus {
        enabled: true,
        current: Some(side),
        offset_db: gains.offset_db,
        gain_a_db: gains.gain_a_db,
        gain_b_db: gains.gain_b_db,
        headroom_db: gains.headroom_db,
        headroom_bound_db: gains.bound_db,
        overs: Default::default(),
        // The control plane fills in the level, the measurement and the
        // blind mask.
        blind: false,
        level: Default::default(),
        measuring: None,
        measure_error: None,
        error: None,
    }
}

pub(crate) fn side_to_u8(side: AbSide) -> u8 {
    match side {
        AbSide::A => 0,
        AbSide::B => 1,
    }
}

pub(crate) fn u8_to_side(v: u8) -> AbSide {
    match v {
        1 => AbSide::B,
        _ => AbSide::A,
    }
}

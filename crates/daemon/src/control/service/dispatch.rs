//! Dispatch one IPC call to the service methods that carry it out.

use super::follower::FollowerEdit;
use super::helpers::*;
use super::*;

impl Service {
    pub fn dispatch(&self, call: Call) -> Result<Dispatch, RpcError> {
        let _active = self.enter_dispatch()?;
        self.preflight(&call);
        self.dispatch_inner(call)
    }

    /// [`Self::dispatch`] for a call the caller may cancel by setting
    /// `cancel` (a newer call superseding it). Only a custom circuit import
    /// stops early; other calls run to the end.
    pub fn dispatch_cancellable(
        &self,
        call: Call,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Dispatch, RpcError> {
        let _active = self.enter_dispatch()?;
        match call {
            Call::HarmonicsCustomImport {
                expert,
                quick_fit,
                text,
                solver_rate,
                output_rate,
                load,
            } => self
                .import_custom_circuit(
                    &text,
                    solver_rate,
                    output_rate,
                    load,
                    quick_fit.unwrap_or(false),
                    expert,
                    cancel,
                )
                .map(Dispatch::Value),
            call => {
                self.preflight(&call);
                self.dispatch_inner(call)
            }
        }
    }

    /// The tunable cascade preflight ([`config::preflight`]) and the custom
    /// circuit admissions ([`config::preflight_custom`]) for `call`, before
    /// it takes any lock the control path shares: those of the current
    /// config (cheap when their verdicts are kept), the ones the call
    /// carries, and a preset it loads by name. A cold design or admission
    /// then blocks only this call, never the mutation or engine locks.
    pub(super) fn preflight(&self, call: &Call) {
        if reads_only(call) || matches!(call, Call::UploadsRemove { .. }) {
            return;
        }
        // A live custom circuit edit admits on its own worker and answers
        // at once ([`Self::queue_live_custom_edit`]).
        if let Call::SetHarmonics(Some(harmonics)) = call
            && self.queues_live(harmonics)
        {
            return;
        }
        let current = self.config();
        let mut lists = config::tunable_lists(&current);
        let mut custom = config::custom_jobs(&current);
        if let Ok(v) = serde_json::to_value(call) {
            config::tunable_lists_in(&v, &mut lists);
            config::custom_jobs_in(&v, &mut custom);
        }
        if let Call::LoadPreset { name, part } = call
            && let Ok(store) = self.preset_store()
            && let Ok(name) = presets::normalize_name(name)
            && let Ok(preset) = store.scoped(*part).load(&name)
            && let Ok(v) = serde_json::to_value(&preset)
        {
            config::tunable_lists_in(&v, &mut lists);
            config::custom_jobs_in(&v, &mut custom);
        }
        if custom.is_empty() {
            config::preflight(&lists);
        } else {
            // Side by side: neither waits on the other's cold work.
            std::thread::scope(|s| {
                s.spawn(|| config::preflight_custom(&custom));
                config::preflight(&lists);
            });
        }
    }

    pub(super) fn dispatch_inner(&self, call: Call) -> Result<Dispatch, RpcError> {
        let value = match call {
            Call::Status => to_value(&self.status()),
            Call::GetConfig => to_value(&self.config()),
            Call::SetConfig(cfg) => self.on_set_config(cfg),
            Call::SetCodec(codec) => {
                self.edit_chain(|cfg| cfg.chain.codec = codec)?;
                Ok(Value::Null)
            }
            Call::SetSpeaker(speaker) => {
                self.set_speaker(speaker)?;
                Ok(Value::Null)
            }
            Call::SetCrossfeed(mut crossfeed) => {
                let mut tracker = self.snapshot_tracker();
                if let Err(e) =
                    crate::control::uploads::snapshot_crossfeed(&mut tracker, &mut crossfeed)
                {
                    self.rollback_snapshot(tracker);
                    return Err(e);
                }
                match self.edit_chain(|cfg| cfg.chain.crossfeed = crossfeed) {
                    Ok(_) => Ok(Value::Null),
                    Err(e) => {
                        self.rollback_snapshot(tracker);
                        Err(e)
                    }
                }
            }
            Call::SetEq(eq) => {
                self.edit_chain(|cfg| cfg.chain.eq = eq)?;
                Ok(Value::Null)
            }
            Call::SetConvolution(mut conv) => {
                let mut tracker = self.snapshot_tracker();
                if let Err(e) =
                    crate::control::uploads::snapshot_convolutions(&mut tracker, &mut conv)
                {
                    self.rollback_snapshot(tracker);
                    return Err(e);
                }
                match self.edit_chain(|cfg| cfg.chain.convolution = conv) {
                    Ok(warnings) => Ok(conv_notes(warnings)),
                    Err(e) => {
                        self.rollback_snapshot(tracker);
                        Err(e)
                    }
                }
            }
            Call::SetConvolutionSafety(safety) => self
                .edit_chain(|cfg| cfg.convolution_safety = safety)
                .map(conv_notes),
            Call::SetUpsampler(upsampler) => {
                self.edit_chain(|cfg| cfg.chain.upsampler = upsampler)?;
                Ok(Value::Null)
            }
            Call::SetPitch(pitch) => {
                self.edit_chain(|cfg| cfg.chain.pitch = pitch)?;
                Ok(Value::Null)
            }
            Call::DetectTuning => to_value(&self.engine.detect_tuning().map_err(engine_error)?),
            Call::SetHarmonics(harmonics) => {
                // Only custom circuit values changed: swap them in live.
                if let Some(queued) = self.queue_live_custom_edit(&harmonics) {
                    return queued.map(Dispatch::Value);
                }
                self.edit_chain(|cfg| cfg.chain.harmonics = harmonics)?;
                Ok(Value::Null)
            }
            Call::HarmonicsPresets => to_value(&audivane_protocol::harmonics_presets()),
            Call::HarmonicsSystems => to_value(&audivane_protocol::harmonics_systems()),
            Call::HarmonicsCircuitPresets => to_value(&audivane_protocol::circuit_presets()),
            // A blind test: nothing that could give the side away (the
            // engine is not even asked, so its analysis stops).
            Call::HarmonicsLive if self.ab_blind_active(&self.config()) => {
                to_value(&crate::engine::harmonics_live::empty_frame(
                    audivane_protocol::ipc::HarmonicsLiveState::Hidden,
                    0,
                    0,
                ))
            }
            Call::HarmonicsLive => match self.engine.harmonics_live() {
                Some(frame) => to_value(&frame),
                None => Err(RpcError {
                    code: RpcError::BAD_STATE,
                    message: "the harmonics live view needs the audio engine".into(),
                }),
            },
            Call::HarmonicsFitSources { config } => self.harmonics_fit_sources(config),
            Call::HarmonicsStockCurveGain { config, device_id } => {
                let rate = self.engine.snapshot().output_rate;
                let rate = if rate > 0 { f64::from(rate) } else { 96_000.0 };
                to_value(
                    &audivane_dsp_core::harmonics::stock_curve_input_gain_db(
                        &config, &device_id, rate,
                    )
                    .map_err(invalid_params)?,
                )
            }
            Call::HarmonicsFitStart { config, device_id } => {
                self.start_harmonics_fit(config, device_id)
            }
            Call::HarmonicsFitPoll { job } => self.poll_harmonics_fit(&job),
            Call::HarmonicsFitCancel { job } => self.cancel_harmonics_fit(&job),
            Call::HarmonicsFitApply { job } => self.apply_harmonics_fit(&job),
            Call::HarmonicsCustomReset => to_value(
                &u32::try_from(
                    audivane_dsp_core::harmonics::circuit::custom::play::reset_latches(),
                )
                .unwrap_or(u32::MAX),
            ),
            Call::HarmonicsCustomImport {
                expert,
                quick_fit,
                text,
                solver_rate,
                output_rate,
                load,
            } => self.import_custom_circuit(
                &text,
                solver_rate,
                output_rate,
                load,
                quick_fit.unwrap_or(false),
                expert,
                &Arc::new(AtomicBool::new(false)),
            ),
            Call::HarmonicsReadout {
                config,
                clip_only,
                sweep,
                sweep_freq_hz,
                sweep_level_dbfs,
            } => {
                self.on_harmonics_readout(config, clip_only, sweep, sweep_freq_hz, sweep_level_dbfs)
            }
            Call::HarmonicsSpectrum {
                config,
                freq_hz,
                level_dbfs,
                traces,
                range_hz,
            } => self.on_harmonics_spectrum(config, freq_hz, level_dbfs, traces, range_hz),
            Call::SetLimiter(limiter) => {
                self.edit_chain(|cfg| cfg.chain.limiter = limiter)?;
                Ok(Value::Null)
            }
            Call::SetDspEnabled { enabled } => {
                self.edit(|cfg| cfg.dsp_enabled = enabled)?;
                Ok(Value::Null)
            }
            // Targeted edits for what a client would otherwise send a whole
            // (possibly stale) config for: only their own field changes.
            Call::SetOutput(output) => {
                self.edit_chain(|cfg| cfg.chain.output = output)?;
                Ok(Value::Null)
            }
            Call::SetFormats(formats) => {
                self.edit(|cfg| cfg.formats = formats)?;
                Ok(Value::Null)
            }
            Call::SetKeepDacAwake { enabled } => {
                self.edit(|cfg| cfg.outputs.keep_dac_awake = enabled)?;
                Ok(Value::Null)
            }
            Call::SetLeadMode(mode) => self.set_lead_mode(mode),
            Call::SetRate(rate) => {
                self.edit(|cfg| cfg.rate = rate)?;
                Ok(Value::Null)
            }
            Call::SetDevice {
                device,
                output_channels,
            } => self.on_set_device(device, output_channels),
            Call::SetAb(ab) => {
                let (status, notes) = self.set_ab(ab)?;
                with_notes(to_value(&status)?, notes)
            }
            Call::AbSelect { side, crossfade_ms } => {
                let status = self.ab_select(side, crossfade_ms)?;
                to_value(&status)
            }
            Call::AbBlind { enabled } => to_value(&self.set_ab_blind(enabled)?),
            Call::AbMeasure {
                max_seconds,
                cancel,
                accept,
            } => to_value(&self.ab_measure(max_seconds, cancel, accept)?),
            Call::SetVolume {
                volume_db,
                balance_db,
                muted,
            } => self.set_volume(Some(volume_db), Some(balance_db), Some(muted), None),
            Call::SetVolumeGuarded {
                volume_db,
                balance_db,
                muted,
                if_instance,
                if_revision,
            } => self.set_volume(
                volume_db,
                balance_db,
                muted,
                Some((if_instance, if_revision)),
            ),
            Call::GetHardwareVolume => self.get_hardware_volume(),
            Call::SetHardwareVolume {
                device,
                card_token,
                level_db,
            } => self.set_hardware_volume(&device, &card_token, level_db),
            Call::StepHardwareVolume {
                device,
                card_token,
                up,
            } => self.change_hardware_volume(
                &device,
                &card_token,
                crate::control::hardware_volume::MixerChange::Step { up },
            ),
            Call::SetVarispeed {
                enabled,
                speed,
                ramp_ms,
                keep_pitch,
            } => self.set_varispeed(enabled, speed, ramp_ms, keep_pitch),
            Call::SetStems {
                enabled,
                model,
                layout,
                precision,
                bank,
                controls,
                reset,
                residual,
                fallback,
                retry,
            } => self.set_stems(stems::StemsEdit {
                enabled,
                model,
                layout,
                precision,
                bank,
                controls,
                reset,
                residual,
                fallback,
                retry,
            }),
            Call::ListStemsModels => self.list_stems_models(),
            Call::ImportStemsModel { path } => self.import_stems_model(&path),
            Call::RemoveStemsModel { id } => self.remove_stems_model(&id),
            Call::UploadsList => self.uploads_list(),
            Call::UploadsRemove {
                path,
                ignore_presets,
            } => self.uploads_remove(&path, ignore_presets),
            Call::GetOutputEq => self.get_output_eq(),
            Call::SetOutputEq {
                output_id,
                revision,
                mode,
                profile,
            } => self.set_output_eq(&output_id, &revision, mode, profile),
            Call::GetFollowerLimit => self.follower_limit(None),
            Call::SetMaxFollowers { max_followers } => self.follower_limit(Some(max_followers)),
            Call::SetFollower {
                device,
                if_output_id,
                remove,
                enabled,
                trim_ms,
                volume_db,
                output_channels,
                follow_volume,
                chain_patch,
                period_ms,
            } => self.set_follower(
                device,
                if_output_id.as_deref(),
                remove,
                FollowerEdit {
                    enabled,
                    trim_ms,
                    volume_db,
                    output_channels,
                    follow_volume,
                    chain_patch,
                    period_ms,
                },
            ),
            Call::ListStreams => to_value(&self.streams()),
            Call::ListPresets => to_value(&self.list_presets()?),
            Call::GetPreset { name, part } => to_value(&self.get_preset(&name, part)?),
            Call::SavePreset {
                name,
                overwrite,
                part,
                parts,
            } => to_value(&self.save_preset(&name, overwrite, part, parts)?),
            Call::LoadPreset { name, part } => self.load_preset(&name, part).map(conv_notes),
            Call::BlankPreset { part } => self.blank_preset(part).map(conv_notes),
            Call::DeletePreset { name, part } => {
                self.delete_preset(&name, part)?;
                Ok(Value::Null)
            }
            Call::RenamePreset { from, to, part } => {
                to_value(&self.rename_preset(&from, &to, part)?)
            }
            Call::ImportApo { name, text } => to_value(&self.import_apo(&name, &text)?),
            Call::ListDevices => to_value(&self.devices()),
            Call::AssignDevices { assignments } => {
                self.assign_devices(assignments)?;
                Ok(Value::Null)
            }
            Call::Route { target, sink } => {
                self.route(target, sink)?;
                Ok(Value::Null)
            }
            Call::SetStreamVolume {
                node,
                volume_db,
                muted,
            } => to_value(&self.set_stream_volume(node, volume_db, muted)?),
            Call::SetRoutingMode(mode) => {
                self.edit(|cfg| cfg.routing = mode)?;
                Ok(Value::Null)
            }
            Call::NowPlaying => to_value(&self.now_playing()),
            Call::SelfTest => {
                let result = self.engine.selftest().map_err(engine_error)?;
                to_value(&result)
            }
            Call::MeasurePlay(req) => {
                let status = self
                    .measurer
                    .play(Arc::clone(&self.engine), self.config(), req)
                    .map_err(engine_error)?;
                to_value(&status)
            }
            Call::MeasureStop => to_value(&self.measurer.stop()),
            Call::MeasureStatus => to_value(&self.measurer.status()),
            Call::MeasureRun(req) => to_value(&self.measurer.call(
                Arc::clone(&self.engine),
                self.config(),
                req,
            )),
            Call::BundleLoad { path } => self.bundle_load(&path),
            Call::BundleUnload => {
                let notes = self.bundle_unload()?;
                if notes.is_empty() {
                    Ok(Value::Null)
                } else {
                    with_notes(Value::Object(serde_json::Map::new()), notes)
                }
            }
            Call::BundleShow => to_value(&self.calibration_status(&self.config())),
            Call::BundleAb { path } => {
                let (status, notes) = self.bundle_ab(path.as_deref())?;
                with_notes(to_value(&status)?, notes)
            }
            Call::BundleGain { device, gain_db } => self.bundle_gain(device.as_deref(), gain_db),
            Call::BundleEnable { on } => self.bundle_enable(on),
            Call::ConvResponse { side, device } => self.on_conv_response(side, device),
            Call::UpsamplerResponse {
                config,
                source_rate,
                window,
                stage,
            } => self.on_upsampler_response(config, source_rate, window, stage),
            Call::ResolveDesign { preset } => {
                let design = audivane_dsp_core::upsampling::design::catalogue::by_name(&preset)
                    .ok_or_else(|| invalid_params(format!("unknown filter preset {preset:?}")))?;
                to_value(&audivane_protocol::StoredDesign::based_on(preset, design))
            }
            Call::CheckDesign {
                design,
                target,
                source_rate,
            } => self.on_check_design(design, target, source_rate),
            Call::Meters => to_value(&self.meters()),
            Call::ReleaseDevice => {
                let _mutation = self.lock_mutation();
                self.engine.release_device().map_err(engine_error)?;
                // Our sinks disappear with the device: a session default
                // pointing at them would leave the machine silent until the
                // device is acquired again. Give the default back now.
                let cfg = self.config();
                self.apply_routing_locked(&cfg);
                Ok(Value::Null)
            }
            Call::AcquireDevice => {
                let _mutation = self.lock_mutation();
                self.engine.acquire_device().map_err(engine_error)?;
                let cfg = self.config();
                self.apply_routing_locked(&cfg);
                Ok(Value::Null)
            }
            Call::PlayWindowsInput { sink, source } => {
                if self.engine.windows_endpoint_status().is_none() {
                    return Err(RpcError {
                        code: RpcError::BAD_STATE,
                        message: "Windows inputs need the engine on Windows".into(),
                    });
                }
                self.engine.play_windows_input(sink, source);
                Ok(Value::Null)
            }
            Call::Subscribe { topics } => return Ok(Dispatch::Subscribe(topics)),
            Call::Shutdown => {
                log::info!("shutdown requested over IPC");
                self.begin_shutdown();
                self.shutdown.request();
                return Ok(Dispatch::Shutdown);
            }
        }?;
        Ok(Dispatch::Value(value))
    }

    /// [`Call::SetConfig`]: a whole config from a client.
    fn on_set_config(&self, mut cfg: EngineConfig) -> Result<Value, RpcError> {
        if cfg.device.trim().is_empty()
            && let Some(device) = config::default_playback_device()
        {
            cfg.device = device;
        }
        // Normalized and validated in `apply_config`, after the live
        // level has replaced the incoming one.
        self.apply_config(cfg)
    }

    /// `config` with the output calibration the playing side takes it at
    /// for the load in use ([`crate::api::Engine::load_level_db`]).
    fn load_calibrated(&self, mut config: HarmonicsConfig) -> (HarmonicsConfig, f64) {
        let level = self.engine.load_level_db(&config).unwrap_or(0.0);
        audivane_dsp_core::harmonics::calibration::trim_to_load(&mut config, level);
        (config, level)
    }

    /// [`Call::HarmonicsReadout`]: the stage's measured and simulated figures.
    fn on_harmonics_readout(
        &self,
        config: Option<HarmonicsConfig>,
        clip_only: bool,
        sweep: bool,
        sweep_freq_hz: Option<f64>,
        sweep_level_dbfs: Option<f64>,
    ) -> Result<Value, RpcError> {
        // Runs without the mutation lock: it only reads the config
        // and simulates the stage's slow layers (milliseconds when
        // cached; a few hundred milliseconds for a tape layer not
        // seen yet, on up to four threads).
        let playing = config.is_none() || config.as_ref() == self.config().chain.harmonics.as_ref();
        let config = match config {
            Some(c) => {
                config::validate_harmonics("config", &c).map_err(invalid_params)?;
                c
            }
            None => self.config().chain.harmonics.unwrap_or(HarmonicsConfig {
                enabled: false,
                ..HarmonicsConfig::blank()
            }),
        };
        let snap = self.engine.snapshot();
        let rate = if snap.output_rate > 0 {
            f64::from(snap.output_rate)
        } else {
            96_000.0
        };
        if clip_only {
            // Trials share the requested wiring's reference. No live load
            // correction or master level can change it between requests.
            let mut clip = audivane_dsp_core::harmonics::wiring_clip_readout(&config, rate)
                .map_err(|e| invalid_params(e.to_string()))?;
            clip.stale = self.custom_live_settling();
            return to_value(&clip);
        }
        // At the volume now, with the drive following it, calibrated for
        // the load in use as it plays.
        let (config, load_level) = self.load_calibrated(config);
        let config = audivane_dsp_core::harmonics::at_wiring_volume(
            &config,
            self.master_level_db(&self.config()),
        );
        let readout = if sweep {
            audivane_dsp_core::harmonics::wiring_readout(
                &config,
                rate,
                Some(audivane_dsp_core::harmonics::ReadoutSweeps {
                    level_sweep_hz: sweep_freq_hz,
                    freq_sweep_dbfs: sweep_level_dbfs,
                }),
            )
        } else {
            audivane_dsp_core::harmonics::wiring_readout(&config, rate, None)
        }
        .map_err(|e| invalid_params(e.to_string()))?;
        // The playing graph while a live custom circuit edit settles: the
        // revision playing until then, marked stale (B19).
        let mut readout = readout;
        // A pending correction can land between calibration trials.
        // Undo only the exact output attenuation used for this readout,
        // keeping the physical load and explicit compensation in the gain.
        if let Some(gain) = readout
            .clip_probe
            .as_mut()
            .and_then(|p| p.quiet_gain_db.as_mut())
        {
            *gain += load_level;
        }
        readout.stale = playing && self.custom_live_settling();
        to_value(&readout)
    }

    /// [`Call::HarmonicsSpectrum`]: one sine's harmonics through the stage.
    fn on_harmonics_spectrum(
        &self,
        config: Option<HarmonicsConfig>,
        freq_hz: f64,
        level_dbfs: f64,
        traces: Vec<audivane_protocol::ipc::HarmonicsSpectrumTrace>,
        range_hz: Option<[f64; 2]>,
    ) -> Result<Value, RpcError> {
        // As the readout: without the mutation lock, read-only
        // (milliseconds cached or without tape layers; up to a few
        // tenths of a second for tape layers at 768 kHz).
        let cfg = self.config();
        let config = match config {
            Some(c) => {
                config::validate_harmonics("config", &c).map_err(invalid_params)?;
                c
            }
            None => cfg.chain.harmonics.clone().unwrap_or(HarmonicsConfig {
                enabled: false,
                ..HarmonicsConfig::blank()
            }),
        };
        let config = audivane_dsp_core::harmonics::at_wiring_volume(
            &self.load_calibrated(config).0,
            self.master_level_db(&cfg),
        );
        let snap = self.engine.snapshot();
        let rate = if snap.output_rate > 0 {
            f64::from(snap.output_rate)
        } else {
            96_000.0
        };
        let output = &cfg.chain.output;
        let (source_bits, source_rate_hz) = self.source_word(&snap, &self.facts());
        let word = audivane_protocol::ipc::HarmonicsSpectrumWord {
            bits: snap.dither_bits.unwrap_or(output.bits),
            dither: output.dither,
            source_bits,
            source_rate_hz,
        };
        if let Some(range_hz) = range_hz {
            let bins = audivane_dsp_core::harmonics::wiring_spectrum_bins(
                &config, rate, freq_hz, level_dbfs, &traces, word, range_hz,
            )
            .map_err(|e| invalid_params(e.to_string()))?;
            return to_value(&bins);
        }
        let spectrum = audivane_dsp_core::harmonics::wiring_spectrum(
            &config, rate, freq_hz, level_dbfs, &traces, word,
        )
        .map_err(|e| invalid_params(e.to_string()))?;
        to_value(&spectrum)
    }

    /// [`Call::SetDevice`]: the output device and, when given, its pair.
    fn on_set_device(
        &self,
        device: String,
        output_channels: Option<audivane_protocol::ipc::OutputChannels>,
    ) -> Result<Value, RpcError> {
        let device = if device.trim().is_empty() {
            config::default_playback_device().unwrap_or(device)
        } else {
            device
        };
        if let Some(pair) = output_channels {
            if let Some(e) = pair.error() {
                return Err(invalid_params(e));
            }
            // Known for the device that is open (or was probed).
            if let Some(caps) = self.engine.snapshot().device_caps
                && caps.device == device
                && let Some(e) = pair.fit_error(&device, caps.channels_max)
            {
                return Err(invalid_params(e));
            }
        }
        self.edit(|cfg| {
            // The pair belongs to the device: another device starts
            // from its first two channels unless one is given.
            if output_channels.is_some() || cfg.device != device {
                cfg.output_channels = output_channels;
            }
            cfg.device = device;
        })?;
        Ok(Value::Null)
    }

    /// Select `device` only while the config names none: the check and the
    /// edit share the mutation lock, so a device the user picked meanwhile
    /// stays. Returns whether `device` was selected.
    pub fn adopt_device_if_empty(&self, device: String) -> Result<bool, RpcError> {
        let _mutation = self.lock_mutation();
        if !self.config().device.trim().is_empty() {
            return Ok(false);
        }
        self.edit_locked(
            |cfg| {
                cfg.output_channels = None;
                cfg.device = device;
            },
            None,
        )?;
        Ok(true)
    }

    /// [`Call::ConvResponse`]: the loaded IRs' curves at the graph rate.
    fn on_conv_response(
        &self,
        side: Option<AbSide>,
        device: Option<String>,
    ) -> Result<Value, RpcError> {
        // Without the mutation lock: it only reads the config, and
        // the engine's IR cache holds the files at the graph rate.
        let cfg = self.config();
        let (chain, side, device) =
            crate::control::conv_response::chain_for(&cfg, side, device.as_deref())
                .map_err(invalid_params)?;
        let snap = self.engine.snapshot();
        let rate = if snap.graph_rate > 0 {
            snap.graph_rate
        } else {
            cfg.rate.default_rate.max(8_000)
        };
        let loaded = self
            .engine
            .load_conv(&chain.convolution, rate)
            .map_err(engine_error)?;
        let computed = self
            .conv_response_cache
            .get(loaded, rate, crate::engine::DEFAULT_CHANNELS)
            .map_err(invalid_params)?;
        to_value(&crate::control::conv_response::reply(
            &chain, &computed, rate, side, device,
        ))
    }

    /// [`Call::UpsamplerResponse`]: the engine upsampler's measured response
    /// for a design at a source rate, optionally zoomed to a window, or one
    /// stage of a tunable cascade alone.
    fn on_upsampler_response(
        &self,
        config: Option<UpsamplerConfig>,
        source_rate: Option<u32>,
        window: Option<ResponseWindowRequest>,
        stage: Option<u32>,
    ) -> Result<Value, RpcError> {
        // Deliberately runs without the mutation lock: building and
        // flushing a long kernel can take a while, and this only reads
        // the current configuration.
        let active = self.config();
        let config = config.unwrap_or_else(|| active.chain.upsampler.clone());
        let output = self.effective_output(&active);
        let config = config::resolve_upsampler_for_output(&config, &output);
        let snap = self.engine.snapshot();
        let source_rate = source_rate.unwrap_or(if snap.graph_rate > 0 {
            snap.graph_rate
        } else {
            44_100
        });
        let top = audivane_protocol::MAX_OUTPUT_RATE;
        if !(8_000..=top).contains(&source_rate) {
            return Err(invalid_params(format!(
                "source_rate must be between 8000 and {top} Hz (got {source_rate})"
            )));
        }
        // An explicit config must obey the same kernel limits as the
        // active chain (taps, cutoff, beta, target), not just the
        // resolved ratio.
        config::validate_upsampler_at(
            "upsampler",
            &config,
            &[source_rate],
            config::rational_pipelines(active.ab.is_some()),
        )
        .map_err(invalid_params)?;
        if let Some(stage) = stage {
            return self.on_tunable_stage_response(&active, &config, source_rate, window, stage);
        }
        // On a probed device, measure where the engine would open it
        // for this source rate (1:1 when PipeWire converts it first).
        let mut rates = active.rate.allowed_rates.clone();
        rates.push(source_rate);
        rates.sort_unstable();
        rates.dedup();
        let device_landings =
            crate::engine::source_landings(&active, &config, snap.device_caps.as_ref(), &rates);
        let config = match device_landings
            .iter()
            .find(|l| l.source_rate == source_rate)
        {
            Some(l) => UpsamplerConfig {
                target: landing_target(l.ratio, source_rate),
                ..config
            },
            None => config,
        };
        let ratio = resolve_rate_ratio(config.target, source_rate);
        let integer_ok = ratio
            .as_integer()
            .is_none_or(|r| (1..=audivane_protocol::MAX_INTEGER_RATIO).contains(&r));
        if !integer_ok || ratio.output_rate(source_rate).is_none() {
            return Err(invalid_params(format!(
                "this design resolves to an unsupported ratio {ratio} at {source_rate} Hz"
            )));
        }
        if let Some(window) = &window {
            // The response is plotted up to the grid's Nyquist for
            // rational ratios, the output Nyquist otherwise.
            let nyquist_out = f64::from(source_rate) * f64::from(ratio.up) / 2.0;
            validate_response_window(window, nyquist_out).map_err(invalid_params)?;
        }
        // The block the engine builds its chain with at this rate:
        // the measured latency counts it, as the live one does.
        let max_block = audivane_protocol::chain_max_block(active.quantum, source_rate);
        let pipelines = config::rational_pipelines(active.ab.is_some());
        let bridge = if ratio.is_integer() {
            None
        } else {
            use audivane_dsp_core::upsampling::design::{self, BuildContext};
            let named = design::Named::of(&config).map_err(|e| invalid_params(e.to_string()))?;
            let cx = BuildContext {
                source_rate,
                ratio,
                channels: 2,
                max_block,
                pipelines,
                output,
                workspace: design::budget::design_workspace(),
            };
            design::searched_feasibility(&named.design, &cx)
                .map_err(|e| invalid_params(e.to_string()))?
                .bridge
        };
        let key = (
            config.clone(),
            source_rate,
            max_block,
            pipelines,
            bridge,
            None,
        );
        let measured = match self.cached_upsampler_response(&key) {
            Some(measured) => measured,
            None => {
                let measured = Arc::new(
                    audivane_dsp_core::upsampling::resample::measure_upsampler_for_playback(
                        &config,
                        source_rate,
                        max_block,
                        pipelines,
                    )
                    .map_err(invalid_params)?,
                );
                self.store_upsampler_response(key, Arc::clone(&measured));
                measured
            }
        };
        let mut response = measured.with_window(window);
        if let (Some(plan), Some(wire)) = (measured.plan(), response.plan.as_mut()) {
            wire.cpu_load = plan
                .callback
                .seconds(
                    crate::control::cpu_budget::machine(),
                    source_rate,
                    max_block,
                )
                .ok()
                .map(|secs| crate::control::cpu_budget::thread_load(secs, &active))
                .filter(|l| l.is_finite());
        }
        response.device_landings = device_landings;
        to_value(&response)
    }

    /// [`Call::UpsamplerResponse`] with `stage`: that stage of the tunable
    /// cascade `config` designs, alone, as the whole list from
    /// `source_rate` uses it, at its own rates; cached with the stage in
    /// the key, its zoom window up to the stage's output Nyquist.
    fn on_tunable_stage_response(
        &self,
        active: &EngineConfig,
        config: &UpsamplerConfig,
        source_rate: u32,
        window: Option<ResponseWindowRequest>,
        stage: u32,
    ) -> Result<Value, RpcError> {
        use audivane_dsp_core::upsampling::design::{self, FilterDesign};
        let named = design::Named::of(config).map_err(|e| invalid_params(e.to_string()))?;
        let FilterDesign::TunableCascade(t) = &named.design else {
            return Err(invalid_params(
                "stage needs a tunable cascade design".to_string(),
            ));
        };
        if stage as usize >= t.stages.len() {
            return Err(invalid_params(format!(
                "stage must be below {} (got {stage})",
                t.stages.len()
            )));
        }
        let nyquist_out = f64::from(source_rate) * f64::from(1u32 << (stage + 1)) / 2.0;
        if let Some(window) = &window {
            validate_response_window(window, nyquist_out).map_err(invalid_params)?;
        }
        let max_block = audivane_protocol::chain_max_block(active.quantum, source_rate);
        let pipelines = config::rational_pipelines(active.ab.is_some());
        let key = (
            config.clone(),
            source_rate,
            max_block,
            pipelines,
            None,
            Some(stage),
        );
        let measured = match self.cached_upsampler_response(&key) {
            Some(measured) => measured,
            None => {
                let measured = Arc::new(
                    audivane_dsp_core::upsampling::resample::measure_tunable_stage(
                        config,
                        source_rate,
                        stage as usize,
                    )
                    .map_err(invalid_params)?,
                );
                self.store_upsampler_response(key, Arc::clone(&measured));
                measured
            }
        };
        to_value(&measured.with_window(window))
    }

    /// [`Call::CheckDesign`]: whether a stored design can play at a target.
    fn on_check_design(
        &self,
        design: audivane_protocol::StoredDesign,
        target: Option<audivane_protocol::RateTarget>,
        source_rate: Option<u32>,
    ) -> Result<Value, RpcError> {
        // Runs without the mutation lock. Only accepted designs need
        // the driver's potentially expensive automatic length searches.
        let active = self.config();
        let output = self.effective_output(&active);
        let caps = self.engine.snapshot().device_caps;
        to_value(&config::check_design(
            &design,
            target,
            source_rate,
            &active,
            &output,
            crate::control::cpu_budget::machine(),
            |up| {
                caps.as_ref()
                    .and_then(|caps| crate::engine::preview_landings(&active, up, Some(caps)))
            },
        ))
    }
}

/// The target that resolves to exactly `ratio` at `source_rate`: off at
/// 1:1, a multiple for an integer ratio, else the output rate.
pub(super) fn landing_target(ratio: RateRatio, source_rate: u32) -> audivane_protocol::RateTarget {
    use audivane_protocol::RateTarget;
    if ratio.is_unity() {
        RateTarget::Off
    } else if let Some(k) = ratio.as_integer() {
        RateTarget::Ratio(k)
    } else {
        ratio
            .output_rate(source_rate)
            .map_or(RateTarget::Off, RateTarget::Rate)
    }
}

/// A zoom window must be finite, inside 0 .. output Nyquist and non-empty.
pub(super) fn validate_response_window(
    window: &ResponseWindowRequest,
    nyquist_out: f64,
) -> Result<(), String> {
    let (lo, hi) = (window.f_lo_hz, window.f_hi_hz);
    if !lo.is_finite() || !hi.is_finite() {
        return Err("window frequencies must be finite".into());
    }
    if lo < 0.0 || hi > nyquist_out {
        return Err(format!(
            "window must lie within 0 .. {nyquist_out} Hz (got {lo} .. {hi} Hz)"
        ));
    }
    if lo >= hi {
        return Err(format!(
            "window needs f_lo_hz < f_hi_hz (got {lo} .. {hi} Hz)"
        ));
    }
    Ok(())
}

/// Calls that change nothing, often polled, or that design only what they
/// report and hold no control lock: no preflight.
fn reads_only(call: &Call) -> bool {
    matches!(
        call,
        // Off the control locks already: a response designs at the one
        // rate it measures, a check at the rates it reports.
        Call::UpsamplerResponse { .. }
            | Call::CheckDesign { .. }
            | Call::ResolveDesign { .. }
            | Call::Status
            | Call::GetConfig
            | Call::Meters
            | Call::HarmonicsLive
            | Call::HarmonicsPresets
            | Call::HarmonicsSystems
            | Call::HarmonicsCircuitPresets
            | Call::HarmonicsCustomReset
            | Call::HarmonicsFitPoll { .. }
            | Call::NowPlaying
            | Call::MeasureStatus
            | Call::ListStreams
            | Call::ListDevices
            | Call::ListPresets
            | Call::GetPreset { .. }
            | Call::ListStemsModels
            | Call::UploadsList
            | Call::GetFollowerLimit
            | Call::GetOutputEq
            | Call::GetHardwareVolume
            | Call::BundleShow
            | Call::Subscribe { .. }
    )
}

#[cfg(test)]
mod calibration_tests {
    use super::*;
    use crate::engine::waiting::WaitingEngine;
    use audivane_protocol::ipc::{HarmonicsClipReadout, HarmonicsClipStatus};

    #[test]
    fn clip_only_dispatch_skips_grids_and_keeps_the_trial_off_the_playing_path() {
        let cfg = EngineConfig::default();
        let service = Service::new(
            Arc::new(WaitingEngine::new(cfg.clone(), "offline".into())),
            cfg,
            None,
            None,
            None,
            ShutdownFlag::new(),
        );
        let run = |post_gain_db: f64| {
            let config = HarmonicsConfig {
                post_gain_db,
                ..HarmonicsConfig::blank()
            };
            let call: Call = serde_json::from_value(serde_json::json!({
                "method": "harmonics_readout",
                "params": { "config": config, "clip_only": true }
            }))
            .unwrap();
            let Dispatch::Value(reply) = service.dispatch(call).unwrap() else {
                panic!()
            };
            assert!(reply.get("points").is_none());
            let readout: HarmonicsClipReadout = serde_json::from_value(reply).unwrap();
            assert_eq!(readout.rate_hz, 96_000.0);
            assert_eq!(readout.amp_clip_db, None);
            let probe = readout.clip_probe.unwrap();
            assert_eq!(probe.status, HarmonicsClipStatus::NoCrossing);
            probe.quiet_gain_db.unwrap()
        };
        let before = service.config();
        assert!((run(3.0) - run(0.0) - 3.0).abs() < 1e-9);
        assert_eq!(service.config(), before);
    }
}

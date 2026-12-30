//! The status snapshot, live streams and meters.

use super::*;
use crate::api::EngineSnapshot;
use crate::control::graph::StreamFact;
use audivane_protocol::ipc::{StageOverlapState, StageOverlapStatus};

impl Service {
    pub fn status(&self) -> Status {
        let (cfg, (preset, part_presets), (applied, revision)) = {
            let guard = self.lock_config();
            let preset = self.preset_state(&guard);
            let levels = self.level_state_locked(&guard);
            (guard.clone(), preset, levels)
        };
        let snap = self.engine.snapshot();
        let facts = self.facts();
        let pipewire_reconnecting = self.engine.pipewire_reconnecting();
        #[cfg(target_os = "linux")]
        let pipewire_reconnecting =
            pipewire_reconnecting || self.graph.as_ref().is_some_and(|graph| !graph.is_running());

        let graph_rate = if snap.graph_rate > 0 {
            snap.graph_rate
        } else {
            cfg.rate.default_rate
        };
        let rate_ratio = if snap.graph_rate > 0 {
            snap.ratio
        } else if cfg.dsp_enabled {
            resolve_rate_ratio(cfg.chain.upsampler.target, graph_rate)
        } else {
            RateRatio::ONE
        };
        let ratio = rate_ratio.as_integer().unwrap_or(0);
        let output_rate = if snap.output_rate > 0 {
            snap.output_rate
        } else {
            rate_ratio.output_rate(graph_rate).unwrap_or(graph_rate)
        };
        let quantum = if snap.quantum > 0 {
            snap.quantum
        } else {
            audivane_protocol::scaled_quantum(cfg.quantum, graph_rate)
        };
        let device = if snap.device.is_empty() {
            cfg.device.clone()
        } else {
            snap.device.clone()
        };

        let (active_sink, mut streams) = Self::sink_streams(&snap, &facts);
        if cfg!(windows) {
            // A Windows session's rate is its endpoint's shared mix format,
            // not what the app opened (an exclusive client, a player's
            // file): no resampling is inferred from it.
            for stream in &mut streams {
                stream.rate = None;
            }
        }
        let sink_view = active_sink
            .and_then(|choice| facts.sink(choice))
            .map(|sink| SinkView {
                node: sink.node,
                volume: sink.volume,
                muted: sink.muted,
                channels: sink.channels,
            });
        let native_bits = self.playing_native_bits();
        let passthrough: Passthrough =
            passthrough::compute(&snap, &streams, sink_view.as_ref(), native_bits);
        let (source_bits, _) = self.source_word(&snap, &facts);

        let overload_ab_off = cfg.ab.is_some() && self.lock_overload().plan(&cfg).ab.is_none();
        let ab = if overload_ab_off {
            Some(self.ab_status())
        } else {
            snap.ab
                .clone()
                .map(|status| self.decorate_ab(status, &cfg))
                .or_else(|| {
                    cfg.ab
                        .as_ref()
                        .map(|_| self.ab_status())
                        .filter(|status| status.enabled)
                })
        };
        let volume = Some(self.volume_status(&cfg, applied, revision));
        let stage_overlap_delay =
            if snap.state == EngineState::Playing && snap.active_sink == Some(SinkChoice::Dsp) {
                self.engine.stage_overlap_delay_out_frames()
            } else {
                0
            };
        let stage_overlap = StageOverlapStatus {
            requested_frames: cfg.stage_overlap_frames,
            delay_out_frames: stage_overlap_delay,
            state: if stage_overlap_delay > 0 {
                StageOverlapState::Active
            } else if cfg.stage_overlap_frames > 0 {
                StageOverlapState::Unavailable
            } else {
                StageOverlapState::Off
            },
        };
        let overload = self.overload_report_at(&snap, cfg.dsp_enabled);
        let cap_landing = crate::control::overload::class_ab::CapLanding::main(
            snap.chain_swap_seq,
            snap.graph_rate,
            snap.output_rate,
        );
        let circuit_floor = if cfg.dsp_enabled {
            self.lock_overload()
                .floor_report_at(&cfg, cap_landing)
                .cloned()
                .or_else(|| self.engine.circuit_floor_warning())
        } else {
            None
        };

        // One lock: a second one in the literal below would deadlock (the
        // first guard lives to the end of the statement).
        let upsampler_rates = self.lock_rate_plan().rows.clone();
        let windows_shared_format = if cfg!(windows) {
            facts.windows_shared_format.clone().or_else(|| {
                Some(audivane_protocol::ipc::WindowsSharedFormat {
                    requested_rate: cfg.rate.default_rate,
                    ..Default::default()
                })
            })
        } else {
            None
        };
        Status {
            measure_run: Some(true),
            measure_output_pairs: Some(true),
            measure_output_device: self.engine.open_endpoint_id().map(|id| id.to_string()),
            version: env!("CARGO_PKG_VERSION").to_string(),
            state: snap.state,
            device,
            // A queued config write that failed is a recent recoverable error:
            // report it when the engine has nothing to say.
            error: snap.error.clone().or_else(|| self.persist_error()),
            format: snap.format,
            graph_rate,
            output_rate,
            ratio,
            rate_ratio,
            quantum,
            alsa_buffer: snap.alsa_buffer,
            latency_ms: snap.latency_ms,
            filter_latency_ms: snap.filter_latency_ms,
            fractional_bridges: snap
                .fractional_bridges
                .iter()
                .any(Option::is_some)
                .then_some(snap.fractional_bridges),
            stage_overlap: Some(stage_overlap),
            conv_latency_ms: snap.conv_latency_ms,
            xruns: snap.xruns,
            dsp_load: snap.dsp_load,
            cpu_projection: (snap.state == EngineState::Playing
                && snap.active_sink == Some(SinkChoice::Dsp)
                && cfg.dsp_enabled)
                .then(|| self.engine.cpu_projection(snap.chain_swap_seq))
                .flatten()
                .map(with_crossfades),
            codec_workers: Some(audivane_dsp_core::chain::codec_workers_available()),
            codec_fault: if cfg.dsp_enabled
                && crate::engine::codec::any_active(&cfg)
                && snap.active_sink != Some(SinkChoice::Direct)
            {
                self.engine.codec_fault()
            } else {
                None
            },
            speaker_fault: if cfg.dsp_enabled
                && crate::engine::speaker::any_active(&cfg)
                && snap.active_sink != Some(SinkChoice::Direct)
            {
                self.engine.speaker_fault()
            } else {
                None
            },
            custom_circuit_faults: custom_circuit_faults(),
            custom_circuit_edit: self.live_edits.status(),
            dsp_enabled: cfg.dsp_enabled,
            eq_tilt: self.tilt_status(&cfg.chain, graph_rate),
            eq_tilt_b: cfg
                .ab
                .as_ref()
                .and_then(|ab| self.tilt_status(&ab.chain_b, graph_rate)),
            active_sink,
            passthrough,
            source_bits,
            ab,
            load_calibration: if snap.load_calibration.iter().any(Option::is_some) {
                snap.load_calibration
                    .iter()
                    .map(|s| {
                        s.map(
                            |(db, pending)| audivane_protocol::ipc::LoadCalibrationStatus {
                                load_calibration_db: db,
                                load_calibration_pending: pending,
                            },
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            },
            load_calibration_held_generation: snap.load_calibration_held_generation,
            preset,
            part_presets,
            volume,
            device_caps: snap.device_caps.clone(),
            effective_rates: snap.effective_rates.clone(),
            direct_rates: snap.direct_rates.clone(),
            playable_rates: snap.playable_rates.clone(),
            // On Windows there is no PipeWire fallback: a rate the engine
            // does not convert fails to open with what to do instead.
            bypass_resampler: if cfg!(windows) {
                snap.bypass_resampler.clone()
            } else {
                passthrough::bypass_resampler_status(
                    snap.bypass_resampler.clone(),
                    &cfg,
                    &snap,
                    &streams,
                    active_sink,
                    |rate| {
                        let cfg = &cfg;
                        let rates = audivane_io_core::lifecycle::DeviceRates::playable(
                            snap.device_caps.as_ref(),
                            &cfg.formats,
                        );
                        audivane_io_core::lifecycle::DesiredDspConfig {
                            dsp_enabled: cfg.dsp_enabled,
                            bypass: audivane_io_core::lifecycle::BypassLeg {
                                engine: true,
                                buildable: crate::control::config::bypass_buildable_rate_pairs(cfg),
                                allowed: audivane_io_core::lifecycle::BypassLeg::allowed_bits(
                                    &cfg.rate.allowed_rates,
                                ),
                            },
                            ..audivane_io_core::lifecycle::DesiredDspConfig::default()
                        }
                        .bypass_landing(rate, rates)
                    },
                )
            },
            effective_default_rate: snap.effective_default_rate,
            dither_bits: snap.dither_bits,
            dither_bits_b: snap.dither_bits_b,
            // Only while it can be held: playing, DSP on, the limiter on (the
            // bank keeps the last block's value through a pause).
            limiter_held_db: if snap.state == EngineState::Playing
                && cfg.dsp_enabled
                && cfg.chain.limiter.mode != audivane_protocol::LimiterMode::Off
            {
                self.engine.limiter_held_db()
            } else {
                0.0
            },
            normal_output: facts.normal_output.clone(),
            routing_note: self.routing_note(&cfg),
            endpoint_volume_keys: (facts.default_audivane
                && cfg.volume.sink_volume == SinkVolumePolicy::Follow)
                .then_some(true),
            windows_endpoints: self.engine.windows_endpoint_status(),
            windows_shared_format,
            direct_note: self
                .engine
                .direct_precision_limited()
                .then(|| "Direct rounds 32-bit integer input to float32 precision.".into()),
            overload,
            circuit_floor,
            class_ab_work_cap: (snap.state == EngineState::Playing
                && snap.active_sink == Some(SinkChoice::Dsp)
                && cfg.dsp_enabled)
                .then(|| self.engine.class_ab_work_cap(cap_landing))
                .flatten(),
            upsampler_fallback_now: (snap.state == EngineState::Playing
                && snap.active_sink != Some(SinkChoice::Direct)
                && cfg.dsp_enabled)
                .then(|| {
                    upsampler_rates
                        .iter()
                        .find(|r| r.source_rate == snap.graph_rate && r.fallback.is_some())
                        .cloned()
                })
                .flatten(),
            upsampler_rates,
            rt_load_max: snap.rt_load_max,
            varispeed: Some(
                snap.varispeed
                    .unwrap_or_else(|| VarispeedStatus::from_config(&cfg.varispeed)),
            ),
            stems: Some(self.stems_status(&cfg)),
            tuning: self.engine.tuning_status(),
            limits: Some(crate::control::cpu_budget::engine_limits()),
            waiting_for_device: snap.waiting_for_device,
            pipewire_reconnecting,
            outputs: self.outputs_status(&cfg),
            conv_warnings: self.engine.conv_warnings(),
            calibration: self.calibration_status(&cfg),
            unresolved_devices: self.unresolved_devices(),
        }
    }

    /// The active presets (global, then each part's) and whether chain A
    /// still matches them on the parts they hold.
    pub(super) fn preset_state(
        &self,
        cfg: &EngineConfig,
    ) -> (Option<PresetState>, Vec<PartPresetState>) {
        let cache = self.lock_presets();
        let global = cfg.active_preset.as_ref().and_then(|name| {
            let preset = cache.get(None).filter(|preset| &preset.name == name)?;
            Some(PresetState {
                name: name.clone(),
                modified: !preset.matches(&cfg.chain),
            })
        });
        let parts = cfg
            .active_part_presets
            .iter()
            .filter_map(|(part, name)| {
                let preset = cache
                    .get(Some(*part))
                    .filter(|preset| &preset.name == name)?;
                Some(PartPresetState {
                    part: *part,
                    name: name.clone(),
                    modified: !preset.matches(&cfg.chain),
                })
            })
            .collect();
        (global, parts)
    }

    pub fn streams(&self) -> Vec<StreamInfo> {
        self.facts()
            .streams
            .into_iter()
            .map(|stream| StreamInfo {
                node: stream.node,
                app_name: stream.app_name,
                binary: stream.binary,
                media_name: stream.media_name,
                rate: stream.rate,
                channels: stream.channels,
                format: stream.format,
                sink: stream.sink,
                volume: stream.volume,
                muted: stream.muted,
                volume_db: stream.volume_db,
            })
            .collect()
    }

    /// The sink feeding the DAC (or, idle, the first with streams) and the
    /// streams on it.
    fn sink_streams(snap: &EngineSnapshot, facts: &Facts) -> (Option<SinkChoice>, Vec<StreamView>) {
        let active_sink = snap.active_sink.or_else(|| {
            [SinkChoice::Dsp, SinkChoice::Direct]
                .into_iter()
                .find(|choice| !facts.streams_on(*choice).is_empty())
        });
        let streams = match active_sink {
            Some(choice) => facts
                .streams_on(choice)
                .into_iter()
                .map(|stream| StreamView {
                    node: stream.node,
                    rate: stream.rate,
                    channels: stream.channels,
                    format: stream.format.clone(),
                    volume: stream.volume,
                    muted: stream.muted,
                })
                .collect(),
            None => Vec::new(),
        };
        (active_sink, streams)
    }

    /// MPRIS sometimes knows the real source precision; the negotiated
    /// PipeWire format only describes the container (S32LE/F32LE). Only a
    /// player that is actually playing describes what is on the sink: a
    /// paused "current player" may be a different app entirely.
    fn playing_native_bits(&self) -> Option<u32> {
        self.now_playing()
            .filter(|now| now.status == "Playing")
            .and_then(|now| now.native_bits)
    }

    /// The playing source's known bit depth ([`Status::source_bits`]) and
    /// rate: those of the one stream on the sink (several mix, so no one
    /// source word sets the floor). The depth comes from the player's
    /// metadata when the playing MPRIS player is that stream's app, else
    /// from an integer format of at most 24 bits.
    pub(super) fn source_word(
        &self,
        snap: &EngineSnapshot,
        facts: &Facts,
    ) -> (Option<u32>, Option<u32>) {
        let (sink, _) = Self::sink_streams(snap, facts);
        let streams = sink.map(|c| facts.streams_on(c)).unwrap_or_default();
        let [one] = streams.as_slice() else {
            return (None, None);
        };
        let hint = self
            .now_playing()
            .filter(|now| now.status == "Playing" && player_is(&now.player, one))
            .and_then(|now| now.native_bits);
        (
            passthrough::source_bits_of(one.format.as_deref(), hint),
            one.rate,
        )
    }

    pub fn now_playing(&self) -> Option<NowPlaying> {
        self.mpris.as_ref().and_then(|m| m.now_playing())
    }

    pub fn meters(&self) -> Meters {
        self.engine.meters()
    }

    /// Latest live spectrum frame, if the engine has published one.
    pub fn spectrum(&self) -> Option<Spectrum> {
        self.engine.spectrum()
    }

    pub fn spectrum_generation(&self) -> u64 {
        self.engine.spectrum_generation()
    }

    /// Ask the engine to copy spectrum taps (true while a client subscribes).
    pub fn set_spectrum_enabled(&self, enabled: bool) {
        self.engine.set_spectrum_enabled(enabled);
    }
}

/// Whether MPRIS player `bus_name` is `stream`'s app: the bus name's player
/// part (`org.mpris.MediaPlayer2.mpv.instance1` → `mpv`) is its binary or
/// app name, case-insensitively.
fn player_is(bus_name: &str, stream: &StreamFact) -> bool {
    let key = bus_name
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(bus_name)
        .split('.')
        .next()
        .unwrap_or("");
    !key.is_empty()
        && [&stream.binary, &stream.app_name]
            .into_iter()
            .flatten()
            .any(|n| n.eq_ignore_ascii_case(key))
}

/// The advisory figure with the live custom circuit crossfades in
/// progress: each crossing lane's second revision on top.
fn with_crossfades(
    mut projection: audivane_protocol::ipc::CpuProjection,
) -> audivane_protocol::ipc::CpuProjection {
    use audivane_dsp_core::harmonics::circuit::custom::play::live;
    if let Some(load) = &mut projection.load {
        *load += live::crossfade_load();
    }
    projection
}

/// Every lane of a playing custom circuit, latched or not.
fn custom_circuit_faults() -> Vec<audivane_protocol::ipc::CustomCircuitLane> {
    use audivane_dsp_core::harmonics::circuit::custom::play::{self, Latched, live};
    use audivane_protocol::ipc::{CustomCircuitLane, CustomCircuitMute, CustomCircuitSwap};
    play::lanes()
        .into_iter()
        .map(|lane| CustomCircuitLane {
            device: lane.device,
            channel: u32::try_from(lane.channel).unwrap_or(u32::MAX),
            muted: lane.latched.is_some(),
            reason: lane.latched.map(|why| match why {
                Latched::Runaway => CustomCircuitMute::Runaway,
                Latched::RepeatedFault => CustomCircuitMute::RepeatedFault,
                Latched::Overload => CustomCircuitMute::Overload,
                Latched::OtherChannel => CustomCircuitMute::OtherChannel,
            }),
            revision: lane.revision,
            swap: lane.swap.map(|swap| match swap {
                live::Swap::Crossfade => CustomCircuitSwap::Crossfade,
                live::Swap::Serial => CustomCircuitSwap::Serial,
            }),
        })
        .collect()
}

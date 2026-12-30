//! Assemble engine status from the driver, builder and shared state.

use super::*;

/// Varispeed status for the control plane: the applied state, the driver's
/// scheduling, `rt_load_max`, and why the last stage build was refused.
#[derive(Clone, Debug, PartialEq)]
pub struct VarispeedStatus {
    pub applied: varispeed::VarispeedAppliedSnapshot,
    pub driver: audivane_io_core::varispeed::rt::VarispeedDriverSnapshot,
    pub rt_load_max: f64,
    pub error: Option<String>,
}

/// Turn the RT applied state, the driver's scheduler snapshot and the
/// host-accepted request into the protocol's
/// [`audivane_protocol::ipc::VarispeedStatus`].
///
/// `requested` and `enabled` come from the host-accepted request, so idle,
/// Direct, DSP-off and underfeed/overload holds never overwrite what the caller
/// asked for; `active`, `speed` and `target` come strictly from the RT-applied
/// state (`1.0` while inactive).
fn build_varispeed_status(
    applied: varispeed::VarispeedAppliedSnapshot,
    driver: audivane_io_core::varispeed::rt::VarispeedDriverSnapshot,
    host_enabled: bool,
    host_requested: f64,
    error: Option<String>,
) -> audivane_protocol::ipc::VarispeedStatus {
    use audivane_io_core::varispeed::rt::VarispeedHold;
    use audivane_io_core::varispeed::sched::{CapReason, HeldReason};
    use audivane_protocol::ipc::{
        VARISPEED_MAX_SPEED, VarispeedCapReason, VarispeedHeldReason, VarispeedOverloadHold,
        VarispeedStatus as WireVarispeedStatus,
    };

    let active = applied.active;
    let speed = if active { applied.speed } else { 1.0 };
    let target = if active { applied.target } else { 1.0 };
    let requested = if host_requested.is_finite() && host_requested > 0.0 {
        host_requested
    } else {
        1.0
    };
    let speed_limit = if active && applied.speed_limit > 0.0 {
        applied.speed_limit
    } else if driver.cap > 0.0 {
        driver.cap
    } else if applied.speed_limit > 0.0 {
        applied.speed_limit
    } else {
        VARISPEED_MAX_SPEED
    };
    let cap_reason = driver.cap_reason.map(|r| match r {
        CapReason::PeriodQuantum => VarispeedCapReason::PeriodQuantum,
        CapReason::QuantumTooSmall => VarispeedCapReason::QuantumTooSmall,
        CapReason::RingSize => VarispeedCapReason::RingSize,
    });
    let held = driver.held.map(|r| match r {
        HeldReason::Underfeed => VarispeedHeldReason::Underfeed,
    });
    let overload_hold = match driver.overload_hold {
        VarispeedHold::None => VarispeedOverloadHold::None,
        VarispeedHold::Budget => VarispeedOverloadHold::Budget,
        VarispeedHold::Unity => VarispeedOverloadHold::Unity,
        VarispeedHold::Off => VarispeedOverloadHold::Off,
    };
    WireVarispeedStatus {
        enabled: host_enabled,
        keep_pitch: false,
        active,
        speed,
        target,
        requested,
        speed_limit,
        cap_reason,
        ramping: active && applied.ramping,
        fading: active && applied.fading,
        latency_frames: if active { applied.latency_frames } else { 0.0 },
        latency_exact: !active || applied.latency_exact,
        held,
        overload_hold,
        underfeed_events: driver.underfeed_events,
        underfeed_frames: driver.underfeed_frames,
        short_cycles: driver.short_cycles,
        gap_fades: applied.gap_fades,
        error,
    }
}

impl RealEngine {
    /// Varispeed's status ([`VarispeedStatus`]).
    #[doc(hidden)]
    pub fn varispeed_status(&self) -> VarispeedStatus {
        let snap = self.driver.snapshot();
        VarispeedStatus {
            applied: self.varispeed_applied.snapshot(),
            driver: snap.varispeed,
            rt_load_max: snap.rt_load_max,
            error: self
                .builder
                .lock()
                .ok()
                .and_then(|st| st.varispeed.last_error.clone()),
        }
    }

    /// Every follower's status, by device, and the master's alignment (ms).
    #[doc(hidden)]
    pub fn follower_status(&self) -> (Vec<(String, follower::FollowerSnapshot)>, f64) {
        match self.builder.lock() {
            Ok(st) => (st.followers.status(), st.align.ms),
            Err(_) => (Vec::new(), 0.0),
        }
    }

    pub(super) fn status_snapshot(&self) -> EngineSnapshot {
        let drv = self.driver.snapshot();
        let device = self
            .device_name
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default();

        // The convolution runs at the graph rate: its delay counts there.
        let conv_latency_ms = if drv.state != EngineState::Idle && drv.graph_rate > 0 {
            drv.dsp_conv_graph_frames as f64 * 1000.0 / f64::from(drv.graph_rate)
        } else {
            0.0
        };
        let (latency_ms, filter_latency_ms) =
            if drv.state != EngineState::Idle && drv.output_rate > 0 {
                let ms_per_frame = 1000.0 / (drv.output_rate as f64);
                // The multi-device alignment is in the total, not filter
                // delay.
                let dsp = drv.dsp_latency_out_frames as f64;
                let filter = drv
                    .dsp_latency_out_frames
                    .saturating_sub(drv.dsp_align_out_frames) as f64;
                let total_out_frames = (drv.alsa_delay_frames.max(0) as f64) + dsp;
                (total_out_frames * ms_per_frame, filter * ms_per_frame)
            } else {
                (0.0, 0.0)
            };

        // The digital volume part changes samples on every path (Direct and
        // bypass included), so it breaks bit-perfect output everywhere.
        let digital = self.mirror.digital_gain.load(Ordering::Acquire);
        let bypass_resampler = self.mirror.bypass_status(
            drv.state,
            drv.format.is_some(),
            drv.active_sink,
            drv.ratio,
            self.meters.bypass_muted(),
        );
        let vs_applied = self.varispeed_applied.snapshot();
        let dsp_active = dsp_active(
            drv.state,
            digital,
            bypass_resampler.as_ref().is_some_and(|b| b.active),
            drv.active_sink,
            self.mirror.dsp_has_effect.load(Ordering::Acquire) || vs_applied.active,
        );
        let (vs_enabled, vs_requested) = self.mirror.varispeed_request();
        let mut varispeed = build_varispeed_status(
            vs_applied,
            drv.varispeed,
            vs_enabled,
            vs_requested,
            self.mirror.varispeed_error(),
        );
        varispeed.keep_pitch = self.mirror.varispeed_keep_pitch.load(Ordering::Acquire);
        let varispeed = Some(varispeed);
        let held_generation = self
            .mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire);
        let fractional_rungs = self.fractional_rungs.load(Ordering::Acquire);
        let fractional_bridges = if dsp_active && drv.active_sink == Some(SinkChoice::Dsp) {
            [fractional_rungs & 0xff, fractional_rungs >> 8].map(|rung| {
                audivane_dsp_core::upsampling::design::fractional::Bridge::new(
                    drv.graph_rate,
                    drv.ratio,
                    rung,
                )
                .map(|bridge| bridge.wire())
            })
        } else {
            [None; 2]
        };
        EngineSnapshot {
            fractional_bridges,
            state: drv.state,
            device,
            error: drv
                .error
                .clone()
                .or_else(|| self.mirror.chain_error())
                .or_else(|| bypass_muted_error(&self.meters, &drv))
                .or_else(|| circuit_unstable_error(&drv)),
            format: drv.format,
            graph_rate: drv.graph_rate,
            output_rate: drv.output_rate,
            ratio: drv.ratio,
            quantum: drv.quantum,
            alsa_buffer: drv
                .open_key
                .filter(|key| drv.state == EngineState::Playing && key.graph_rate == drv.graph_rate)
                .and_then(|key| {
                    Some(audivane_protocol::ipc::AlsaBuffer {
                        period_frames: key.period_out?,
                        buffer_frames: key.buffer_out?,
                    })
                }),
            latency_ms,
            filter_latency_ms,
            conv_latency_ms,
            xruns: drv.xruns,
            dsp_load: drv.dsp_load,
            dsp_active,
            active_sink: drv.active_sink,
            ab: self.mirror.ab_status().map(|mut ab| {
                if !ab.enabled {
                    return ab;
                }
                let [a, b] = self.meters.ab_overs();
                ab.overs = audivane_protocol::ipc::AbOvers { a, b };
                // The pair's live headroom (`auto` learns it as it plays).
                if let Some(db) = self.meters.ab_headroom_db() {
                    ab.headroom_db = db;
                }
                ab
            }),
            load_calibration: *self
                .mirror
                .load_calibration
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            load_calibration_held_generation: (held_generation != 0).then_some(held_generation),
            volume: Some(self.mirror.volume_status()),
            dsp_node: drv.dsp_node,
            direct_node: drv.direct_node,
            frames_out: drv.frames_out,
            chain_swap_seq: self.meters.chain_swap_seq.load(Ordering::Acquire),
            chain_generation: self.chain_generation.load(Ordering::Acquire),
            gaps: drv.gaps,
            dither_bits: drv.format.map(|f| {
                effective_dither_bits(self.mirror.output_bits.load(Ordering::Acquire), Some(f))
            }),
            dither_bits_b: drv.format.and_then(|f| {
                let bits = self.mirror.output_bits_b.load(Ordering::Acquire);
                (bits > 0).then(|| effective_dither_bits(bits, Some(f)))
            }),
            effective_rates: drv
                .effective_policy
                .as_ref()
                .map(|p| p.allowed_rates.clone())
                .unwrap_or_default(),
            effective_default_rate: drv.effective_policy.as_ref().map(|p| p.default_rate),
            direct_rates: drv.direct_rates,
            playable_rates: drv.playable_rates,
            device_caps: drv.device_caps,
            bypass_resampler,
            rt_load_max: drv.rt_load_max,
            varispeed,
            waiting_for_device: drv.waiting_for_device,
        }
    }
}

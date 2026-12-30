//! A follower's state, the status it publishes, and the protocol's view of
//! it.

use super::swaps::PlaybackIdentity;
use crate::api::StageLoad;
use crate::engine::processor::VolumeTarget;
use crate::engine::tee::F64Cell;
use audivane_protocol::ipc::{self, DeviceCapabilities, FollowerConfig};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// The quietest level a follower that follows the master's plays at, dB;
/// the loudest is 0 dB (a master raised past the level its own was set at
/// stops it there, and its offset holds again on the way down).
pub(super) const FOLLOW_SPAN_DB: f64 = -ipc::VOLUME_MIN_DB;
pub(super) const FOLLOW_FLOOR_DB: f64 = -2.0 * FOLLOW_SPAN_DB;

/// A follower's state, as the status reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowerState {
    /// Not running (stopped, or not started yet).
    Off,
    /// Opening its device or building its chain.
    Opening,
    /// Playing, the loop not locked: muted.
    Acquiring,
    /// Playing in sync (audible unless the master plays something else).
    Locked,
    /// Its device is gone or failed: waiting to reopen it.
    Lost,
}

impl FollowerState {
    fn code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Opening => 1,
            Self::Acquiring => 2,
            Self::Locked => 3,
            Self::Lost => 4,
        }
    }

    fn from_code(c: u8) -> Self {
        match c {
            1 => Self::Opening,
            2 => Self::Acquiring,
            3 => Self::Locked,
            4 => Self::Lost,
            _ => Self::Off,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Opening => "opening",
            Self::Acquiring => "acquiring",
            Self::Locked => "locked",
            Self::Lost => "lost",
        }
    }
}

/// What the follower thread publishes (atomics; the error text only off
/// the audio path).
#[derive(Debug, Default)]
pub struct FollowerStatus {
    timing_seq: AtomicU64,
    pub(super) cpu_projection: crate::engine::cpu_projection::ProjectionMeter,
    timing_identity: AtomicU64,
    period_timing: AtomicU64,
    pub(super) config_generation: AtomicU32,
    playing: AtomicU64,
    rejected: AtomicU64,
    pub(super) worker_pending: AtomicBool,
    pub(super) worker_can_reopen: AtomicBool,
    missed_pcm: AtomicU64,
    reduced_written: AtomicU64,
    auto_solver_at_open: AtomicU64,
    pub(super) class_ab_cap: crate::control::overload::class_ab::CapMailbox,
    pub(super) state: AtomicU8,
    pub(super) audible: AtomicBool,
    pub(super) ppm: AtomicU64,
    pub(super) phase_error: AtomicU64,
    pub(super) bandwidth: AtomicU64,
    pub(super) eps: AtomicU64,
    pub(super) skips: AtomicU64,
    pub(super) known_steps: AtomicU64,
    pub(super) xruns: AtomicU64,
    pub(super) gated: AtomicU64,
    pub(super) underfeeds: AtomicU64,
    pub(super) late_commands: AtomicU64,
    pub(super) refused_plans: AtomicU64,
    pub(super) latency_ms: AtomicU64,
    pub(super) slack_ms: AtomicU64,
    pub(super) slack_low_ms: AtomicU64,
    pub(super) slack_speed: AtomicU64,
    pub(super) lead_ms: AtomicU64,
    pub(super) device_rate: AtomicU64,
    pub(super) period: AtomicU64,
    pub(super) device_channels: AtomicU64,
    pub(super) device_channels_max: AtomicU64,
    pub(super) reopens: AtomicU64,
    pub(super) device_rejoined: AtomicBool,
    /// The engine rates its device plays with its chain, from its probe
    /// (empty before one).
    pub(super) playable_rates: Mutex<Vec<u32>>,
    /// The probe its thread made of its device (from the output pair's
    /// probe width, [`crate::control::follower_chain::probe_width`]), kept
    /// across reopens and chain edits while it still describes the pair:
    /// what it plays with its chain now is computed from it
    /// ([`super::device::publish_playable`]).
    pub(super) caps: Mutex<Option<Arc<DeviceCapabilities>>>,
    /// Its chain's latency as installed, without the pad: graph frames
    /// (`NaN` while closed) and device frames; the pad, device frames.
    pub(super) chain_graph: F64Cell,
    pub(super) chain_frames: AtomicU64,
    pub(super) pad_frames: AtomicU64,
    /// What its compensation cannot cover, ms (positive: late).
    pub(super) comp_late_ms: AtomicU64,
    /// The level it plays at, dB (`NaN` before its first block).
    pub(super) level_db: F64Cell,
    pub(super) error: Mutex<Option<String>>,
}

/// A copy of [`FollowerStatus`].
#[derive(Clone, Debug, PartialEq)]
pub struct FollowerSnapshot {
    pub state: FollowerState,
    /// Heard now (locked, the master on the DSP path, nothing pending).
    pub audible: bool,
    pub cpu_projection: Option<ipc::CpuProjection>,
    /// The follower's clock offset relative to the master, ppm (the loop's
    /// rate state).
    pub ppm: f64,
    /// The loop's filtered phase error, source frames.
    pub phase_error_frames: f64,
    pub bandwidth_hz: f64,
    /// ε applied now.
    pub eps: f64,
    /// Skips the loop made (an error it could not place).
    pub skips: u64,
    /// Steps it took exactly, without the loop (a trim or lateness change,
    /// a known step of the master's).
    pub known_steps: u64,
    pub xruns: u64,
    /// Readings the outlier gate replaced.
    pub gated: u64,
    /// Stage calls that found less source than they needed.
    pub underfeeds: u64,
    /// Speed commands that reached the follower after its stage had passed
    /// their source position (applied at once).
    pub late_commands: u64,
    pub refused_plans: u64,
    /// The follower's own path, ms: from taking a source frame to playing
    /// it (its stage, chain and device queue).
    pub latency_ms: f64,
    /// The least source it had ahead of its read point over the last
    /// second, ms of playback (negative: it ran out, the master's
    /// alignment needs that much more). `NaN` before any.
    pub slack_ms: f64,
    /// The least of the lower bounds the slack's windows gave since the
    /// last change the follower cannot account for (as [`Self::slack_ms`]
    /// starts again), ms: what the follower had ahead at its worst, at any
    /// phase of the clocks. The master's alignment less this is what the
    /// follower needs. `NaN` before a window, and while the master does
    /// not play.
    pub slack_low_ms: f64,
    /// The speed its slack is playback time of (the stage's: source frames
    /// over the graph rate times it; 1 by default).
    pub slack_speed: f64,
    /// How far its stage ran ahead of the master's over the last second,
    /// ms of playback (the most): the master holds speed commands back by
    /// more, so the follower reads each before it gets there. `NaN` before
    /// any.
    pub lead_ms: f64,
    pub device_rate: u32,
    pub period: u32,
    pub auto_solver_rate_hz: Option<u32>,
    pub class_ab_work_cap: Option<ipc::ClassAbWorkCap>,
    /// Every engine rate its device plays with its chain, from its probe
    /// (empty before one).
    pub playable_rates: Vec<u32>,
    /// The channel count its device opened at, and the most it takes (0
    /// before an open).
    pub device_channels: u32,
    pub device_channels_max: u32,
    pub reopens: u64,
    /// Its chain's latency as it plays, without its compensation pad:
    /// graph frames (`NaN` while closed) and device frames.
    pub chain_graph: f64,
    pub chain_frames: u64,
    /// Its compensation pad after the chain, device frames.
    pub pad_frames: u64,
    /// What the compensation cannot cover, ms: positive, it plays that
    /// much later than the master (its chain is longer than the master's
    /// compensation can cover); negative, earlier (its pad is at its most).
    pub comp_late_ms: f64,
    /// The level it plays at, dB (`NaN` before its first block).
    pub level_db: f64,
    pub error: Option<String>,
}

/// A fresh device period of wall time, including its timed chain stages.
#[derive(Clone, Copy, Debug)]
pub(super) struct PeriodTiming {
    pub load: f64,
    pub stages: StageLoad,
    pub reduced: bool,
}

const LOAD_SCALE: f64 = 4_096.0;
const SHARE_MASK: u64 = 0x3fff;
const TIMING_VALID: u64 = 1 << 42;
const TIMING_REDUCED: u64 = 1 << 43;
const LOAD_SHIFT: u32 = 44;

impl FollowerStatus {
    pub(super) fn publish_playing(&self, identity: PlaybackIdentity) {
        self.playing.store(identity.bits(), Ordering::Release);
    }

    pub(super) fn playing(&self) -> PlaybackIdentity {
        PlaybackIdentity::from_bits(self.playing.load(Ordering::Acquire))
    }

    pub(super) fn reject(&self, identity: PlaybackIdentity) {
        self.rejected.store(identity.bits(), Ordering::Release);
    }

    pub(super) fn rejected(&self, identity: PlaybackIdentity) -> bool {
        let rejected = self.rejected.load(Ordering::Acquire);
        rejected != 0 && rejected == identity.bits()
    }

    pub(super) fn requested(&self, open: u32) -> PlaybackIdentity {
        PlaybackIdentity {
            open,
            config: self.config_generation.load(Ordering::Acquire),
        }
    }

    pub(super) fn record_period_timing(&self, identity: PlaybackIdentity, timing: PeriodTiming) {
        let pack = |x: f64| ((x * LOAD_SCALE) as u64).min(SHARE_MASK);
        let packed = TIMING_VALID
            | if timing.reduced { TIMING_REDUCED } else { 0 }
            | (pack(timing.load) << LOAD_SHIFT)
            | (pack(timing.stages.upsampler) << 28)
            | (pack(timing.stages.circuit) << 14)
            | pack(timing.stages.class_ab);
        // Keep the busiest period since the control thread's last poll.
        // In a catch-up wakeup, a quick period can follow the one that ran late.
        // A single writer publishes the identity and sample together. A
        // poll crossing a publication can skip that sample.
        let order = Ordering::SeqCst;
        self.timing_seq.fetch_add(1, order);
        if self.timing_identity.load(order) == identity.bits() {
            self.period_timing.fetch_max(packed, order);
        } else {
            self.timing_identity.store(identity.bits(), order);
            self.period_timing.store(packed, order);
        }
        self.timing_seq.fetch_add(1, order);
    }

    pub(super) fn take_period_timing(&self, identity: PlaybackIdentity) -> Option<PeriodTiming> {
        let order = Ordering::SeqCst;
        let start = self.timing_seq.load(order);
        if start & 1 != 0 {
            return None;
        }
        if self.timing_identity.load(order) != identity.bits() {
            return None;
        }
        let packed = self.period_timing.swap(0, order);
        if start != self.timing_seq.load(order) {
            return None;
        }
        let load = |shift| ((packed >> shift) & SHARE_MASK) as f64 / LOAD_SCALE;
        (packed & TIMING_VALID != 0).then(|| PeriodTiming {
            load: load(LOAD_SHIFT),
            stages: StageLoad {
                upsampler: load(28),
                circuit: load(14),
                class_ab: load(0),
            },
            reduced: packed & TIMING_REDUCED != 0,
        })
    }

    pub(super) fn note_pcm_miss(&self, identity: PlaybackIdentity) {
        self.missed_pcm.store(identity.bits(), Ordering::Release);
    }

    pub(super) fn take_pcm_miss(&self, identity: PlaybackIdentity) -> bool {
        let missed = self.missed_pcm.swap(0, Ordering::AcqRel);
        missed != 0 && missed == identity.bits()
    }

    pub(super) fn note_reduced_write(&self, identity: PlaybackIdentity) {
        self.reduced_written
            .store(identity.bits(), Ordering::Release);
    }

    pub(super) fn reduced_written(&self, identity: PlaybackIdentity) -> bool {
        let written = self.reduced_written.load(Ordering::Acquire);
        written != 0 && written == identity.bits()
    }

    pub(super) fn set_state(&self, s: FollowerState) {
        if cfg!(windows) && matches!(s, FollowerState::Off | FollowerState::Lost) {
            self.mark_closed();
        }
        self.state.store(s.code(), Ordering::Relaxed);
    }

    pub fn state(&self) -> FollowerState {
        FollowerState::from_code(self.state.load(Ordering::Relaxed))
    }

    /// Clear what described the device as opened once nothing plays it
    /// (a failed open, a loss, a yield): its rate, period and opened
    /// channels, and the latency of the chain it played. The probe, the
    /// playable rates and the most channels it takes stay. The next open
    /// publishes its own. Off the audio path only, with no stream running.
    pub(super) fn mark_closed(&self) {
        let r = Ordering::Relaxed;
        self.device_rate.store(0, r);
        self.period.store(0, r);
        self.device_channels.store(0, r);
        self.latency_ms.store(f64::to_bits(0.0), r);
        self.comp_late_ms.store(f64::to_bits(0.0), r);
        self.chain_graph.set(f64::NAN);
        self.chain_frames.store(0, r);
        self.pad_frames.store(0, r);
    }

    /// Off the audio path only.
    pub(super) fn set_error(&self, e: Option<String>) {
        if let Ok(mut g) = self.error.lock() {
            *g = e;
        }
    }

    /// Clear an earlier automatic worker-panic rebuild error once a fresh
    /// chain is built from an edit or reopen.
    pub(super) fn clear_worker_panic_stopped(&self, marker: &str) {
        if let Ok(mut g) = self.error.lock()
            && g.as_deref().is_some_and(|e| e.contains(marker))
        {
            *g = None;
        }
    }

    /// Off the audio path only.
    pub(super) fn set_playable_rates(&self, rates: Vec<u32>) {
        if let Ok(mut g) = self.playable_rates.lock() {
            *g = rates;
        }
    }

    /// Its thread's probe of its device (kept for chain edits).
    pub(super) fn set_caps(&self, caps: Arc<DeviceCapabilities>) {
        if let Ok(mut g) = self.caps.lock() {
            *g = Some(caps);
        }
    }

    pub(super) fn caps(&self) -> Option<Arc<DeviceCapabilities>> {
        self.caps.lock().ok().and_then(|g| g.clone())
    }

    /// Drop a probe that no longer describes output `pair` (taken at
    /// another width, [`crate::control::follower_chain::probe_fits`]) and
    /// the playable rates computed from it: rates stay unknown, greying
    /// none of the master's, until a probe for the pair. Off the audio
    /// path only. Returns whether it dropped one.
    pub(super) fn forget_caps_unless_for(&self, pair: Option<ipc::OutputChannels>) -> bool {
        let Ok(mut g) = self.caps.lock() else {
            return false;
        };
        if g.as_deref()
            .is_none_or(|c| crate::control::follower_chain::probe_fits(c, pair))
        {
            return false;
        }
        *g = None;
        drop(g);
        self.set_playable_rates(Vec::new());
        true
    }

    pub(super) fn clear_auto_solver_rate(&self) {
        self.auto_solver_at_open.store(0, Ordering::Relaxed);
    }

    pub(super) fn confirm_auto_solver_rate(&self, open: u32, rate: u32) {
        // A receipt can finish arriving while the PCM opens again. Publish
        // its rate and open together so it cannot mark the fresh chain.
        self.auto_solver_at_open
            .store((u64::from(open) << 32) | u64::from(rate), Ordering::Release);
    }

    pub fn snapshot(&self) -> FollowerSnapshot {
        let r = Ordering::Relaxed;
        let solver = self.auto_solver_at_open.load(Ordering::Acquire);
        let reopens = self.reopens.load(r);
        let open = (reopens as u32).wrapping_add(1);
        FollowerSnapshot {
            state: self.state(),
            audible: self.audible.load(r),
            cpu_projection: self.cpu_projection.read(self.playing().bits()),
            ppm: f64::from_bits(self.ppm.load(r)),
            phase_error_frames: f64::from_bits(self.phase_error.load(r)),
            bandwidth_hz: f64::from_bits(self.bandwidth.load(r)),
            eps: f64::from_bits(self.eps.load(r)),
            skips: self.skips.load(r),
            known_steps: self.known_steps.load(r),
            xruns: self.xruns.load(r),
            gated: self.gated.load(r),
            underfeeds: self.underfeeds.load(r),
            late_commands: self.late_commands.load(r),
            refused_plans: self.refused_plans.load(r),
            latency_ms: f64::from_bits(self.latency_ms.load(r)),
            slack_ms: f64::from_bits(self.slack_ms.load(r)),
            slack_low_ms: f64::from_bits(self.slack_low_ms.load(r)),
            slack_speed: {
                let v = f64::from_bits(self.slack_speed.load(r));
                if v.is_finite() && v > 0.0 { v } else { 1.0 }
            },
            lead_ms: f64::from_bits(self.lead_ms.load(r)),
            device_rate: self.device_rate.load(r) as u32,
            period: self.period.load(r) as u32,
            class_ab_work_cap: self.class_ab_cap.applied(
                crate::control::overload::class_ab::CapLanding::follower(self.playing().bits()),
            ),
            auto_solver_rate_hz: Some(solver as u32)
                .filter(|&hz| hz != 0 && (solver >> 32) as u32 == open),
            playable_rates: self
                .playable_rates
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            device_channels: self.device_channels.load(r) as u32,
            device_channels_max: self.device_channels_max.load(r) as u32,
            reopens,
            chain_graph: self.chain_graph.get(),
            chain_frames: self.chain_frames.load(r),
            pad_frames: self.pad_frames.load(r),
            comp_late_ms: f64::from_bits(self.comp_late_ms.load(r)),
            level_db: self.level_db.get(),
            error: self.error.lock().ok().and_then(|g| g.clone()),
        }
    }
}

/// The protocol's view of configured follower `f`: its running state
/// (`None`: not running), its lateness beyond the trim (ms) and why it
/// could not start. `muted`: its room calibration is switched off, which
/// mutes it whatever its own `enabled`; its `playable_rates` are then
/// reported empty, so it never greys a rate of the master's, while
/// `enabled` stays the follower's own switch (the app's toggle for it).
pub fn view(
    f: &FollowerConfig,
    snap: Option<&FollowerSnapshot>,
    lag_ms: f64,
    failure: Option<&str>,
    own: Option<(Vec<String>, audivane_protocol::ChainConfig)>,
    muted: bool,
) -> ipc::FollowerStatus {
    use ipc::FollowerState as W;
    let finite = |x: f64| if x.is_finite() { x } else { 0.0 };
    // What its compensation cannot cover counts as unaligned too.
    let off_ms = lag_ms + snap.map_or(0.0, |s| finite(s.comp_late_ms));
    let state = match snap {
        None => W::Off,
        Some(s) => match s.state {
            FollowerState::Off => W::Off,
            FollowerState::Opening => W::Opening,
            FollowerState::Acquiring => W::Locking,
            FollowerState::Lost => W::Lost,
            FollowerState::Locked if !s.audible => W::Muted,
            FollowerState::Locked if off_ms != 0.0 => W::Unaligned,
            FollowerState::Locked => W::Locked,
        },
    };
    ipc::FollowerStatus {
        device: f.device.clone(),
        enabled: f.enabled,
        trim_ms: f.trim_ms,
        volume_db: f.volume_db,
        follow_volume: f.follow_volume,
        level_db: Some(
            snap.map(|s| s.level_db)
                .filter(|l| l.is_finite())
                .unwrap_or(f.volume_db),
        ),
        state,
        offset_ms: off_ms,
        ppm: snap.map_or(0.0, |s| finite(s.ppm)),
        phase_error_frames: snap.map_or(0.0, |s| finite(s.phase_error_frames)),
        bandwidth_hz: snap.map_or(0.0, |s| finite(s.bandwidth_hz)),
        skips: snap.map_or(0, |s| s.skips),
        xruns: snap.map_or(0, |s| s.xruns),
        latency_ms: snap.map_or(0.0, |s| finite(s.latency_ms)),
        device_rate: snap.map_or(0, |s| s.device_rate),
        period: snap.map_or(0, |s| s.period),
        auto_solver_rate_hz: snap
            .filter(|s| s.state == FollowerState::Locked)
            .and_then(|s| s.auto_solver_rate_hz),
        cpu_projection: snap.filter(|s| s.audible).and_then(|s| s.cpu_projection),
        class_ab_work_cap: snap.filter(|s| s.audible).and_then(|s| s.class_ab_work_cap),
        playable_rates: if muted {
            Vec::new()
        } else {
            snap.map(|s| s.playable_rates.clone()).unwrap_or_default()
        },
        period_ms: f.period_ms,
        need_ms: None,
        output_channels: f.output_channels,
        device_channels: snap.map_or(0, |s| s.device_channels),
        device_channels_max: snap.map_or(0, |s| s.device_channels_max),
        error: snap
            .and_then(|s| s.error.clone())
            .or_else(|| failure.map(str::to_string)),
        own_chain: own.as_ref().map(|o| o.0.clone()).unwrap_or_default(),
        chain: own.map(|o| Box::new(o.1)),
        latency: match snap {
            Some(s) if s.device_rate > 0 && s.chain_graph.is_finite() => {
                ipc::PathLatency::from_frames(
                    s.device_rate,
                    s.chain_frames as f64,
                    s.pad_frames as f64,
                    0.0,
                )
            }
            _ => ipc::PathLatency::default(),
        },
    }
}

/// A follower's level state packed in one `u64`: its own volume (high
/// half) and its offset to the master's level (low half, `NaN`: it does not
/// follow), each an `f32` in dB (exact for whole and half dB, within 1e-5
/// dB otherwise).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LevelWord(pub(super) u64);

impl LevelWord {
    pub(super) fn new(volume_db: f64, follow_offset_db: Option<f64>) -> Self {
        let own = if volume_db.is_finite() {
            volume_db.clamp(ipc::VOLUME_MIN_DB, 0.0)
        } else {
            0.0
        };
        let offset = follow_offset_db
            .filter(|o| o.is_finite())
            .map_or(f32::NAN, |o| {
                o.clamp(-2.0 * FOLLOW_SPAN_DB, 2.0 * FOLLOW_SPAN_DB) as f32
            });
        Self((u64::from((own as f32).to_bits()) << 32) | u64::from(offset.to_bits()))
    }

    pub(super) fn get(self) -> (f64, Option<f64>) {
        let own = f64::from(f32::from_bits((self.0 >> 32) as u32));
        let offset = f64::from(f32::from_bits(self.0 as u32));
        (own, offset.is_finite().then_some(offset))
    }
}

/// The level a follower plays at (dB), the balance on its inputs and its
/// mute: its own volume alone, or, following, the master's level plus its
/// offset (at most 0 dB) with the master's balance and mute.
pub(crate) fn heard_level(
    own_db: f64,
    follow_offset_db: Option<f64>,
    m: &VolumeTarget,
) -> (f64, f64, bool) {
    match follow_offset_db {
        Some(offset) if m.volume_db.is_finite() => {
            let balance = if m.balance_db.is_finite() {
                m.balance_db
            } else {
                0.0
            };
            let db = (offset + m.volume_db).clamp(FOLLOW_FLOOR_DB, 0.0);
            (db, balance, m.muted)
        }
        _ => (own_db, 0.0, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::ipc::{ChannelMode, OutputChannels};

    /// A probe for the default pair (modes at 2 and 8 channels) does not
    /// describe channels 3/4 where probes test one width (Windows): it is
    /// dropped with its playable rates. Elsewhere (ALSA) it stays.
    #[test]
    fn a_probe_for_another_width_is_forgotten_only_where_probes_are_per_width() {
        let mode = |channels| ChannelMode {
            channels,
            rates: Vec::new(),
        };
        let stale = DeviceCapabilities {
            modes: vec![mode(2), mode(8)],
            ..DeviceCapabilities::default()
        };
        let status = FollowerStatus::default();
        status.set_caps(Arc::new(stale));
        status.set_playable_rates(vec![48_000]);
        assert!(!status.forget_caps_unless_for(None));
        let pair = Some(OutputChannels([2, 3]));
        assert_eq!(status.forget_caps_unless_for(pair), cfg!(windows));
        assert_eq!(status.caps().is_none(), cfg!(windows));
        let playable = status.playable_rates.lock().unwrap().clone();
        assert_eq!(playable.is_empty(), cfg!(windows));
        // Nothing left to drop, or the probe still fits.
        assert!(!status.forget_caps_unless_for(pair));
    }

    /// A follower that closes without reopening (its ladder exhausted at a
    /// new graph rate) reports no device rate, period, opened channels or
    /// latency, while its probe, playable rates and widest mode stay.
    #[test]
    fn a_closed_follower_drops_its_opened_device_and_keeps_its_probe() {
        let status = FollowerStatus::default();
        status.set_caps(Arc::new(DeviceCapabilities::default()));
        status.set_playable_rates(vec![48_000]);
        status.device_rate.store(48_000, Ordering::Relaxed);
        status.period.store(480, Ordering::Relaxed);
        status.device_channels.store(2, Ordering::Relaxed);
        status.device_channels_max.store(8, Ordering::Relaxed);
        status
            .latency_ms
            .store(f64::to_bits(12.0), Ordering::Relaxed);
        status
            .comp_late_ms
            .store(f64::to_bits(1.5), Ordering::Relaxed);
        status.chain_graph.set(64.0);
        status.chain_frames.store(64, Ordering::Relaxed);
        status.pad_frames.store(32, Ordering::Relaxed);
        // Exercise the Windows close path on non-Windows test hosts too.
        if !cfg!(windows) {
            status.mark_closed();
        }
        status.set_error(Some("refused".into()));
        status.set_state(FollowerState::Off);
        let snap = status.snapshot();
        assert_eq!(
            (snap.device_rate, snap.period, snap.device_channels),
            (0, 0, 0)
        );
        assert_eq!(snap.device_channels_max, 8);
        assert_eq!(snap.playable_rates, vec![48_000]);
        assert!(status.caps().is_some());
        let f = FollowerConfig::new("hw:CARD=USB,DEV=0");
        let v = view(&f, Some(&snap), 0.0, None, None, false);
        assert_eq!(v.state, ipc::FollowerState::Off);
        assert_eq!((v.device_rate, v.period, v.device_channels), (0, 0, 0));
        assert_eq!(v.device_channels_max, 8);
        assert_eq!(v.latency_ms, 0.0);
        assert_eq!(v.offset_ms, 0.0);
        assert_eq!(v.latency, ipc::PathLatency::default());
        assert_eq!(v.playable_rates, vec![48_000]);
    }
}

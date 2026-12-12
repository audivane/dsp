//! Readiness: what the run waits for before it arms.

use audivane_protocol::RateRatio;
use audivane_protocol::ipc::{EngineState, FollowerState, MeasureChain, SinkChoice};
use std::time::{Duration, Instant};

use super::check::DeviceRoutes;
use super::run::Plan;

// ---------------------------------------------------------------------------
// Readiness: what the run waits for before it arms.

/// One look at the engine before a run arms.
#[derive(Clone, Debug, Default)]
pub(super) struct Readiness {
    /// Why the engine itself is not ready (not playing the DSP sink, no
    /// graph rate).
    engine: Option<String>,
    /// Why the multi-device alignment may still move (`outputs.settling`).
    settling: Option<String>,
    /// The first routed follower that is not heard: (device, its state
    /// explained).
    inaudible: Option<(String, String)>,
    /// What moves every device when it changes: the master's alignment and
    /// compensation (ms, µs).
    alignment: (f64, f64),
    /// The plan, when the engine is ready.
    plan: Option<Plan>,
}

/// A follower's state, for an error.
fn follower_state_text(s: &audivane_protocol::ipc::FollowerStatus) -> String {
    let what = match s.state {
        FollowerState::Parked => "parked".to_string(),
        FollowerState::Off => "not running".to_string(),
        FollowerState::Opening => "opening its device".to_string(),
        FollowerState::Locking => "locking (muted until its drift loop locks)".to_string(),
        FollowerState::Muted => {
            if !s.enabled {
                "muted (disabled)".to_string()
            } else {
                "muted (the master is off the DSP path, or its chain compensation is settling)"
                    .to_string()
            }
        }
        FollowerState::Lost => "lost (its device is gone or failed)".to_string(),
        FollowerState::Locked | FollowerState::Unaligned => "heard".to_string(),
    };
    match &s.error {
        Some(e) if !e.is_empty() => format!("{what}: {e}"),
        _ => what,
    }
}

/// Look at the engine and the routed followers: what is not ready yet,
/// and the plan once the engine plays. An error ends the run at once
/// (varispeed, a parked follower or a `bypass` route on a follower that is not at ×1).
pub(super) fn readiness(
    snap: &crate::api::EngineSnapshot,
    outputs: &audivane_protocol::ipc::OutputsStatus,
    routes: &DeviceRoutes,
    chain: MeasureChain,
) -> Result<Readiness, String> {
    let mut r = Readiness {
        settling: outputs.settling.clone(),
        alignment: (outputs.alignment_ms, outputs.master.compensation_us),
        ..Readiness::default()
    };
    if snap.varispeed.as_ref().is_some_and(|v| v.active) {
        return Err("varispeed is on".into());
    }
    if snap.state != EngineState::Playing || snap.active_sink != Some(SinkChoice::Dsp) {
        r.engine = Some(format!(
            "the engine is {:?} on {:?}, not playing the DSP sink",
            snap.state, snap.active_sink
        ));
    } else if snap.graph_rate == 0 {
        r.engine = Some("no graph rate".into());
    }
    let mut devices = Vec::new();
    for (dev, _) in routes {
        match dev {
            None => devices.push(("master".into(), snap.device.clone(), snap.output_rate)),
            Some(f) => match outputs.followers.iter().find(|s| &s.device == f) {
                Some(s) if matches!(s.state, FollowerState::Locked | FollowerState::Unaligned) => {
                    if chain == MeasureChain::Bypass && s.device_rate != snap.graph_rate {
                        return Err(format!(
                            "bypass on follower {f} needs its device at the graph rate ({} Hz); it runs at {} Hz: use the active chain, or a rate setting without upsampling",
                            snap.graph_rate, s.device_rate
                        ));
                    }
                    devices.push(("follower".into(), f.clone(), s.device_rate));
                }
                Some(s) if s.state == FollowerState::Parked => {
                    return Err(format!("follower {f} is parked"));
                }
                Some(s) => {
                    r.inaudible
                        .get_or_insert_with(|| (f.clone(), follower_state_text(s)));
                }
                None => {
                    r.inaudible
                        .get_or_insert_with(|| (f.clone(), "not running".into()));
                }
            },
        }
    }
    if r.engine.is_none() {
        r.plan = Some(Plan {
            graph_rate: snap.graph_rate,
            ratio: snap.ratio,
            output_rate: snap.output_rate,
            master: snap.device.clone(),
            devices,
        });
    }
    Ok(r)
}

/// How long the engine may take to play, and the alignment to settle.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a routed follower may stay unheard once the engine plays (and
/// since the alignment last moved: every follower re-acquires then).
const AUDIBLE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long everything must hold still before the run arms.
const STEADY: Duration = Duration::from_millis(500);

/// Paces [`readiness`]: the run arms once the engine plays, the alignment
/// has settled and every routed follower is heard, all for [`STEADY`]; it
/// gives up on a routed follower that stays unheard for
/// [`AUDIBLE_TIMEOUT`], and on anything else after [`READY_TIMEOUT`].
pub(super) struct ReadyGate {
    start: Instant,
    /// Since when the engine plays and the alignment holds its value.
    audible_from: Option<Instant>,
    alignment: Option<(f64, f64)>,
    steady_since: Option<(Instant, u32, RateRatio)>,
}

impl ReadyGate {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            start: now,
            audible_from: None,
            alignment: None,
            steady_since: None,
        }
    }

    /// One look: `Some(plan)` to arm, `None` to wait, an error to give up.
    pub(super) fn step(&mut self, now: Instant, r: Readiness) -> Result<Option<Plan>, String> {
        let late = now.duration_since(self.start) >= READY_TIMEOUT;
        if let Some(why) = r.engine {
            self.steady_since = None;
            self.audible_from = None;
            if late {
                return Err(format!(
                    "the engine was not ready within {} s: {why}",
                    READY_TIMEOUT.as_secs()
                ));
            }
            return Ok(None);
        }
        if self.alignment != Some(r.alignment) {
            self.alignment = Some(r.alignment);
            self.audible_from = Some(now);
        }
        let audible_from = *self.audible_from.get_or_insert(now);
        if let Some((device, state)) = &r.inaudible {
            self.steady_since = None;
            if now.duration_since(audible_from) >= AUDIBLE_TIMEOUT {
                return Err(format!(
                    "follower {device} is not heard after {} s: it is {state}",
                    AUDIBLE_TIMEOUT.as_secs()
                ));
            }
        }
        if let Some(why) = &r.settling {
            self.steady_since = None;
            if late {
                return Err(format!(
                    "the multi-device alignment did not settle within {} s: {why}",
                    READY_TIMEOUT.as_secs()
                ));
            }
            return Ok(None);
        }
        // Every path that keeps waiting ends at the deadline.
        let waiting = if let Some((device, state)) = &r.inaudible {
            format!("follower {device} is {state}")
        } else if let Some(plan) = r.plan {
            let key = (plan.graph_rate, plan.ratio);
            match self.steady_since {
                Some((t, g, q)) if (g, q) == key => {
                    if now.duration_since(t) >= STEADY {
                        return Ok(Some(plan));
                    }
                }
                _ => self.steady_since = Some((now, key.0, key.1)),
            }
            format!(
                "the rate is not steady ({} Hz, {})",
                plan.graph_rate, plan.ratio
            )
        } else {
            "no plan".to_string()
        };
        if late {
            return Err(format!(
                "the engine was not ready within {} s: {waiting}",
                READY_TIMEOUT.as_secs()
            ));
        }
        Ok(None)
    }
}

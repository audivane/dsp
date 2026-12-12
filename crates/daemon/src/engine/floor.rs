//! Circuit floor timing: whether a floor-bound circuit (one that never
//! solves below a minimum tier, such as the class AB feedback amp) runs in
//! real time on this machine at the tier and output rate it plays.
//!
//! Only a user edit that brings such a circuit in (or moves it to another
//! tier or output rate) is refused, and it is timed at once, within a
//! bounded probe. A landing without an edit (startup, a rate change) and an
//! internal rebuild (an overload step, its end, a rate plan, a device
//! rename) are never refused nor delayed: they play, and status warns once
//! a timing says the circuit is too slow, from the cache or from a timing
//! that runs on its own thread while the chain plays.
//!
//! Debug builds never time: an unoptimized solver is many times slower
//! than the packaged release build, which does. A debug daemon accepts every
//! floor-bound circuit without a warning (an accepted gap); tests seed the
//! timings instead.
use super::*;
use audivane_dsp_core::harmonics::circuit::policy::CircuitPolicy;
use audivane_protocol::ipc::{OverloadAction, OverloadReport};
use audivane_protocol::{CircuitSolverRate, HarmonicsCircuitModel, HarmonicsConfig};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// The share of real time above which a floor-bound circuit is refused on
/// an edit, and warned about otherwise.
const FLOOR_ADMISSION_SHARE: f64 = 1.0;

/// What one timing covers: a harmonics graph (JSON, tiers included) at an
/// output rate.
type Key = (String, u32);

enum Timing {
    /// The timed share of real time (`None`: nothing floor-bound to time).
    Measured(Option<f64>),
    /// Being timed on a timing thread.
    Running,
}

/// The timings of this daemon run.
static TIMINGS: LazyLock<Mutex<HashMap<Key, Timing>>> = LazyLock::new(Mutex::default);

fn timings() -> MutexGuard<'static, HashMap<Key, Timing>> {
    TIMINGS.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(harmonics: &HarmonicsConfig, output_rate: u32) -> Key {
    // A config that serialized for the IPC always serializes again.
    let json = serde_json::to_string(harmonics).unwrap_or_default();
    (json, output_rate)
}

/// The known timing of `key` (`None`: not timed yet, or being timed).
fn cached(key: &Key) -> Option<Option<f64>> {
    match timings().get(key) {
        Some(Timing::Measured(share)) => Some(*share),
        // Debug builds never time, so nothing waits on one.
        _ if cfg!(debug_assertions) => Some(None),
        _ => None,
    }
}

/// Time one channel of `harmonics` at `output_rate` now (bounded, see
/// `measure_floor_circuit_share`) and keep the result; one channel is the
/// work of one lane (stereo circuits run their channels on two lanes).
fn measure(harmonics: &HarmonicsConfig, output_rate: u32, key: Key) -> Result<Option<f64>, String> {
    if cfg!(debug_assertions) {
        return Ok(None);
    }
    let share = audivane_dsp_core::harmonics::measure_floor_circuit_share(
        harmonics,
        f64::from(output_rate),
        1,
    )
    .map_err(|error| error.to_string());
    // A graph that does not build here fails its chain build too, which
    // reports that: nothing is timed for it.
    timings().insert(key, Timing::Measured(share.clone().ok().flatten()));
    share
}

/// The first active circuit of `harmonics` whose floor is above Low.
fn floor_circuit(harmonics: &HarmonicsConfig) -> Option<&HarmonicsCircuitModel> {
    if !harmonics.is_active() {
        return None;
    }
    harmonics
        .active_circuits()
        .map(|(_, c)| c)
        .find(|c| c.model.min_solver_rate() != CircuitSolverRate::Low)
}

/// The chains of `cfg` (A, then B) with a floor-bound circuit, by side.
fn floor_chains(cfg: &EngineConfig) -> Vec<(&'static str, &HarmonicsConfig)> {
    if !cfg.dsp_enabled {
        return Vec::new();
    }
    let b = cfg.ab.as_ref().map(|ab| &ab.chain_b);
    [("A", Some(&cfg.chain)), ("B", b)]
        .into_iter()
        .filter_map(|(side, chain)| {
            let harmonics = chain?.harmonics.as_ref()?;
            floor_circuit(harmonics).map(|_| (side, harmonics))
        })
        .collect()
}

/// A floor-bound circuit this machine timed above real time.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FloorOverrun {
    label: &'static str,
    /// The tier asked for, and timed.
    tier: &'static str,
    floor: &'static str,
    /// The tier solves at the floor's rate here: no lower tier runs it.
    at_floor: bool,
    output_rate: u32,
    share: f64,
}

impl FloorOverrun {
    fn found(circuit: &HarmonicsCircuitModel, output_rate: u32, share: f64) -> Self {
        Self {
            label: circuit.model.label(),
            tier: circuit.solver_rate.label(),
            floor: circuit.model.min_solver_rate().label(),
            at_floor: CircuitPolicy::of(
                &circuit.model,
                circuit.solver_rate,
                f64::from(output_rate),
            )
            .is_ok_and(|policy| policy.at_floor),
            output_rate,
            share,
        }
    }

    /// The tier timed, named for the message.
    fn tier_phrase(&self) -> String {
        match (self.at_floor, self.tier == self.floor) {
            (true, true) => format!("its minimum solver tier ({})", self.floor),
            (true, false) => format!(
                "the {} solver tier, which already solves at its minimum ({}) here",
                self.tier, self.floor
            ),
            (false, _) => format!("the {} solver tier", self.tier),
        }
    }

    fn timing(&self) -> String {
        format!(
            "at {} Hz one channel took {:.0} % of real time on a clean test signal",
            self.output_rate,
            100.0 * self.share
        )
    }

    /// The edit's refusal: below the floor nothing runs the circuit, so
    /// the way out there is its fitted Approximation; above it, a lower
    /// tier.
    pub(crate) fn refusal(&self) -> String {
        let instead = if self.at_floor {
            "Play its fitted Approximation instead".to_owned()
        } else {
            format!("Choose a lower tier (down to {}) or Auto", self.floor)
        };
        format!(
            "this machine cannot run the {} in real time at {}: {}. {instead}",
            self.label,
            self.tier_phrase(),
            self.timing(),
        )
    }

    /// The same finding when nothing refuses it (a landing, an internal
    /// rebuild): the circuit plays as set and nothing is switched.
    pub(crate) fn notice(&self, source_rate: u32) -> OverloadReport {
        let lighter = if self.at_floor {
            "its fitted Approximation runs much lighter".to_owned()
        } else {
            format!("a lower tier (down to {}) or Auto runs lighter", self.floor)
        };
        OverloadReport {
            stage: "harmonics".into(),
            output_rate: self.output_rate,
            load: self.share,
            action: OverloadAction::CircuitFloor,
            solver_rate_hz: None,
            message: format!(
                "This machine may not run the {} in real time at {}: {}, so playback can drop \
                 out. It plays as set and nothing was switched; {lighter}.",
                self.label,
                self.tier_phrase(),
                self.timing(),
            ),
            episode: 0,
            applied: true,
            source_rate,
        }
    }
}

fn overrun(
    harmonics: &HarmonicsConfig,
    output_rate: u32,
    share: Option<f64>,
) -> Option<FloorOverrun> {
    let circuit = floor_circuit(harmonics)?;
    share
        .filter(|&share| share > FLOOR_ADMISSION_SHARE)
        .map(|share| FloorOverrun::found(circuit, output_rate, share))
}

/// An edit's admission: time the floor-bound circuits it brings in at
/// `output_rate` now (cached ones are not timed again), and refuse the
/// first too slow. One that already plays from `old` at the same output
/// rate is left as it plays (its warning stays): an edit elsewhere, or one
/// that turns A/B off, is not refused for it.
pub(crate) fn admit_edit(
    old: &EngineConfig,
    old_rate: Option<u32>,
    cfg: &EngineConfig,
    output_rate: u32,
) -> Result<(), String> {
    let playing = floor_chains(old);
    for (side, harmonics) in floor_chains(cfg) {
        if old_rate == Some(output_rate) && playing.iter().any(|(_, h)| *h == harmonics) {
            continue;
        }
        let key = key(harmonics, output_rate);
        let share = match cached(&key) {
            Some(share) => share,
            None => {
                measure(harmonics, output_rate, key).map_err(|e| format!("chain {side}: {e}"))?
            }
        };
        if let Some(found) = overrun(harmonics, output_rate, share) {
            return Err(format!("chain {side}: {}", found.refusal()));
        }
    }
    Ok(())
}

/// The circuit floor warning in status
/// ([`audivane_protocol::ipc::Status::circuit_floor`]): what the chains that
/// play were timed at. While their timing runs there is none.
#[derive(Clone, Default)]
pub(crate) struct FloorWatch(Arc<Mutex<Watched>>);

#[derive(Default)]
struct Watched {
    /// The floor-bound graphs that play (by side), their output rate and
    /// the source rate.
    playing: Vec<(&'static str, HarmonicsConfig)>,
    output_rate: u32,
    source_rate: u32,
    report: Option<OverloadReport>,
}

impl Watched {
    /// The warning from the timings known, and the graphs not timed yet.
    fn evaluate(&self) -> (Option<OverloadReport>, Vec<(HarmonicsConfig, Key)>) {
        let mut report = None;
        let mut untimed = Vec::new();
        for (side, harmonics) in &self.playing {
            let key = key(harmonics, self.output_rate);
            match cached(&key) {
                Some(share) => {
                    if report.is_none()
                        && let Some(found) = overrun(harmonics, self.output_rate, share)
                    {
                        log::warn!("chain {side}: {}; playing it as set", found.refusal());
                        report = Some(found.notice(self.source_rate));
                    }
                }
                None => untimed.push((harmonics.clone(), key)),
            }
        }
        (report, untimed)
    }
}

impl FloorWatch {
    fn lock(&self) -> MutexGuard<'_, Watched> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn report(&self) -> Option<OverloadReport> {
        self.lock().report.clone()
    }

    /// `cfg` plays at `output_rate` (`None`: no DSP chain does) from
    /// `source_rate`: warn from what is timed, and time the rest on a
    /// timing thread, which warns when it is done. Never refuses, never
    /// waits.
    pub(crate) fn note(&self, cfg: &EngineConfig, output_rate: Option<u32>, source_rate: u32) {
        let mut watched = self.lock();
        watched.playing = match output_rate {
            Some(_) => floor_chains(cfg)
                .into_iter()
                .map(|(side, h)| (side, h.clone()))
                .collect(),
            None => Vec::new(),
        };
        watched.output_rate = output_rate.unwrap_or_default();
        watched.source_rate = source_rate;
        let (report, untimed) = watched.evaluate();
        watched.report = report;
        // Each graph is timed once: one already being timed is left to
        // the thread timing it.
        let to_time: Vec<_> = {
            let mut timings = timings();
            untimed
                .into_iter()
                .filter(|(_, key)| {
                    if timings.contains_key(key) {
                        return false;
                    }
                    timings.insert(key.clone(), Timing::Running);
                    true
                })
                .collect()
        };
        drop(watched);
        if to_time.is_empty() {
            return;
        }
        let keys: Vec<Key> = to_time.iter().map(|(_, key)| key.clone()).collect();
        let watch = self.clone();
        let spawned = std::thread::Builder::new()
            .name("circuit-timing".into())
            .spawn(move || {
                for (harmonics, key) in to_time {
                    let rate = key.1;
                    if let Err(e) = measure(&harmonics, rate, key) {
                        log::debug!("circuit floor timing at {rate} Hz failed: {e}");
                    }
                }
                // Warn for what plays now, which may have moved on.
                let mut watched = watch.lock();
                watched.report = watched.evaluate().0;
            });
        if let Err(e) = spawned {
            log::warn!("circuit floor timing not started: {e}");
            let mut timings = timings();
            for key in keys {
                timings.remove(&key);
            }
        }
    }
}

/// Seed a timing (tests run debug builds, which never time).
#[cfg(test)]
pub(crate) fn seed_timing(harmonics: &HarmonicsConfig, output_rate: u32, share: f64) {
    timings().insert(key(harmonics, output_rate), Timing::Measured(Some(share)));
}

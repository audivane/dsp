//! Live custom circuit value edits.
//!
//! A `set_harmonics` whose graph differs only in the values of custom
//! circuits chain A plays, each wired as before
//! ([`audivane_dsp_core::harmonics::custom_live_edits`]), with DSP on and
//! no A/B pair, is a live edit. It is classified against the latest edit
//! queued (else the config), so a return to the values the config holds
//! queues too. The call returns at once with a revision queued; rapid
//! edits coalesce (the latest wins, an older one waiting is dropped). One
//! worker thread takes the latest, off the locks:
//!
//! 1. Admit the new decks at every rate they can land on (preflight
//!    and verdict cache). A refusal keeps the config and the
//!    playing revision and reports the gate's diagnostic.
//! 2. Under the build slot and the mutation lock (no staged chain edit in
//!    flight): drop the edit as superseded when any other write committed
//!    the config since it was queued, check each playing stage can take it
//!    live, post it to their lanes
//!    ([`audivane_dsp_core::harmonics::circuit::custom::play::live`]) and
//!    commit the config without a rebuild
//!    ([`crate::api::Engine::apply_live_custom`]).
//! 3. Under the same locks, an edit that cannot play live everywhere goes
//!    through the ordinary chain edit instead (a rebuild): its ceiling rises
//!    above a playing chain's planned bound, a post fails, or the engine
//!    may still land a chain built from the older values. When that rebuild
//!    fails after the edit was posted to some lanes, the edit is refused
//!    and those lanes are posted the committed values back, as a newer
//!    revision ([`Service::restore_live_lanes`]), so what plays matches the
//!    config.
//!
//! Every other committed config write supersedes the edits queued before
//! it ([`Service::note_live_config_write`]): a waiting edit is dropped and
//! one being applied finds the generation moved.
//!
//! The lanes crossfade old and new, or swap serially when the advisory
//! CPU figure has no room for both revisions at once.

use super::helpers::invalid_params;
use super::*;
use audivane_dsp_core::harmonics::circuit::custom::Deck;
use audivane_dsp_core::harmonics::circuit::custom::play::live::{self, OfferError};
use audivane_protocol::ipc::{CustomCircuitEdit, CustomCircuitEditState, CustomCircuitSwap};
use std::cell::Cell;

thread_local! {
    /// The live edit worker commits its own edit on this thread: the write
    /// does not supersede the edits queued behind it.
    static WORKER_WRITE: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` as the worker's own write ([`WORKER_WRITE`]).
fn worker_write<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            WORKER_WRITE.set(false);
        }
    }
    WORKER_WRITE.set(true);
    let _reset = Reset;
    f()
}

/// The live edits queued and the latest outcome.
#[derive(Default)]
pub(super) struct LiveEdits {
    state: Mutex<LiveState>,
    /// Signalled when the worker stops.
    idle: Condvar,
}

/// One edit queued.
struct Queued {
    revision: u64,
    harmonics: HarmonicsConfig,
    /// [`LiveState::generation`] when it was queued.
    generation: u64,
}

#[derive(Default)]
struct LiveState {
    /// The latest revision accepted.
    requested: u64,
    /// The latest revision applied (in the config, posted to the lanes).
    applied: u64,
    /// Waiting for the worker: the latest edit only.
    waiting: Option<Queued>,
    /// The graph of the latest edit queued and not superseded (waiting or
    /// being applied): the next `set_harmonics` is classified against it.
    base: Option<HarmonicsConfig>,
    /// Bumped by every other committed config write.
    generation: u64,
    /// The worker is running.
    running: bool,
    /// How the last finished edit ended (`None`: none finished yet).
    last: Option<Outcome>,
    /// The revision `last` belongs to: an edit older than it never
    /// records its outcome over it.
    last_revision: u64,
}

/// How a live edit ended.
#[derive(Clone, Debug)]
enum Outcome {
    /// Posted to the lanes and committed (`None`: the config already held
    /// it, nothing to swap).
    Applied(Option<CustomCircuitSwap>),
    Rebuilt(String),
    Refused {
        device: Option<String>,
        reason: String,
    },
    Superseded,
}

impl LiveEdits {
    fn lock(&self) -> MutexGuard<'_, LiveState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What status reports ([`audivane_protocol::ipc::Status::custom_circuit_edit`]).
    pub(super) fn status(&self) -> Option<CustomCircuitEdit> {
        let st = self.lock();
        if st.requested == 0 {
            return None;
        }
        let mut edit = CustomCircuitEdit {
            requested: st.requested,
            applied: st.applied,
            state: CustomCircuitEditState::Pending,
            device: None,
            reason: None,
            swap: None,
        };
        if st.waiting.is_some() || st.running {
            return Some(edit);
        }
        match st.last.clone() {
            Some(Outcome::Applied(swap)) => {
                edit.state = CustomCircuitEditState::Applied;
                edit.swap = swap;
            }
            Some(Outcome::Rebuilt(reason)) => {
                edit.state = CustomCircuitEditState::Rebuilt;
                edit.reason = Some(reason);
            }
            Some(Outcome::Refused { device, reason }) => {
                edit.state = CustomCircuitEditState::Refused;
                edit.device = device;
                edit.reason = Some(reason);
            }
            Some(Outcome::Superseded) | None => {
                edit.state = CustomCircuitEditState::Superseded;
            }
        }
        Some(edit)
    }

    /// A live edit is queued or being applied.
    fn settling(&self) -> bool {
        let st = self.lock();
        st.waiting.is_some() || st.running
    }

    /// A lane revision for posting the committed values back after a
    /// refused edit ([`Service::restore_live_lanes`]): above every revision
    /// handed out, with an edit still waiting renumbered above it, so the
    /// revisions posted keep rising.
    fn reserve_revision(&self) -> u64 {
        let mut guard = self.lock();
        let st = &mut *guard;
        st.requested += 1;
        let revision = st.requested;
        if let Some(waiting) = st.waiting.as_mut() {
            st.requested += 1;
            waiting.revision = st.requested;
        }
        revision
    }

    /// The committed values went to the lanes again as `revision`.
    fn restored(&self, revision: u64) {
        let mut st = self.lock();
        st.applied = st.applied.max(revision);
    }

    /// Another write committed the config: the edits queued before it are
    /// superseded (module docs).
    fn config_written(&self) {
        let mut st = self.lock();
        st.generation += 1;
        st.base = None;
        if let Some(dropped) = st.waiting.take() {
            st.last = Some(Outcome::Superseded);
            st.last_revision = dropped.revision;
        }
    }
}

impl Service {
    /// A committed config write (from [`Self::note_config_change`], under
    /// the mutation lock): unless it is the live edit worker's own, it
    /// supersedes the live edits queued before it.
    pub(super) fn note_live_config_write(&self) {
        if !WORKER_WRITE.get() {
            self.live_edits.config_written();
        }
    }

    /// A live edit is queued, being applied, or swapping on a playing
    /// lane: readouts of the playing graph are of the outgoing revision.
    pub(super) fn custom_live_settling(&self) -> bool {
        use audivane_dsp_core::harmonics::circuit::custom::play;
        self.live_edits.settling() || play::lanes().iter().any(|l| l.swap.is_some())
    }

    /// The live edit `harmonics` would be on the config now: its devices
    /// and new decks (module docs). `None`: an ordinary edit.
    pub(super) fn live_custom_edit(
        &self,
        harmonics: &HarmonicsConfig,
    ) -> Option<Vec<(String, Deck)>> {
        let cfg = self.config();
        if !cfg.dsp_enabled || cfg.ab.is_some() {
            return None;
        }
        let playing = cfg.chain.harmonics.as_ref()?;
        if config::expert::active(playing) || config::expert::active(harmonics) {
            return None;
        }
        audivane_dsp_core::harmonics::custom_live_edits(playing, harmonics)
    }

    /// `harmonics` is a live edit on the latest edit queued, else on the
    /// config (module docs).
    pub(super) fn queues_live(&self, harmonics: &HarmonicsConfig) -> bool {
        let base = self.live_edits.lock().base.clone();
        let cfg = self.config();
        if !cfg.dsp_enabled || cfg.ab.is_some() {
            return false;
        }
        base.or(cfg.chain.harmonics).is_some_and(|playing| {
            // Expert changes require checked serial rebuilds. A mailbox
            // swap can make the line worker refuse to copy the new player.
            !config::expert::active(&playing)
                && !config::expert::active(harmonics)
                && audivane_dsp_core::harmonics::custom_live_edits(&playing, harmonics).is_some()
        })
    }

    /// [`Call::SetHarmonics`]: queue a live edit (module docs) and answer
    /// at once, or `None` for the ordinary edit path.
    pub(super) fn queue_live_custom_edit(
        &self,
        harmonics: &Option<HarmonicsConfig>,
    ) -> Option<Result<Value, RpcError>> {
        let harmonics = harmonics.as_ref()?;
        if !self.queues_live(harmonics) {
            return None;
        }
        if let Err(e) = config::validate_harmonics("harmonics", harmonics) {
            return Some(Err(invalid_params(e)));
        }
        let start = {
            let mut st = self.live_edits.lock();
            st.requested += 1;
            // The latest wins: an older edit still waiting is dropped.
            st.waiting = Some(Queued {
                revision: st.requested,
                harmonics: harmonics.clone(),
                generation: st.generation,
            });
            st.base = Some(harmonics.clone());
            !std::mem::replace(&mut st.running, true)
        };
        if start {
            let me = self.me.clone();
            let spawned = std::thread::Builder::new()
                .name("avdsp-custom-live".into())
                .spawn(move || {
                    if let Some(service) = me.upgrade() {
                        service.run_live_edits();
                    }
                });
            if let Err(error) = spawned {
                let mut st = self.live_edits.lock();
                st.running = false;
                st.waiting = None;
                st.base = None;
                return Some(Err(RpcError {
                    code: RpcError::INTERNAL,
                    message: format!("Could not start the live circuit edit: {error}"),
                }));
            }
        }
        Some(Ok(Value::Null))
    }

    /// The worker: apply the latest queued edit until none waits.
    fn run_live_edits(&self) {
        loop {
            let queued = {
                let mut st = self.live_edits.lock();
                match st.waiting.take() {
                    Some(next) => next,
                    None => {
                        st.running = false;
                        st.base = None;
                        self.live_edits.idle.notify_all();
                        return;
                    }
                }
            };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.apply_live_custom_edit(&queued)
            }))
            .unwrap_or_else(|_| Outcome::Refused {
                device: None,
                reason: "The live circuit edit stopped unexpectedly.".into(),
            });
            let mut st = self.live_edits.lock();
            let landed = matches!(outcome, Outcome::Applied(_) | Outcome::Rebuilt(_));
            if landed {
                st.applied = st.applied.max(queued.revision);
            }
            // Another write committed meanwhile (its admission ran off the
            // locks, before the generation check): the edit was superseded,
            // whatever stopped it. A later edit's outcome, a supersession
            // included, stands.
            let outcome = if !landed && st.generation != queued.generation {
                Outcome::Superseded
            } else {
                outcome
            };
            if queued.revision >= st.last_revision {
                st.last = Some(outcome);
                st.last_revision = queued.revision;
            }
            if st.waiting.is_none() {
                st.base = None;
            }
        }
    }

    /// Admit, check, post and commit one live edit (module docs).
    fn apply_live_custom_edit(&self, queued: &Queued) -> Outcome {
        let (revision, harmonics) = (queued.revision, &queued.harmonics);
        // 1. Admission at every landing rate, off the locks.
        let jobs = audivane_dsp_core::harmonics::custom_admissions(harmonics);
        config::preflight_custom(&jobs);
        if let Err(reason) = audivane_dsp_core::harmonics::check_custom_admissions(harmonics) {
            let device = harmonics
                .devices
                .iter()
                .find(|d| reason.starts_with(&format!("device {:?}", d.id)))
                .map(|d| d.id.clone());
            log::info!("live circuit edit {revision} refused: {reason}");
            return Outcome::Refused { device, reason };
        }
        // 2. Under the build slot and the mutation lock.
        let _slot = self.chain_edit.lock().unwrap_or_else(|e| e.into_inner());
        let mutation = self.lock_mutation();
        if self.live_edits.lock().generation != queued.generation {
            return Outcome::Superseded;
        }
        let committed = self.config();
        if committed.chain.harmonics.as_ref() == Some(harmonics) {
            return Outcome::Applied(None);
        }
        let mut next = committed.clone();
        next.chain.harmonics = Some(harmonics.clone());
        if let Err(reason) = config::expert::validate(&next) {
            return Outcome::Refused {
                device: None,
                reason,
            };
        }
        let Some(edits) = self.live_custom_edit(harmonics) else {
            return Outcome::Superseded;
        };
        for (device, deck) in &edits {
            match live::check(device, deck) {
                Ok(()) => {}
                Err(OfferError::Refused(reason)) => {
                    return Outcome::Refused {
                        device: Some(device.clone()),
                        reason,
                    };
                }
                Err(OfferError::Rebuild(reason)) => {
                    // Nothing posted yet.
                    return self.rebuild_live_edit(mutation, harmonics, Some(device), reason, None);
                }
            }
        }
        let serial = !self.crossfade_fits(&edits);
        for (device, deck) in &edits {
            if let Err(e) = live::offer(device, deck, serial, revision) {
                // A stage built meanwhile cannot take it: the lanes posted
                // swap to the new values, the rebuild brings the rest.
                let reason = match e {
                    OfferError::Refused(r) | OfferError::Rebuild(r) => r,
                };
                log::info!("live circuit edit {revision}: {device}: {reason}; rebuilding");
                return self.rebuild_live_edit(
                    mutation,
                    harmonics,
                    Some(device),
                    reason,
                    Some(serial),
                );
            }
        }
        let effective = self.lock_overload().plan(&next);
        match self.engine.apply_live_custom(&effective) {
            Ok(true) => {}
            Ok(false) => {
                let reason = "A chain build was in flight, so the edit rebuilt the chain.";
                return self.rebuild_live_edit(
                    mutation,
                    harmonics,
                    None,
                    reason.into(),
                    Some(serial),
                );
            }
            Err(e) => {
                return self.rebuild_live_edit(mutation, harmonics, None, e.message, Some(serial));
            }
        }
        worker_write(|| {
            self.remember_edit(&next, None);
            self.note_config_change();
            if let Err(e) = self.persist(&next) {
                log::warn!("live circuit edit {revision}: {}", e.message);
            }
        });
        drop(mutation);
        Outcome::Applied(Some(if serial {
            CustomCircuitSwap::Serial
        } else {
            CustomCircuitSwap::Crossfade
        }))
    }

    /// Step 3 (module docs): the ordinary chain edit, under the locks the
    /// caller holds (the build slot and `mutation`), so no other write
    /// lands between the check and the rebuild. `posted`: the edit was
    /// already posted to some lanes (with this swap kind); a failed rebuild
    /// posts them the committed values back.
    fn rebuild_live_edit(
        &self,
        mutation: MutexGuard<'_, ()>,
        harmonics: &HarmonicsConfig,
        device: Option<&String>,
        reason: String,
        posted: Option<bool>,
    ) -> Outcome {
        let next = harmonics.clone();
        let rebuilt = worker_write(|| {
            self.edit_chain_held(mutation, |cfg| {
                cfg.chain.harmonics = Some(next);
                Ok(None)
            })
        });
        let e = match rebuilt {
            Ok(_) => return Outcome::Rebuilt(reason),
            Err(e) => e,
        };
        let mut reason = e.message;
        if let Some(serial) = posted
            && let Err(stuck) = self.restore_live_lanes(harmonics, serial)
        {
            log::warn!("live circuit edit refused, but its new values still play: {stuck}");
            reason = format!(
                "{reason} The new values could not be withdrawn from the playing circuit \
                 ({stuck}) and play until the chain is rebuilt."
            );
        }
        Outcome::Refused {
            device: device.cloned(),
            reason,
        }
    }

    /// After a refused edit `refused` that was posted to some lanes: post
    /// the committed decks back to every playing stage that does not play
    /// them (the lanes that took the edit), as a newer revision, so the
    /// per-revision latch and [`live::lagging`] stay coherent. Under the
    /// build slot the caller holds and the mutation lock again (the failed
    /// rebuild released it), against the config committed now. Only the
    /// ordinary post and swap reach the audio thread. `Err`: some stage
    /// could not take them (it keeps the new values until a rebuild).
    fn restore_live_lanes(&self, refused: &HarmonicsConfig, serial: bool) -> Result<(), String> {
        let _mutation = self.lock_mutation();
        let committed = self.config();
        let Some(playing) = committed.chain.harmonics.as_ref() else {
            return Ok(());
        };
        // `None`: the committed graph is wired otherwise now; the write that
        // changed it rebuilt the chain.
        let Some(decks) = audivane_dsp_core::harmonics::custom_live_edits(refused, playing) else {
            return Ok(());
        };
        let behind: Vec<(String, Deck)> = decks
            .into_iter()
            .filter(|(device, deck)| live::lagging(device, deck))
            .collect();
        if behind.is_empty() {
            return Ok(());
        }
        let revision = self.live_edits.reserve_revision();
        let mut stuck = Vec::new();
        for (device, deck) in &behind {
            if let Err(e) = live::offer(device, deck, serial, revision) {
                let reason = match e {
                    OfferError::Refused(r) | OfferError::Rebuild(r) => r,
                };
                stuck.push(format!("{device}: {reason}"));
            }
        }
        if !stuck.is_empty() {
            return Err(stuck.join("; "));
        }
        self.live_edits.restored(revision);
        log::info!("live circuit edit refused: the committed values return as revision {revision}");
        Ok(())
    }

    /// Both revisions fit the advisory budget while they cross: the
    /// playing landing's advisory load (unknown counts as none) plus a
    /// second copy of each edited deck at each playing stage's rate.
    fn crossfade_fits(&self, edits: &[(String, Deck)]) -> bool {
        let snap = self.engine.snapshot();
        let load = self
            .engine
            .cpu_projection(snap.chain_swap_seq)
            .and_then(|p| p.load)
            .unwrap_or(0.0);
        let extra: f64 = edits
            .iter()
            .flat_map(|(device, deck)| {
                live::target_rates(device, deck)
                    .into_iter()
                    .map(move |(rate, lanes)| live::crossfade_cost(deck, rate, lanes))
            })
            .sum();
        load + extra <= crate::control::cpu_budget::RT_BUDGET
    }
}

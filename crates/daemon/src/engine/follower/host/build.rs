use super::{FollowerHost, chain_inputs_differ, follower_reopens, has_patch, own_config};
use crate::engine::follower::device::{LadderFn, playable_engine_rates, publish_playable};
use crate::engine::follower::governor::SolverGovernor;
use crate::engine::follower::opening::{BuiltFollowerChain, ChainBuildError, OpenedAt};
use crate::engine::follower::swaps::PlaybackIdentity;
use crate::engine::ir::IrCache;
use crate::engine::workers::FollowerWorker;
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

struct FollowerBuild {
    landing: Option<OpenedAt>,
    generation: u32,
    old: EngineConfig,
    cfg: EngineConfig,
    caps: Option<Arc<DeviceCapabilities>>,
    patched: bool,
    configured: bool,
    worker: Option<Arc<FollowerWorker>>,
    playable: Option<Vec<u32>>,
    reopens: bool,
    built: Option<Result<BuiltFollowerChain, ChainBuildError>>,
}

/// Status probe `caps` when it describes `cfg`'s output pair.
fn caps_for<'a>(
    caps: Option<&'a DeviceCapabilities>,
    cfg: &EngineConfig,
) -> Option<&'a DeviceCapabilities> {
    caps.filter(|c| crate::control::follower_chain::probe_fits(c, cfg.output_channels))
}

impl FollowerBuild {
    fn validate_circuit(&self, ladder: &LadderFn) -> Result<(), String> {
        let Some(at) = self.landing else {
            return Ok(());
        };
        let cfg = &self.cfg;
        if !self.configured || !cfg.dsp_enabled || cfg.chain.harmonics.is_none() {
            return Ok(());
        }
        let rate = at.graph_rate;
        // A probe taken for the old pair's width does not describe the new
        // pair: the landing is checked without one, as before a probe.
        let caps = caps_for(self.caps.as_deref(), cfg);
        let choices = |cfg: &EngineConfig| {
            let view =
                caps.map(|c| crate::control::follower_chain::output_view(c, cfg.output_channels));
            ladder(cfg, rate, view.as_ref())
        };
        let next = choices(cfg);
        let inputs_changed = chain_inputs_differ(&self.old, cfg);
        let reopening = self.old.output_channels != cfg.output_channels
            || (at.landing_displaced && inputs_changed)
            || (self.patched && choices(&self.old) != next);
        if !reopening && !inputs_changed {
            return Ok(());
        }
        let ratio = if reopening {
            match caps
                .and_then(|c| crate::control::follower_chain::probed_landing(c, cfg, rate, &next))
            {
                Some(Ok((landing, _))) => landing,
                Some(Err(_)) => at.ratio,
                None => next.first().copied().unwrap_or(at.ratio),
            }
        } else {
            at.ratio
        };
        if let Some(output) = ratio.output_rate(rate) {
            crate::engine::validation::validate_saved_circuit_edits(&self.old, cfg, output)?;
        }
        crate::engine::validation::validate_fixed_circuit_at(&cfg.chain, rate, ratio)
    }
}

/// Same-landing follower builds for the same request as the master candidate.
pub(in crate::engine) struct FollowerBuilds {
    by_device: BTreeMap<String, FollowerBuild>,
    ladder: LadderFn,
    plans: Option<(crate::api::RatePlan, crate::api::RatePlan)>,
}

impl FollowerBuilds {
    pub(in crate::engine) fn validate_fixed_circuits(&self) -> Result<(), String> {
        for (device, job) in &self.by_device {
            job.validate_circuit(&self.ladder)
                .map_err(|e| format!("follower {device}: {e}"))?;
        }
        Ok(())
    }

    pub(in crate::engine) fn build(
        &mut self,
        old_plan: &crate::api::RatePlan,
        new_plan: &crate::api::RatePlan,
    ) {
        let private_plan = Mutex::new(new_plan.clone());
        for job in self.by_device.values_mut().filter(|job| job.configured) {
            let caps = caps_for(job.caps.as_deref(), &job.cfg);
            job.playable = caps.map(|c| playable_engine_rates(c, &job.cfg, &self.ladder));
            let Some(at) = job.landing else { continue };
            if !chain_inputs_differ(&job.old, &job.cfg)
                && old_plan.substitute(&job.cfg, at.graph_rate)
                    == new_plan.substitute(&job.cfg, at.graph_rate)
            {
                continue;
            }
            job.reopens = job.old.output_channels != job.cfg.output_channels
                || follower_reopens(&self.ladder, &at, &job.old, &job.cfg, job.patched, caps);
            if job.reopens {
                continue;
            }
            job.built = Some(crate::engine::builder::follower_chain(
                &private_plan,
                &job.cfg,
                at.graph_rate,
                at.ratio,
                at.format,
                at.pcm_period_frames,
                job.worker.as_deref(),
                crate::control::cpu_budget::measured(),
            ));
        }
        self.plans = Some((old_plan.clone(), new_plan.clone()));
    }

    fn changes_plan_for(&self, cfg: &EngineConfig, opened: Option<OpenedAt>) -> bool {
        self.plans
            .as_ref()
            .zip(opened)
            .is_some_and(|((old, new), at)| {
                old.substitute(cfg, at.graph_rate) != new.substitute(cfg, at.graph_rate)
            })
    }
}

impl FollowerHost {
    pub(in crate::engine) fn capture_builds(&self, master: &EngineConfig) -> FollowerBuilds {
        let by_device = self
            .by_device
            .iter()
            .filter_map(|(device, h)| {
                let request = h.config.lock().ok()?;
                let landing = *h.opened.lock().ok()?;
                let worker = (!h.status.worker_pending.load(Ordering::Acquire))
                    .then(|| request.worker.clone())
                    .flatten();
                Some((
                    device.clone(),
                    FollowerBuild {
                        landing,
                        generation: h.status.config_generation.load(Ordering::Acquire),
                        old: request.config.clone(),
                        cfg: own_config(master, device),
                        caps: h.status.caps(),
                        patched: h.patched || has_patch(master, device),
                        configured: master.outputs.playing().iter().any(|f| f.device == *device),
                        worker,
                        playable: None,
                        reopens: false,
                        built: None,
                    },
                ))
            })
            .collect();
        FollowerBuilds {
            by_device,
            ladder: self.ladder.clone(),
            plans: None,
        }
    }

    pub(in crate::engine) fn builds_still_fit(&self, builds: &FollowerBuilds) -> bool {
        self.by_device.len() == builds.by_device.len()
            && self.by_device.iter().all(|(device, h)| {
                builds.by_device.get(device).is_some_and(|build| {
                    h.opened.lock().is_ok_and(|at| *at == build.landing)
                        && h.status.config_generation.load(Ordering::Acquire) == build.generation
                        && h.status.caps() == build.caps
                })
            })
    }

    /// The master's config changed: every follower's slot follows, with
    /// its own chain patch; an open follower whose chain changed gets one
    /// built for its device (swapped in on its thread), or reopens when its
    /// own chain asks for another ratio. Returns whether a reload
    /// invalidated a follower's IR inputs.
    pub(in crate::engine) fn config_changed(
        &mut self,
        master: &EngineConfig,
        reload_calibration: bool,
        mut builds: Option<&mut FollowerBuilds>,
    ) -> bool {
        let mut fresh_irs = IrCache::new();
        let mut irs_changed = false;
        for (device, h) in &mut self.by_device {
            if !master.outputs.playing().iter().any(|f| f.device == *device) {
                continue;
            }
            let cfg = own_config(master, device);
            h.reap();
            let Ok(mut request) = h.config.lock() else {
                continue;
            };
            let opened = h.opened.lock().ok().and_then(|g| *g);
            let old = std::mem::replace(&mut request.config, cfg.clone());
            let worker = if h.status.worker_pending.load(Ordering::Acquire) {
                None
            } else {
                request.worker.clone()
            };
            let inputs_changed = chain_inputs_differ(&old, &cfg)
                || builds
                    .as_ref()
                    .is_some_and(|builds| builds.changes_plan_for(&cfg, opened));
            // An in-progress open has no accepted build to compare. Its
            // config generation must change before it can publish stale IRs.
            let reload = reload_calibration
                && !inputs_changed
                && cfg.dsp_enabled
                && cfg.chain.convolution.iter().any(|item| item.enabled)
                && (opened.is_none()
                    || opened.is_some_and(|at| {
                        h.status.rejected(h.status.requested(at.open_generation))
                    })
                    || request
                        .convolution
                        .as_ref()
                        .is_none_or(|built| !built.matches(&mut fresh_irs)));
            let channels_changed = old.output_channels != cfg.output_channels;
            // A probe taken for the old pair's width would grey rates and
            // refuse landings the new pair plays: rates stay unknown until
            // the reopen probes for it.
            if channels_changed && h.status.forget_caps_unless_for(cfg.output_channels) {
                log::info!("follower {device}: its probe was for the old output pair");
            }
            let reset_worker =
                (reload || channels_changed || inputs_changed).then(|| request.worker.clone());
            let generation = if reload || channels_changed || inputs_changed {
                request.convolution = None;
                h.status
                    .config_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1)
            } else {
                h.status.config_generation.load(Ordering::Acquire)
            };
            drop(request);
            if let Some(worker) = reset_worker {
                h.reset_panic_recovery(worker.as_ref());
            }
            irs_changed |= reload;
            // A staged edit already priced the ladders. A follower that
            // opens with a new probe publishes its own playable rates.
            let caps = h.status.caps();
            let was_staged = builds.is_some();
            let mut staged = builds.as_mut().and_then(|builds| {
                builds
                    .by_device
                    .get_mut(device)
                    .filter(|job| job.landing == opened && job.caps == caps)
            });
            if let Some(job) = &mut staged {
                if let Some(rates) = job.playable.take() {
                    h.status.set_playable_rates(rates);
                }
            } else if !was_staged {
                publish_playable(&h.status, caps.as_deref(), &cfg, &self.ladder);
            }
            // Another output pair: its device opens again, at the channel
            // count the pair needs.
            if channels_changed {
                log::info!("follower {device}: its output channels changed, it reopens");
                h.patched = has_patch(master, device);
                h.controls.request_reopen();
                continue;
            }
            if !reload && !inputs_changed {
                h.patched = has_patch(master, device);
                continue;
            }
            h.solver = SolverGovernor::default();
            h.status.clear_auto_solver_rate();
            let patched = has_patch(master, device);
            let Some(at) = opened else {
                h.patched = patched;
                continue;
            };
            let was_patched = std::mem::replace(&mut h.patched, patched);
            let open = at.open_generation;
            let mut built_here;
            let built = if let Some(job) = staged {
                if job.reopens {
                    log::info!("follower {device}: rechecking its landing after a chain edit");
                    h.controls.request_reopen();
                    continue;
                }
                &mut job.built
            } else if was_staged {
                // The follower opened after the commit check. Its next
                // open reads the newly committed slot.
                h.controls.request_reopen();
                continue;
            } else {
                if follower_reopens(
                    &self.ladder,
                    &at,
                    &old,
                    &cfg,
                    was_patched || patched,
                    caps.as_deref(),
                ) {
                    log::info!("follower {device}: rechecking its landing after a chain edit");
                    h.controls.request_reopen();
                    continue;
                }
                built_here = Some((self.build)(
                    &cfg,
                    at.graph_rate,
                    at.ratio,
                    at.format,
                    at.pcm_period_frames,
                    worker.as_deref(),
                    crate::control::cpu_budget::measured(),
                ));
                &mut built_here
            };
            if let Some(Err(e)) = built.as_ref() {
                log::warn!("follower {device}: chain not rebuilt: {e}");
                if matches!(e, ChainBuildError::Landing(_)) {
                    h.controls.request_reopen();
                }
            } else if let Ok(mut request) = h.config.lock()
                && h.opened
                    .lock()
                    .is_ok_and(|at| at.is_some_and(|at| at.open_generation == open))
                && let Some(Ok(BuiltFollowerChain { chain, convolution })) = built.take()
            {
                request.convolution = Some(convolution);
                request.playing_config = Some(cfg.clone());
                h.swaps.offer(
                    chain,
                    PlaybackIdentity {
                        open,
                        config: generation,
                    },
                );
            }
        }
        irs_changed
    }

    /// Rebuild any open follower whose opened rate's upsampler substitute
    /// changed in the per-rate plan.
    pub fn rebuild_for_rate_plan(
        &mut self,
        master: &EngineConfig,
        old: &crate::api::RatePlan,
        new: &crate::api::RatePlan,
    ) {
        for (device, h) in &mut self.by_device {
            if !master.outputs.playing().iter().any(|f| f.device == *device) {
                continue;
            }
            let cfg = own_config(master, device);
            h.reap();
            let Some(OpenedAt {
                graph_rate: rate,
                ratio,
                format,
                open_generation: open,
                landing_displaced,
                pcm_period_frames,
            }) = h.opened.lock().ok().and_then(|g| *g)
            else {
                continue;
            };
            if old.substitute(&cfg, rate) == new.substitute(&cfg, rate) {
                continue;
            }
            if landing_displaced {
                if let Ok(mut request) = h.config.lock()
                    && h.opened
                        .lock()
                        .is_ok_and(|at| at.is_some_and(|at| at.open_generation == open))
                {
                    request.convolution = None;
                    h.status.config_generation.fetch_add(1, Ordering::AcqRel);
                    h.controls.request_reopen();
                }
                continue;
            }
            let worker = h.build_worker();
            match (self.build)(
                &cfg,
                rate,
                ratio,
                format,
                pcm_period_frames,
                worker.as_deref(),
                crate::control::cpu_budget::measured(),
            ) {
                Ok(BuiltFollowerChain {
                    chain, convolution, ..
                }) => {
                    h.solver = SolverGovernor::default();
                    h.status.clear_auto_solver_rate();
                    // The request slot serializes this generation with a new open.
                    let mut offered = None;
                    if let Ok(mut request) = h.config.lock() {
                        let current_open = h
                            .opened
                            .lock()
                            .ok()
                            .and_then(|g| *g)
                            .map(|at| at.open_generation);
                        if current_open == Some(open) {
                            request.convolution = Some(convolution);
                            request.playing_config = Some(cfg.clone());
                            let config = h
                                .status
                                .config_generation
                                .fetch_add(1, Ordering::AcqRel)
                                .wrapping_add(1);
                            offered = Some(config);
                        }
                    }
                    if let Some(config) = offered {
                        h.reset_panic_recovery(worker.as_ref());
                        h.swaps.offer(chain, PlaybackIdentity { open, config });
                    }
                }
                Err(e) => {
                    log::warn!("follower {device}: chain not rebuilt for rate plan: {e}");
                    if matches!(e, ChainBuildError::Landing(_)) {
                        h.controls.request_reopen();
                    }
                }
            }
        }
    }
}

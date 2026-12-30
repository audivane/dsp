//! The engine bypass resampler's designs: requests, the resample-only chain,
//! and the notes back to the driver.

use super::*;

/// Whether a bypass chain is priced at the period it plays on before it is
/// published, and refused over the real-time budget. Windows has no system
/// resampler behind the engine's, so an over-budget conversion could only
/// underrun: its pair is held back like one that cannot be built. Linux
/// keeps its policy: the engine plays every chain it builds, and PipeWire
/// converts the pairs it cannot build.
const BYPASS_PRICED: bool = cfg!(windows);

/// What plays while the bypass resampler's design for a pair runs.
fn bypass_meanwhile() -> &'static str {
    if cfg!(windows) {
        "playback starts when it is ready"
    } else {
        "PipeWire converts meanwhile"
    }
}

/// Why the engine bypass resampler cannot play `input -> output` (`e`: it
/// failed to build, or was refused at this period), and what plays instead.
fn bypass_miss_message(input: u32, output: u32, e: &str) -> String {
    if cfg!(windows) {
        format!(
            "the engine cannot run its {input} Hz to {output} Hz resampler ({e}), so Direct and \
             DSP off cannot play {input} Hz on this DAC. Play through DSP, or use a rate the DAC \
             supports natively"
        )
    } else {
        format!(
            "the engine could not build its {input} Hz to {output} Hz resampler ({e}); PipeWire converts instead"
        )
    }
}

/// `chain`, the bypass chain for `key`, priced at the period this landing
/// plays it on ([`BYPASS_PRICED`]); `Err`: why it cannot play there. A
/// designer spare is built without a period, so every publication prices
/// it, whichever period the open negotiated.
pub(super) fn priced_bypass(
    cfg: &EngineConfig,
    key: &bypass_design::DesignKey,
    mut chain: ActiveChain,
    period_out: Option<u32>,
) -> Result<ActiveChain, String> {
    if BYPASS_PRICED {
        chain_build::price_resample_chain(&mut chain, cfg, key.input, key.ratio, period_out)?;
    }
    Ok(chain)
}

/// Report a pair the engine bypass resampler cannot play. On Windows the
/// pair has no fallback and no bypass landing opens to show the bypass
/// status with, so the reason is the chain error too (cleared by the next
/// chain published).
fn report_bypass_miss(msg: String, mirror: &SharedMirror) {
    log::warn!("{msg}");
    if cfg!(windows) {
        mirror.set_chain_error(msg.clone());
    }
    mirror.set_bypass_failure(Some(msg));
}

impl BuilderState {
    /// A negotiation for Direct or DSP off away from x1: build the engine
    /// bypass resampler's chain, priced at the negotiated period, and gate
    /// the resume on it. When it cannot play, say so: the driver drops the
    /// pair from the bypass mask and reopens without it
    /// ([`NegotiatedChain::bypass_unbuildable`]), so this never plays
    /// silence. On Linux PipeWire converts then; on Windows the open
    /// reports the rate unplayable.
    pub(crate) fn negotiated_resample_only(
        &mut self,
        cfg: &EngineConfig,
        graph_rate: u32,
        ratio: RateRatio,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) -> NegotiatedChain {
        let generation = self.publication.config_generation();
        let key = bypass_design::DesignKey {
            output: crate::control::config::bypass_output(cfg.chain.output),
            quantum: cfg.quantum,
            input: graph_rate,
            ratio,
        };
        let out = key.output_rate();
        // The design runs off this lock: until it is done the driver holds
        // the pair back (PipeWire converts on Linux), and comes back when
        // told (`BypassNotifier::designed`).
        let ready = match self.designer.status_now(&key) {
            bypass_design::Design::Ready => self.designer.take(&key),
            _ => None,
        };
        let built = match (self.designer.peek(&key), ready) {
            (bypass_design::Design::Ready, Some(chain)) => {
                // Priced here, at this open's period: the refusal is for
                // this landing only, never cached as a failed design.
                let period_out = self.landing.period_for(graph_rate, ratio);
                priced_bypass(cfg, &key, chain, period_out)
            }
            (bypass_design::Design::Failed(e), _) => Err(e),
            _ => {
                let meanwhile = bypass_meanwhile();
                log::info!(
                    "engine: designing the {graph_rate} Hz to {out} Hz resampler; {meanwhile}"
                );
                mirror.set_bypass_designing(Some(format!(
                    "the engine is still building its {graph_rate} Hz to {out} Hz resampler; {meanwhile}"
                )));
                // The driver waits for this design (in this epoch).
                let epoch = self.design_epoch;
                if !self
                    .design_requests
                    .iter()
                    .any(|(k, e)| *k == key && *e == epoch)
                {
                    self.design_requests.push((key.clone(), epoch));
                }
                self.designing = Some(key);
                return NegotiatedChain {
                    bypass_pending: true,
                    bypass_epoch: epoch,
                    generation,
                    ..NegotiatedChain::default()
                };
            }
        };
        self.designing = None;
        mirror.set_bypass_designing(None);
        match built {
            Ok(chain) => {
                mirror.clear_chain_error();
                mirror.set_bypass_failure(None);
                let has_effect = dsp_has_effect(cfg, self.software_db);
                let ab_gains = self.ab_gains;
                let swap_seq = self.publish_built(
                    cfg, chain, ratio, ab_gains, has_effect, false, generation, mirror, waker,
                );
                NegotiatedChain {
                    required_chain_seq: Some(swap_seq),
                    generation,
                    ..NegotiatedChain::default()
                }
            }
            Err(e) => {
                // No design request is queued: nothing tells the driver to
                // offer the pair again before an edit moves the design epoch.
                let msg = bypass_miss_message(graph_rate, out, &e);
                let error = cfg!(windows).then(|| msg.clone());
                report_bypass_miss(msg, mirror);
                NegotiatedChain {
                    error,
                    bypass_unbuildable: true,
                    bypass_pending: false,
                    bypass_epoch: self.design_epoch,
                    generation,
                    ..NegotiatedChain::default()
                }
            }
        }
    }

    /// Queue the designs of the pairs this device converts with the
    /// engine bypass resampler (the configured rates it lacks, to where
    /// they land), so a stream at one of them finds its design ready.
    pub(crate) fn prewarm_bypass_designs(&self, cfg: &EngineConfig) {
        let Some(key) = self.landing.key else {
            return;
        };
        let desired = to_driver_config(cfg).desired_dsp(0);
        if !desired.bypass.engine {
            return;
        }
        for &g in &cfg.rate.allowed_rates {
            if let Some(out) = desired.bypass_landing(g, key.rates) {
                let _ = self.designer.status(&bypass_design::DesignKey {
                    output: crate::control::config::bypass_output(cfg.chain.output),
                    quantum: cfg.quantum,
                    input: g,
                    ratio: RateRatio::from_rates(g, out),
                });
            }
        }
    }

    /// A design an edit waited for is done ([`Self::pending_resample`]):
    /// price and swap in the resample-only chain when nothing moved on
    /// meanwhile (the same config, graph rate and ratio); tell the driver
    /// when it cannot play (it holds the pair back). Called by the
    /// designer's callback.
    pub(crate) fn commit_designed(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        if let Some(k) = &self.designing
            && self.designer.peek(k) != bypass_design::Design::Pending
        {
            self.designing = None;
            mirror.set_bypass_designing(None);
        }
        let Some(p) = self.pending_resample.clone() else {
            return;
        };
        let current = p.generation == self.publication.config_generation()
            && p.negotiation == self.negotiation_seq
            && p.key.input == self.landing.graph_rate
            && p.key.ratio == self.landing.ratio;
        if !current {
            self.pending_resample = None;
            self.end_bypass_hold(waker);
            return;
        }
        match self.designer.peek(&p.key) {
            bypass_design::Design::Pending => {}
            bypass_design::Design::Failed(e) => {
                self.pending_resample = None;
                self.bypass_failed(&p.key, &e, mirror);
                self.end_bypass_hold(waker);
            }
            bypass_design::Design::Ready => {
                // Still building its chain (one was handed over before):
                // the next report brings it.
                let Some(chain) = self.designer.take(&p.key) else {
                    return;
                };
                self.pending_resample = None;
                let cfg = cap_dither_bits(&self.cfg, self.out_format);
                // The open this edit plays on may have a period the spare
                // was never priced for.
                let period_out = self.landing.period_for(p.key.input, p.key.ratio);
                let chain = match priced_bypass(&cfg, &p.key, chain, period_out) {
                    Ok(chain) => chain,
                    Err(e) => {
                        self.bypass_failed(&p.key, &e, mirror);
                        self.end_bypass_hold(waker);
                        return;
                    }
                };
                mirror.clear_chain_error();
                mirror.set_bypass_failure(None);
                let has_effect = dsp_has_effect(&cfg, self.software_db);
                let ab_gains = self.ab_gains;
                let generation = self.publication.config_generation();
                let _ = self.publish_built(
                    &cfg,
                    chain,
                    p.key.ratio,
                    ab_gains,
                    has_effect,
                    true,
                    generation,
                    mirror,
                    waker,
                );
            }
        }
    }

    /// A design finished (the designer's callback): tell the driver when it
    /// waits for this one, asked for under the current device and output
    /// (a design from before such an edit says nothing of the pairs now),
    /// then serve what an edit waited for.
    pub(crate) fn designed(
        &mut self,
        key: &bypass_design::DesignKey,
        ok: bool,
        mirror: &SharedMirror,
        waker: Option<&DriverWaker>,
    ) {
        let epoch = self.design_epoch;
        let wanted = self
            .design_requests
            .iter()
            .any(|(k, e)| k == key && *e == epoch);
        self.design_requests
            .retain(|(k, e)| *e == epoch && k != key);
        if wanted && let Some(n) = &self.bypass_notify {
            n(audivane_io_core::lifecycle::BypassNote::Designed {
                input: key.input,
                output: key.output_rate(),
                ok,
            });
        }
        self.commit_designed(mirror, waker);
    }

    /// End a DSP toggle's hold on the outgoing chain (its incoming chain
    /// is not coming): silence until the reopen, as for a toggle with no
    /// chain on its way.
    pub(crate) fn end_bypass_hold(&mut self, waker: Option<&DriverWaker>) {
        let dsp_enabled = self.cfg.dsp_enabled;
        if self
            .push_cmd(RtDspCmd::SetDspEnabled(dsp_enabled), None)
            .is_ok()
            && let Some(w) = waker
        {
            w.wake_rt();
        }
    }

    /// The resample-only chain for `key` cannot play (it cannot be built,
    /// or is over the budget at this period): say so, and let the driver
    /// hold the pair back (PipeWire converts on Linux).
    pub(crate) fn bypass_failed(
        &self,
        key: &bypass_design::DesignKey,
        e: &str,
        mirror: &SharedMirror,
    ) {
        report_bypass_miss(bypass_miss_message(key.input, key.output_rate(), e), mirror);
        if let Some(n) = &self.bypass_notify {
            n(audivane_io_core::lifecycle::BypassNote::Designed {
                input: key.input,
                output: key.output_rate(),
                ok: false,
            });
        }
    }
}

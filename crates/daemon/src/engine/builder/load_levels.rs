//! Each Harmonics side's output calibration for the load in use
//! ([`super::super::load_cal`]): a live gain at the end of the side's
//! Harmonics path. A chain is built with each side's value and the key of
//! what it was measured for (its own known value, or 0 dB while pending);
//! a later landing goes to the processor keyed
//! ([`RtDspCmd::LoadCalibration`]), so only a chain built for it takes it.
//! No rebuild.

use super::*;
use crate::engine::load_cal::SideCal;
use audivane_dsp_core::harmonics_volume::LoadCalibration;

/// Give ordinary background renders time to finish without letting a busy
/// worker or an unusually expensive render hold an edit indefinitely.
const LOAD_HOLD_LIMIT: Duration = Duration::from_secs(5);

fn pending_keys(cals: [Option<SideCal>; 2]) -> [Option<u64>; 2] {
    cals.map(|c| c.filter(|c| c.pending).map(|c| c.info.key))
}

impl BuilderState {
    /// Each side's calibration (key, gain dB; key 0: none) for a chain
    /// built from `cfg` at `rate` and `ratio`, asking for what is not
    /// measured yet. The caller sets it on the chain it builds
    /// ([`ActiveChain::set_load_calibration`]).
    pub(crate) fn load_calibration_for(
        &mut self,
        cfg: &EngineConfig,
        rate: u32,
        ratio: RateRatio,
    ) -> [LoadCalibration; 2] {
        let Some(out) = ratio.output_rate(rate) else {
            return [LoadCalibration::default(); 2];
        };
        let cals = self.load_cal.calibrations(cfg, out);
        self.load_requested = cals;
        for (k, c) in cals.iter().enumerate() {
            // The chain carries a known value itself: nothing to send.
            if let Some(c) = c.filter(|c| !c.pending) {
                self.load_sent[k] = (c.info.key, c.info.required_db);
            }
        }
        cals.map(|c| c.map_or_else(LoadCalibration::default, |c| c.info))
    }

    /// Prepare a validated edit's calibration. An uncached path can wait if
    /// there is a calibrated path already playing at this landing. Edits
    /// to the same waiting load inherit its deadline.
    pub(super) fn prepare_load_edit(
        &mut self,
        chain: &mut ActiveChain,
        cfg: &EngineConfig,
        rate: u32,
        ratio: RateRatio,
        can_hold: bool,
    ) -> Option<Instant> {
        let previous = self.load_requested;
        let prior = self.pending_publication.as_ref();
        let prior_wait = prior.and_then(|p| p.wait_load);
        let cal = self.load_calibration_for(cfg, rate, ratio);
        chain.set_load_calibration(cal);
        let pending = pending_keys(self.load_requested);
        if !can_hold || chain.is_resample() {
            return None;
        }
        if pending == [None; 2] {
            None
        } else if pending == pending_keys(previous) {
            prior_wait
        } else {
            (prior_wait.is_some() || previous.iter().flatten().any(|c| !c.pending))
                .then(|| Instant::now() + LOAD_HOLD_LIMIT)
        }
    }

    /// The analytic estimate precedes calibration. Report the offset the
    /// pair applies between the two calibrated paths.
    pub(crate) fn shown_ab_gains(&self, gains: Option<AbGains>) -> Option<AbGains> {
        self.shown_ab_gains_for(&self.cfg, gains)
    }

    /// [`Self::shown_ab_gains`] under `cfg`'s level match.
    pub(crate) fn shown_ab_gains_for(
        &self,
        cfg: &EngineConfig,
        gains: Option<AbGains>,
    ) -> Option<AbGains> {
        let ab = cfg.ab.as_ref()?;
        let gains = gains?;
        Some(match ab.level {
            audivane_protocol::ipc::LevelMatch::Analytic { .. } => {
                let [a, b] = self
                    .load_requested
                    .map(|c| c.map_or(0.0, |c| c.info.target_db()));
                gains.with_offset(gains.offset_db + a - b, ab.headroom)
            }
            _ => gains,
        })
    }

    /// A load calibration landed ([`super::super::load_cal`]): a side whose
    /// value is now known sends it keyed, and the chains built for it ramp
    /// to it (a rise over the slow rise).
    pub(crate) fn load_calibrated(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        let Some(out) = self.last_dsp_ratio.output_rate(self.last_rate) else {
            return;
        };
        let cfg = self.cfg.clone();
        let cals = self.load_cal.calibrations(&cfg, out);
        self.load_requested = cals;
        if let Some(p) = &mut self.pending_publication
            && p.wait_load.is_some()
        {
            for c in cals.iter().flatten().filter(|c| !c.pending) {
                p.swap
                    .chain
                    .land_load_calibration(c.info.key, c.info.required_db);
            }
            if cals.iter().flatten().all(|c| !c.pending) {
                p.wait_load = None;
                self.flush_pending_swap(mirror, waker);
            }
        }
        for (k, c) in cals.into_iter().enumerate() {
            let Some(c) = c.filter(|c| !c.pending) else {
                continue;
            };
            if self.load_sent[k] == (c.info.key, c.info.required_db) {
                continue;
            }
            match self.push_cmd(
                RtDspCmd::LoadCalibration {
                    key: c.info.key,
                    required_db: c.info.required_db,
                },
                None,
            ) {
                Ok(()) => self.load_sent[k] = (c.info.key, c.info.required_db),
                Err(e) => log::warn!("load calibration: {}", e.message),
            }
        }
        if mirror
            .load_calibration_held_generation
            .load(Ordering::Acquire)
            == 0
        {
            mirror.set_ab(
                cfg.ab.is_some(),
                self.ab_side,
                self.shown_ab_gains(self.ab_gains),
            );
        }
    }
}

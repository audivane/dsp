//! Local Speaker Lab profiles. Decode and plan filters on the control or
//! builder thread. Only the finished stage crosses the swap queue.
use audivane_protocol::{ChainConfig, SpeakerConfig, ipc::EngineConfig};

pub(crate) fn gain_edit(old: &SpeakerConfig, next: &SpeakerConfig) -> bool {
    old.enabled
        && old.path == next.path
        && (old.drive_db != next.drive_db
            || old.trim_db != next.trim_db
            || old.woofer_db != next.woofer_db
            || old.tweeter_db != next.tweeter_db)
}

pub(crate) fn active(chain: &ChainConfig) -> bool {
    chain.speaker.as_ref().is_some_and(|s| s.enabled)
}

pub(crate) fn validate_chain(chain: &ChainConfig) -> Result<(), String> {
    let Some(speaker) = &chain.speaker else {
        return Ok(());
    };
    if cfg!(target_family = "wasm") {
        return Err("Speaker Lab profiles require the desktop engine".into());
    }
    speaker.validate()?;
    if speaker.enabled {
        if chain.crossfeed.as_ref().is_some_and(|c| c.wants_binaural()) {
            return Err("Disable binaural crossfeed before using Speaker Lab".into());
        }
        if speaker.compensated && chain.convolution.iter().any(|c| c.enabled && c.calibration) {
            return Err(DOUBLE_CALIBRATION.into());
        }
    }
    Ok(())
}

const DOUBLE_CALIBRATION: &str = "This Speaker Lab profile already includes destination correction. Disable Roomcal calibration first.";

pub(crate) fn any_active(cfg: &EngineConfig) -> bool {
    active(&cfg.chain) || cfg.ab.as_ref().is_some_and(|ab| active(&ab.chain_b))
}

pub(crate) fn validate_route(cfg: &EngineConfig) -> Result<(), String> {
    if !any_active(cfg) {
        return Ok(());
    }
    if cfg.rate.default_rate != 48_000
        || (cfg.rate.follow_source && cfg.rate.allowed_rates.iter().any(|&r| r != 48_000))
    {
        return Err("Speaker Lab needs a fixed 48 kHz graph. Set the default rate to 48000 Hz and turn off Follow source.".into());
    }
    if !cfg.outputs.playing().is_empty() {
        return Err("Speaker Lab requires a single output without followers".into());
    }
    let compensated = |chain: &ChainConfig| {
        chain
            .speaker
            .as_ref()
            .is_some_and(|s| s.enabled && s.compensated)
    };
    let cal_a = cfg.calibration.as_ref().is_some_and(|c| c.enabled);
    if compensated(&cfg.chain) && cal_a {
        return Err(DOUBLE_CALIBRATION.into());
    }
    if let Some(ab) = &cfg.ab
        && compensated(&ab.chain_b)
        && ab
            .calibration_b
            .as_ref()
            .map_or(cal_a, |b| b.master.as_ref().is_some_and(|m| m.enabled))
    {
        return Err(DOUBLE_CALIBRATION.into());
    }
    Ok(())
}

#[cfg(target_family = "wasm")]
pub(crate) fn resolve(_: &mut SpeakerConfig) -> Result<(), String> {
    Err("Speaker Lab profiles require the desktop engine".into())
}

#[cfg(not(target_family = "wasm"))]
pub(crate) use native::{Prepared, resolve};

#[cfg(not(target_family = "wasm"))]
mod native {
    use super::*;
    use crate::api::EngineError;
    use crate::engine::ir::{IrCache, ProfileFile};
    use audivane_dsp_core::coupled_fit::{CoupledFit, MAX_PROFILE_BYTES};
    use audivane_protocol::ipc::{AbSide, RpcError};
    use std::{io::Read, path::Path};

    fn load(path: &Path) -> Result<CoupledFit, String> {
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            return Err("Select a Speaker Lab .json profile".into());
        }
        let io_error = |e| format!("Cannot read Speaker Lab profile {}: {e}", path.display());
        let file = crate::control::uploads::regular_file(path).map_err(io_error)?;
        let meta = file.metadata().map_err(io_error)?;
        if meta.len() > MAX_PROFILE_BYTES as u64 {
            return Err(format!(
                "Speaker Lab needs a regular file of at most {MAX_PROFILE_BYTES} bytes"
            ));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_PROFILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(io_error)?;
        let fit = CoupledFit::from_json(&bytes)
            .map_err(|e| format!("Invalid Speaker Lab profile: {e}"))?;
        fit.validate_live()?;
        Ok(fit)
    }

    pub(crate) fn resolve(s: &mut SpeakerConfig) -> Result<(), String> {
        s.validate()?;
        let mut fit = load(Path::new(&s.path))?;
        fit.set_driver_gains(s.woofer_db, s.tweeter_db)?;
        s.compensated = fit.has_destination();
        Ok(())
    }

    /// One use only. Never share a running filter's mutable history.
    pub(crate) struct Prepared {
        source: ProfileFile,
        fit: CoupledFit,
    }

    impl Prepared {
        pub(in crate::engine) fn single_driver(&self) -> bool {
            self.fit.single_driver()
        }
    }

    impl std::fmt::Debug for Prepared {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.source.fmt(f)
        }
    }

    impl IrCache {
        /// Also run at startup and on deferred edits that may not build a
        /// chain yet. A replacement at the same path must pass the same check.
        pub(in crate::engine) fn prepare_speakers(
            &mut self,
            cfg: &EngineConfig,
        ) -> Result<(), EngineError> {
            self.prepare_speaker(AbSide::A, Some(&cfg.chain))?;
            self.prepare_speaker(AbSide::B, cfg.ab.as_ref().map(|ab| &ab.chain_b))
        }

        fn prepare_speaker(
            &mut self,
            side: AbSide,
            chain: Option<&ChainConfig>,
        ) -> Result<(), EngineError> {
            let slot = &mut self.speakers[crate::engine::side_to_u8(side) as usize];
            let Some(s) = chain.and_then(|c| c.speaker.as_ref()).filter(|s| s.enabled) else {
                *slot = None;
                return Ok(());
            };
            let path = Path::new(&s.path);
            if slot.as_ref().is_none_or(|p| !p.source.current(path)) {
                *slot = None;
                let source = ProfileFile::at(path);
                let fit = load(path).map_err(|reason| {
                    self.failed_profile = Some(ProfileFile::at(path));
                    EngineError::new(RpcError::INVALID_PARAMS, reason)
                })?;
                *slot = Some(Box::new(Prepared { source, fit }));
            }
            let prepared = slot.as_mut().expect("speaker prepared above");
            prepared
                .fit
                .set_driver_gains(s.woofer_db, s.tweeter_db)
                .map_err(|reason| EngineError::new(RpcError::INVALID_PARAMS, reason))?;
            if prepared.fit.has_destination() != s.compensated {
                self.failed_profile = Some(ProfileFile::at(path));
                return Err(EngineError::new(
                    RpcError::INVALID_PARAMS,
                    "Speaker Lab destination correction differs from the saved setting. Select the profile again.",
                ));
            }
            Ok(())
        }

        pub(in crate::engine) fn take_speaker(
            &mut self,
            side: AbSide,
            chain: &ChainConfig,
        ) -> Result<Option<CoupledFit>, EngineError> {
            self.prepare_speaker(side, Some(chain))?;
            Ok(self.speakers[crate::engine::side_to_u8(side) as usize]
                .take()
                .map(|p| p.fit))
        }
    }
}

//! Live varispeed control and its status.

use super::helpers::*;
use super::*;

impl Service {
    /// Live varispeed control without rebuilding the DSP chain. Omitted
    /// fields keep their current configured value; even an empty `{}` follows
    /// the full request path (re-sending to the engine and ending any active
    /// varispeed overload fallback step). Persisted through the deferred-write
    /// path (like volume).
    pub(super) fn set_varispeed(
        &self,
        enabled: Option<bool>,
        speed: Option<f64>,
        ramp_ms: Option<f64>,
        keep_pitch: Option<bool>,
    ) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let mut next = self.config();
        next.varispeed = VarispeedConfig {
            enabled: enabled.unwrap_or(next.varispeed.enabled),
            speed: speed.unwrap_or(next.varispeed.speed),
            ramp_ms: ramp_ms.unwrap_or(next.varispeed.ramp_ms),
            keep_pitch: keep_pitch.unwrap_or(next.varispeed.keep_pitch),
        };
        config::validate_varispeed(&next.varispeed).map_err(invalid_params)?;
        config::validate_varispeed_budget(&next).map_err(invalid_params)?;
        config::validate_outputs(&next).map_err(invalid_params)?;
        self.engine
            .set_varispeed(next.varispeed)
            .map_err(engine_error)?;
        {
            let mut guard = self.lock_config();
            guard.varispeed = next.varispeed;
        }
        // A new varispeed request ends any active varispeed overload step
        // and releases its hold at once (chain fallback steps stay in place).
        if self.lock_overload().end_varispeed_fallback() {
            log::info!("overload fallback ended: a new varispeed setting replaces it");
            self.overload_gen.fetch_add(1, Ordering::Relaxed);
        }
        self.sync_varispeed_hold();
        self.note_config_change();
        self.persist(&next)?;
        to_value(&self.varispeed_status(&next))
    }

    pub(super) fn varispeed_status(&self, cfg: &EngineConfig) -> VarispeedStatus {
        self.engine
            .snapshot()
            .varispeed
            .unwrap_or_else(|| VarispeedStatus::from_config(&cfg.varispeed))
    }
}

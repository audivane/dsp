//! Browser output lead mode selection.

#[cfg(target_os = "wasi")]
use super::helpers::engine_error;
use super::*;

impl Service {
    /// Set the browser output lead mode and reopen the ring at the new
    /// depth. Only the wasm output driver supports it; desktop daemons
    /// refuse it.
    pub(super) fn set_lead_mode(
        &self,
        mode: audivane_protocol::ipc::LeadMode,
    ) -> Result<Value, RpcError> {
        #[cfg(target_os = "wasi")]
        {
            let _mutation = self.lock_mutation();
            self.engine.set_lead_mode(mode).map_err(engine_error)?;
            Ok(Value::Null)
        }
        #[cfg(not(target_os = "wasi"))]
        {
            let _ = mode;
            Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "output lead modes need the browser audio output".into(),
            })
        }
    }
}

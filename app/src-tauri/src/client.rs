//! Local-socket client for the daemon's control plane (see
//! docs/control-plane.md): newline-delimited JSON, requests carry an `id`,
//! responses echo it.
//!
//! - [`DaemonClient`]: a shared request connection and dedicated build and
//!   analysis connections. Calls are pipelined by id, and connections
//!   re-open lazily after the daemon goes away.
//! - [`Subscription`]: a separate connection that sends `subscribe` and
//!   forwards events. It reconnects with backoff and falls back to the older
//!   topic set when the daemon does not know `config`/`presets` yet.

use audivane_protocol::ipc::RpcError;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod rpc;
mod subscription;

pub use rpc::{
    ANALYSIS_CALL_TIMEOUT, BUILD_CALL_TIMEOUT, BuildLane, DaemonClient, SLOW_CALL_TIMEOUT,
    is_analysis_method, timeout_for,
};
pub use subscription::{ALL_TOPICS, BASE_TOPICS, Sink, SubMsg, Subscription};

pub type PathFn = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// Default reply timeout. `self_test` plays a signal and gets longer.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Error returned to the webview: the daemon's `RpcError` or a client-side one.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct CallError {
    pub code: i32,
    pub message: String,
}

impl CallError {
    /// No connection to the daemon.
    pub const DISCONNECTED: i32 = -1;
    /// No reply in time.
    pub const TIMEOUT: i32 = -2;
    /// Superseded by a newer in-flight analysis request.
    pub const SUPERSEDED: i32 = -3;
    /// Same as the daemon's INVALID_REQUEST.
    pub const INVALID_REQUEST: i32 = RpcError::INVALID_REQUEST;

    fn disconnected(message: impl Into<String>) -> Self {
        Self {
            code: Self::DISCONNECTED,
            message: message.into(),
        }
    }

    fn superseded() -> Self {
        Self {
            code: Self::SUPERSEDED,
            message: "Superseded by a newer measurement.".into(),
        }
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for CallError {}

type Reply = Result<Value, CallError>;

fn connect_error(path: &Path, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            format!("No engine is listening on {}.", path.display())
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("No permission to open {}.", path.display())
        }
        _ => format!("Cannot connect to {}: {e}.", path.display()),
    }
}

// Older daemons can omit the outcome or fields within an error.
fn outcome(v: &Value) -> Reply {
    if let Some(ok) = v.get("ok") {
        return Ok(ok.clone());
    }
    if let Some(err) = v.get("error") {
        let code = err
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok())
            .unwrap_or(RpcError::INTERNAL);
        // The daemon dropped a queued slow call for a newer one of the same
        // method: one superseded code for the webview, client- or daemon-side.
        if code == RpcError::SUPERSEDED {
            return Err(CallError::superseded());
        }
        return Err(CallError {
            code,
            message: err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
        });
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests;

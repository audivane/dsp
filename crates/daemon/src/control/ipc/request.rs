//! Decode and dispatch requests and serialize their replies.

use super::ServerInner;
use crate::control::service::Dispatch;
use audivane_protocol::ipc::{Call, Outcome, Response, RpcError, Topic};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Whether `method` names a call this daemon understands. Used to tell an
/// unknown method (`INVALID_REQUEST`) from bad parameters (`INVALID_PARAMS`).
/// Derived from `Call` itself (an unknown tag is the only "unknown variant"
/// error a params-free probe can give), so a new call can never be missed.
fn is_known_method(method: &str) -> bool {
    match serde_json::from_value::<Call>(serde_json::json!({ "method": method })) {
        Ok(_) => true,
        Err(err) => !err.to_string().starts_with("unknown variant"),
    }
}

/// What to do after sending the reply for a request.
pub(super) enum After {
    None,
    /// Send the current state of these topics to the new subscriber.
    Subscribe(Vec<Topic>),
    /// Stop the daemon (after the reply has been queued).
    Shutdown,
}

/// Parse one request line into its id and call, or the serialized error
/// reply for a line that is not a valid request.
pub(super) fn parse_request(line: &[u8]) -> Result<(u64, Call), Vec<u8>> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Err(error_response(
            0,
            RpcError::PARSE,
            "request is not valid UTF-8",
        ));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(error_response(0, RpcError::PARSE, "empty request line"));
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| error_response(0, RpcError::PARSE, format!("malformed JSON: {err}")))?;
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        return Err(error_response(
            0,
            RpcError::INVALID_REQUEST,
            "missing or invalid `id`",
        ));
    };
    let Some(method) = value
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return Err(error_response(
            id,
            RpcError::INVALID_REQUEST,
            "missing `method`",
        ));
    };
    if !is_known_method(&method) {
        return Err(error_response(
            id,
            RpcError::INVALID_REQUEST,
            format!("unknown method {method:?}"),
        ));
    }
    let call: Call = serde_json::from_value(value).map_err(|err| {
        error_response(
            id,
            RpcError::INVALID_PARAMS,
            format!("bad params for {method:?}: {err}"),
        )
    })?;
    Ok((id, call))
}

/// Dispatch one parsed call. Returns the serialized reply plus the
/// follow-up action.
pub(super) fn handle_call(
    inner: &ServerInner,
    conn_id: u64,
    id: u64,
    call: Call,
) -> (Vec<u8>, After) {
    reply(inner, conn_id, id, inner.service.dispatch(call))
}

/// [`handle_call`] for a call a newer one may cancel by setting `cancel`.
pub(super) fn handle_cancellable_call(
    inner: &ServerInner,
    conn_id: u64,
    id: u64,
    call: Call,
    cancel: &Arc<AtomicBool>,
) -> (Vec<u8>, After) {
    reply(
        inner,
        conn_id,
        id,
        inner.service.dispatch_cancellable(call, cancel),
    )
}

fn reply(
    inner: &ServerInner,
    conn_id: u64,
    id: u64,
    dispatched: Result<Dispatch, RpcError>,
) -> (Vec<u8>, After) {
    match dispatched {
        Ok(Dispatch::Value(value)) => (ok_response(id, value), After::None),
        Ok(Dispatch::Subscribe(topics)) => {
            inner.connections.subscribe(conn_id, topics.clone());
            (ok_response(id, Value::Null), After::Subscribe(topics))
        }
        Ok(Dispatch::Shutdown) => (ok_response(id, Value::Null), After::Shutdown),
        Err(err) => (error_response(id, err.code, err.message), After::None),
    }
}

fn ok_response(id: u64, value: Value) -> Vec<u8> {
    let response = Response {
        id,
        result: Outcome::Ok(value),
    };
    line_bytes(&response)
}

pub(super) fn error_response(id: u64, code: i32, message: impl Into<String>) -> Vec<u8> {
    let response = Response {
        id,
        result: Outcome::Error(RpcError {
            code,
            message: message.into(),
        }),
    };
    line_bytes(&response)
}

fn line_bytes<T: serde::Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    bytes.push(b'\n');
    bytes
}

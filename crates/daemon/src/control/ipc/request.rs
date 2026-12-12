//! Decode and dispatch requests and serialize their replies.

use super::ServerInner;
use crate::control::service::Dispatch;
use audivane_protocol::ipc::{Call, Outcome, Response, RpcError, Topic};
use serde_json::Value;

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
    match inner.service.dispatch(call) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_call_variant_is_a_known_method() {
        // One representative JSON line per call; all must parse and be known.
        let lines = [
            r#"{"id":1,"method":"status"}"#,
            r#"{"id":1,"method":"get_config"}"#,
            r#"{"id":1,"method":"set_config","params":{"device":"hw:0,0"}}"#,
            r#"{"id":1,"method":"set_dc_block","params":null}"#,
            r#"{"id":1,"method":"set_crossfeed","params":null}"#,
            r#"{"id":1,"method":"set_eq","params":null}"#,
            r#"{"id":1,"method":"set_convolution","params":null}"#,
            r#"{"id":1,"method":"set_upsampler","params":{}}"#,
            r#"{"id":1,"method":"set_pitch","params":{"enabled":true,"cents":100.0,"quality":"high"}}"#,
            r#"{"id":1,"method":"set_harmonics","params":null}"#,
            r#"{"id":1,"method":"set_limiter","params":{"mode":"limit"}}"#,
            r#"{"id":1,"method":"set_dsp_enabled","params":{"enabled":true}}"#,
            r#"{"id":1,"method":"set_output","params":{"bits":24}}"#,
            r#"{"id":1,"method":"set_formats","params":["s32"]}"#,
            r#"{"id":1,"method":"set_rate","params":{}}"#,
            r#"{"id":1,"method":"set_device","params":{"device":"hw:0,0"}}"#,
            r#"{"id":1,"method":"set_ab","params":null}"#,
            r#"{"id":1,"method":"ab_select","params":{"side":"b","crossfade_ms":10.0}}"#,
            r#"{"id":1,"method":"set_volume","params":{"volume_db":-12.0,"balance_db":0.0,"muted":false}}"#,
            r#"{"id":1,"method":"set_volume_guarded","params":{"volume_db":-12.0,"balance_db":0.0,"muted":false,"if_instance":"a","if_revision":1}}"#,
            r#"{"id":1,"method":"list_streams"}"#,
            r#"{"id":1,"method":"list_presets"}"#,
            r#"{"id":1,"method":"get_preset","params":{"name":"X"}}"#,
            r#"{"id":1,"method":"save_preset","params":{"name":"X","overwrite":false}}"#,
            r#"{"id":1,"method":"load_preset","params":{"name":"X"}}"#,
            r#"{"id":1,"method":"delete_preset","params":{"name":"X"}}"#,
            r#"{"id":1,"method":"rename_preset","params":{"from":"X","to":"Y"}}"#,
            r#"{"id":1,"method":"import_apo","params":{"name":"X","text":"Preamp: -1 dB\\n"}}"#,
            r#"{"id":1,"method":"list_devices"}"#,
            r#"{"id":1,"method":"route","params":{"target":{"node":4},"sink":"dsp"}}"#,
            r#"{"id":1,"method":"set_routing_mode","params":{"mode":"system"}}"#,
            r#"{"id":1,"method":"now_playing"}"#,
            r#"{"id":1,"method":"self_test"}"#,
            r#"{"id":1,"method":"upsampler_response","params":{}}"#,
            r#"{"id":1,"method":"meters"}"#,
            r#"{"id":1,"method":"release_device"}"#,
            r#"{"id":1,"method":"acquire_device"}"#,
            r#"{"id":1,"method":"subscribe","params":{"topics":["meters"]}}"#,
            r#"{"id":1,"method":"shutdown"}"#,
        ];
        for line in lines {
            let value: Value = serde_json::from_str(line).unwrap();
            let method = value["method"].as_str().unwrap();
            assert!(is_known_method(method), "{method} is not a known method");
            serde_json::from_value::<Call>(value).unwrap_or_else(|err| {
                panic!("{line} does not parse as a Call: {err}");
            });
        }
        assert!(!is_known_method("set_nothing"));
        assert!(!is_known_method(""));
    }
}

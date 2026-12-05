//! Reply and error helpers shared by the service modules.

use super::*;

impl Service {
    /// A mutation's reply: `null`, or `{"notes": [..]}` with the
    /// convolution guards' warnings of the config it applied.
    pub(super) fn conv_notes_reply(&self) -> Result<Value, RpcError> {
        let notes: Vec<Value> = self
            .engine
            .conv_warnings()
            .into_iter()
            .map(|w| Value::String(w.message))
            .collect();
        if notes.is_empty() {
            return Ok(Value::Null);
        }
        let mut object = serde_json::Map::new();
        object.insert("notes".into(), Value::Array(notes));
        Ok(Value::Object(object))
    }
}

pub(super) fn with_notes(mut value: Value, notes: Vec<String>) -> Result<Value, RpcError> {
    if !notes.is_empty()
        && let Some(object) = value.as_object_mut()
    {
        object.insert(
            "notes".into(),
            Value::Array(notes.into_iter().map(Value::String).collect()),
        );
    }
    Ok(value)
}

pub(super) fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|err| RpcError {
        code: RpcError::INTERNAL,
        message: format!("cannot serialize reply: {err}"),
    })
}

pub(super) fn invalid_params(message: impl Into<String>) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

pub(super) fn engine_error(err: EngineError) -> RpcError {
    RpcError {
        code: err.code,
        message: err.message,
    }
}

pub(super) fn preset_error(err: PresetError) -> RpcError {
    match err {
        PresetError::NotFound(name) => RpcError {
            code: RpcError::INVALID_PARAMS,
            message: format!("no preset named {name:?} (see `avdsp ctl preset list`)"),
        },
        PresetError::Exists(name) => RpcError {
            code: RpcError::BAD_STATE,
            message: format!(
                "a preset named {name:?} already exists; pass overwrite to replace it"
            ),
        },
        PresetError::InvalidName(message) => invalid_params(message),
        PresetError::Io(err) => RpcError {
            code: RpcError::IO,
            message: format!("preset file: {err}"),
        },
    }
}

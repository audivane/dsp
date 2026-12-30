//! Path validation and file-name sanitizing for the uploads folder.

use super::{MAX_NAME, refused};
use audivane_dsp_ui::client::CallError;
use serde_json::Value;
use std::collections::HashSet;

/// Whether `key` holds a file path in a request or config.
fn path_key(key: &str, under_calibration: bool, file_key: bool) -> bool {
    match key {
        "ir_path" | "binaural_path" => true,
        "path" => under_calibration,
        "file" => file_key,
        _ => false,
    }
}

/// Visit the path-bearing fields of a request or config with `f`, which
/// may rewrite them.
fn walk_paths<F>(
    v: &mut Value,
    under_calibration: bool,
    file_key: bool,
    f: &mut F,
) -> Result<(), CallError>
where
    F: FnMut(&mut String) -> Result<(), CallError>,
{
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if path_key(k, under_calibration, file_key)
                    && let Value::String(s) = val
                {
                    if !s.is_empty() {
                        f(s)?;
                    }
                    continue;
                }
                let cal = matches!(k.as_str(), "calibration" | "calibration_b" | "speaker");
                walk_paths(val, cal, file_key, f)?;
            }
        }
        Value::Array(items) => {
            for i in items {
                walk_paths(i, false, file_key, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// The paths a daemon request names: `ir_path` and `binaural_path`
/// anywhere, calibration `path` fields, `path` of `bundle_load`,
/// `bundle_ab` and `import_stems_model`, and the measurement `file`.
fn request_walk<F>(method: &str, params: &mut Value, f: &mut F) -> Result<(), CallError>
where
    F: FnMut(&mut String) -> Result<(), CallError>,
{
    if matches!(method, "bundle_load" | "bundle_ab" | "import_stems_model")
        && let Some(Value::String(p)) = params.get_mut("path")
        && !p.is_empty()
    {
        f(p)?;
    }
    walk_paths(params, false, method.starts_with("measure_"), f)
}

/// Every path string a config names (convolution IRs, binaural sets and
/// calibration manifests, also inside A/B and followers), including those
/// the engine will read from its raw patches ([`raw_paths`]).
pub fn config_paths(config: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut add = |s: &mut String| {
        out.insert(s.clone());
        Ok(())
    };
    let _ = walk_paths(&mut config.clone(), false, false, &mut add);
    out.extend(
        raw_paths("set_config", config)
            .into_iter()
            .flatten()
            .flatten(),
    );
    out
}

/// The path strings in a chain or item, in named form.
fn paths_in(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let _ = walk_paths(&mut v.clone(), false, false, &mut |s: &mut String| {
        out.push(s.clone());
        Ok(())
    });
    out
}

/// RFC 7386 merge as the engine applies a chain patch
/// (`crates/daemon/src/control/ab_side.rs`, `merge`): a patch that only
/// removes fields from a stage the base does not have leaves it absent.
fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    let absent = target.is_null();
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    let Value::Object(t) = target else {
        return;
    };
    for (key, value) in p {
        if value.is_null() {
            t.remove(key);
        } else {
            merge_patch(t.entry(key.clone()).or_insert(Value::Null), value);
        }
    }
    if absent && t.is_empty() && !p.is_empty() {
        *target = Value::Null;
    }
}

/// The paths a raw chain patch brings to the chain the engine reads, whatever
/// chain it is merged onto. A merge keeps only objects apart: an array
/// replaces what was there, and so does an object where the base holds an
/// array. So the places of a chain that carry a path are read on their
/// own, with no base to disagree with the engine about:
///
/// - `convolution`: the base's list is an array, so the patch's value stands
///   alone and is read as the chain's own list (items or one item)
/// - `speaker` and `crossfeed`: an object merges and names its file in a named field, which
///   the named walk already saw; anything else stands alone
///
/// A patch that is not an object replaces the whole chain and is read as
/// one. The rest of a patch (EQ, Harmonics, the upsampler) carries no path
/// and is left for the engine to judge against its own base.
fn patched_chain(patch: &Value) -> Result<Vec<String>, String> {
    use audivane_protocol::{ChainConfig, CrossfeedConfig};
    let chain = |v: Value| -> Result<Vec<String>, String> {
        let c: ChainConfig = serde_json::from_value(v).map_err(|e| e.to_string())?;
        Ok(paths_in(
            &serde_json::to_value(c).map_err(|e| e.to_string())?,
        ))
    };
    let Value::Object(p) = patch else {
        return if patch.is_null() {
            Ok(Vec::new())
        } else {
            chain(patch.clone())
        };
    };
    let mut out = Vec::new();
    if let Some(conv) = p.get("convolution").filter(|c| !c.is_null()) {
        let mut list = Value::Array(Vec::new());
        merge_patch(&mut list, conv);
        out.extend(chain(serde_json::json!({ "convolution": list }))?);
    }
    if let Some(speaker) = p.get("speaker")
        && !speaker.is_null()
        && !speaker.is_object()
    {
        out.extend(chain(serde_json::json!({ "speaker": speaker }))?);
    }
    match p.get("crossfeed") {
        None | Some(Value::Null | Value::Object(_)) => {}
        Some(other) => {
            let c: CrossfeedConfig =
                serde_json::from_value(other.clone()).map_err(|e| e.to_string())?;
            let named = serde_json::to_value(c).map_err(|e| e.to_string())?;
            out.extend(paths_in(&serde_json::json!({ "crossfeed": named })));
        }
    }
    Ok(out)
}

/// The paths the engine will read, as typed data, from the raw JSON in
/// `params` (a request's parameters in named form, or a config for
/// `set_config`) that it merges or reads only later:
///
/// - `b.patch` of `set_ab` and `ab.b.patch` of a config
/// - `chain_patch` of `set_follower` and `outputs.followers[i].chain_patch`
///   of a config
/// - `calibration.followers[i].restore.convolution` of a config: each item
///   read on its own (the engine leaves out the ones that do not read),
///   anything else as the patch's `convolution`
///
/// Each patch is read without a base chain (see [`patched_chain`]). One
/// entry per patch; an `Err` is a patch whose path-carrying part the typed
/// read refuses, named.
pub fn raw_paths(method: &str, params: &Value) -> Vec<Result<Vec<String>, String>> {
    let mut out = Vec::new();
    let patch = |at: String, p: &Value| patched_chain(p).map_err(|e| format!("{at}: {e}"));
    let ab_patch = |ab: &Value| ab.get("b").and_then(|b| b.get("patch")).cloned();
    match method {
        "set_ab" => {
            if let Some(p) = ab_patch(params) {
                out.push(patch("b.patch".into(), &p));
            }
        }
        "set_follower" => {
            // `null` and `{}` clear the patch (`follower_chain::normalise`).
            if let Some(p) = params.get("chain_patch").filter(|p| !p.is_null()) {
                out.push(patch("chain_patch".into(), p));
            }
        }
        "set_config" => {
            if let Some(p) = params.get("ab").and_then(ab_patch) {
                out.push(patch("ab.b.patch".into(), &p));
            }
            let followers = params
                .pointer("/outputs/followers")
                .and_then(Value::as_array);
            for (i, f) in followers.into_iter().flatten().enumerate() {
                if let Some(p) = f.get("chain_patch").filter(|p| !p.is_null()) {
                    out.push(patch(format!("outputs.followers[{i}].chain_patch"), p));
                }
            }
            let parts = params
                .pointer("/calibration/followers")
                .and_then(Value::as_array);
            for (i, part) in parts.into_iter().flatten().enumerate() {
                let at = format!("calibration.followers[{i}].restore.convolution");
                match part.pointer("/restore/convolution") {
                    None | Some(Value::Null) => {}
                    // As `calibration::install::valid_items` reads them.
                    Some(Value::Array(items)) => {
                        for item in items {
                            let read = serde_json::from_value::<audivane_protocol::ConvolutionConfig>(
                                item.clone(),
                            );
                            if let Ok(c) = read {
                                let item =
                                    serde_json::to_value(c).map_err(|e| format!("{at}: {e}"));
                                out.push(item.map(|v| paths_in(&v)));
                            }
                        }
                    }
                    Some(v) => {
                        out.push(patch(at, &serde_json::json!({ "convolution": v })));
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// The paths a daemon request names (see [`forward_paths`]).
pub fn request_paths(method: &str, params: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(params) = params {
        let _ = request_walk(method, &mut params.clone(), &mut |s: &mut String| {
            out.push(s.clone());
            Ok(())
        });
    }
    out
}

/// The path rule on one daemon request: each path it names is replaced by
/// what `resolve` answers, the form to forward, or the request is refused.
pub fn forward_paths(
    method: &str,
    params: &mut Value,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<(), CallError> {
    request_walk(method, params, &mut |s: &mut String| {
        *s = resolve(s).ok_or_else(refused)?;
        Ok(())
    })
}

/// The path rule on its own (`ir_info`): the path to read.
pub fn check_path(p: &str, resolve: impl Fn(&str) -> Option<String>) -> Result<String, CallError> {
    resolve(p).ok_or_else(refused)
}

/// The path rule on the request as the engine reads it. The engine also
/// accepts a struct written as an array of its fields, where the walk over
/// named fields sees no path. So the request is read as the engine's typed
/// call, written back with named fields, and every path in that form must
/// be one the rule forwards unchanged: a path the rule did not see, in any
/// form, refuses the request. Nothing is changed in what is forwarded.
///
/// Raw patches stay raw in the typed call; the engine merges them onto a
/// chain of its own and reads them later, so the paths they bring
/// ([`raw_paths`]) are checked the same way, and a patch whose
/// path-carrying part does not read is refused.
///
/// A known method whose parameters do not read is refused here as the
/// engine would refuse it. An unknown method goes on for the engine to
/// refuse.
pub fn check_typed(
    method: &str,
    params: Option<&Value>,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<(), CallError> {
    use audivane_protocol::ipc::{Call, RpcError};
    // Picking a coefficient file is a desktop-only operation. Full configs
    // and their raw patches still pass through the normal path checks.
    if method == "set_speaker" {
        return Err(refused());
    }
    let mut req = serde_json::Map::new();
    req.insert("method".into(), Value::String(method.to_string()));
    if let Some(p) = params {
        req.insert("params".into(), p.clone());
    }
    let bad = |e: &dyn std::fmt::Display| CallError {
        code: RpcError::INVALID_PARAMS,
        message: format!("bad params for {method:?}: {e}"),
    };
    let call: Call = match serde_json::from_value(Value::Object(req)) {
        Ok(c) => c,
        Err(e) if known_method(method) => return Err(bad(&e)),
        Err(_) => return Ok(()),
    };
    let named = serde_json::to_value(&call).map_err(|e| bad(&e))?;
    let mut params = named.get("params").cloned().unwrap_or(Value::Null);
    let mut ok = true;
    let mut check = |s: &mut String| {
        ok &= resolve(s).as_deref() == Some(s.as_str());
        Ok(())
    };
    let _ = request_walk(method, &mut params, &mut check);
    for paths in raw_paths(method, &params) {
        for mut p in paths.map_err(|e| bad(&e))? {
            let _ = check(&mut p);
        }
    }
    if ok { Ok(()) } else { Err(refused()) }
}

/// Whether `method` names a call of the engine's protocol: an unknown tag
/// is the only "unknown variant" error a call without parameters gives.
fn known_method(method: &str) -> bool {
    match serde_json::from_value::<audivane_protocol::ipc::Call>(
        serde_json::json!({ "method": method }),
    ) {
        Ok(_) => true,
        Err(e) => !e.to_string().starts_with("unknown variant"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniff {
    Wave,
    Hdf5,
    Other,
}

pub const SNIFF_LEN: usize = 12;

/// What the first bytes say: RIFF/WAVE or the HDF5 signature (SOFA).
pub fn sniff(head: &[u8]) -> Sniff {
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        Sniff::Wave
    } else if head.len() >= 8 && head[..8] == *b"\x89HDF\r\n\x1a\n" {
        Sniff::Hdf5
    } else {
        Sniff::Other
    }
}

/// Whether the content may be stored as `kind`.
pub fn content_ok(kind: &str, s: Sniff) -> bool {
    match kind {
        "ir" => s == Sniff::Wave,
        "binaural" => matches!(s, Sniff::Wave | Sniff::Hdf5),
        _ => false,
    }
}

/// Refuse names that try to leave the folder: separators, `..`, absolute
/// or drive names, NUL.
pub fn name_ok(name: &str) -> bool {
    let b = name.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    !(name.is_empty()
        || name.contains(['/', '\\', '\0'])
        || name == "."
        || name.starts_with("..")
        || drive)
}

/// Whether `name` is a Windows reserved device name: `CON`, `PRN`, `AUX`,
/// `NUL`, `COM1` to `COM9`, `LPT1` to `LPT9`, `COM¹` to `COM³`, `LPT¹` to
/// `LPT³`, `CONIN$` and `CONOUT$`, any case, with or without an extension.
pub fn reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("");
    let base = base.trim_end_matches([' ', '\t']).to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(rest) = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut chars = rest.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('1'..='9' | '\u{00b9}' | '\u{00b2}' | '\u{00b3}'), None)
    )
}

/// A flat name in an upload set: a safe file name, not hidden, with no
/// Windows reserved device name, no trailing dot or space, at most 100
/// characters.
pub fn set_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME
        && !name.starts_with('.')
        && !name.ends_with([' ', '.'])
        && !reserved_name(name)
        && name.chars().all(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

#[cfg(feature = "stems")]
/// A relative path in a model upload set, under the stems rule: `/`-separated
/// plain names of ASCII letters, digits and `._-`, no empty, `.` or `..`
/// part, at most 200 bytes, and no Windows reserved name or trailing dot.
pub fn model_path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 200
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.ends_with('.')
                && !reserved_name(part)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        })
}

/// A single relative name a room bundle manifest may name an IR by: no
/// separators, drive or absolute spelling, `..`, NUL or trailing dot/space.
pub fn bundle_ir_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && !name.contains("..")
        && !name.starts_with(['/', '\\'])
        && !name.ends_with([' ', '.'])
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '\0'))
}

/// Case folding of names as the box's file system compares them: Windows
/// ignores case, other systems do not.
pub fn same_file_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// A safe folder name from a manifest label: letters, digits, space, `.`,
/// `-`, `_`, `(`, `)`; others become `_`. No leading or trailing dot or
/// space, at most 100 characters, and never a Windows reserved name or
/// empty. The fallback is `bundle`.
pub fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut name: String = cleaned
        .trim_start_matches(['.', ' '])
        .chars()
        .take(MAX_NAME)
        .collect();
    name = name.trim_end_matches(['.', ' ']).to_string();
    if name.is_empty() || reserved_name(&name) {
        return "bundle".into();
    }
    name
}

/// `base` or `base (n)`, at most 100 characters.
pub fn bundle_folder_name(base: &str, n: usize) -> String {
    if n <= 1 {
        return base.to_string();
    }
    let suffix = format!(" ({n})");
    let room = MAX_NAME.saturating_sub(suffix.chars().count());
    let stem: String = base.chars().take(room).collect();
    let stem = stem.trim_end_matches([' ', '.']);
    format!("{stem}{suffix}")
}

/// A safe file name: letters, digits, space, `.`, `-`, `_`, `(`, `)`;
/// others become `_`. No leading dot or space, at most 100 characters, the
/// extension that matches the content, and never a Windows reserved device
/// name.
pub fn sanitize(name: &str, s: Sniff) -> String {
    let ext = if s == Sniff::Hdf5 { "sofa" } else { "wav" };
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned
        .trim_start_matches(['.', ' '])
        .trim_end_matches(['.', ' ']);
    let stem = match cleaned.rsplit_once('.') {
        Some((stem, x)) if x.eq_ignore_ascii_case(ext) || x.eq_ignore_ascii_case("wave") => stem,
        _ => cleaned,
    };
    let stem: String = stem.trim().chars().take(MAX_NAME - ext.len() - 1).collect();
    let stem = stem.trim_end_matches(['.', ' ']);
    let stem = if stem.is_empty() || reserved_name(stem) {
        "upload"
    } else {
        stem
    };
    format!("{stem}.{ext}")
}

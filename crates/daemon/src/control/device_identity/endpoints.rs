//! Windows follower bindings: exact render endpoint ids.
//!
//! A follower binds to the id Windows gives its render endpoint
//! (`{0.0.0.00000000}.{guid}`). A friendly name that exactly one active
//! endpoint has is accepted when the output is chosen and stored as that
//! endpoint's id. Loads and later edits never substitute another endpoint
//! with the same name, so a calibrated channel cannot move to a different
//! DAC. A saved id whose endpoint is gone stays as it is, silent, with its
//! slot and calibration, until the endpoint returns.
//!
//! [`is_endpoint_id`] is the syntax check generic validation uses (no
//! enumeration). [`select`] runs on the control thread once per edit that
//! names output devices, against one enumeration
//! ([`crate::platform::devices::render_endpoints`]), to resolve names and
//! catch the same endpoint under two spellings (the main output may be
//! saved by name).

use crate::platform::devices::RenderEndpoint;
use audivane_protocol::ipc::EngineConfig;

/// `{0.0.0.XXXXXXXX}.{8-4-4-4-12}`: a render endpoint id (data flow 0).
/// Capture endpoints (`{0.0.1.*}`) and friendly names are not.
pub fn is_endpoint_id(device: &str) -> bool {
    let Some(rest) = device.strip_prefix("{0.0.0.") else {
        return false;
    };
    let Some((state, guid)) = rest.split_once("}.{") else {
        return false;
    };
    let Some(guid) = guid.strip_suffix('}') else {
        return false;
    };
    state.len() == 8 && state.bytes().all(|b| b.is_ascii_hexdigit()) && is_guid(guid)
}

fn is_guid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Endpoint ids name the same endpoint whatever the case of their hex.
pub fn same_id(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// The endpoint `device` names among `endpoints`: its id (any case), else
/// the one endpoint with exactly that friendly name.
pub fn resolve<'a>(
    endpoints: &'a [RenderEndpoint],
    device: &str,
) -> Result<&'a RenderEndpoint, String> {
    let device = device.trim();
    if let Some(e) = endpoints.iter().find(|e| same_id(&e.id, device)) {
        return Ok(e);
    }
    if is_endpoint_id(device) {
        return Err(format!("output endpoint {device} is not active"));
    }
    let mut named = endpoints.iter().filter(|e| e.name == device);
    match (named.next(), named.next()) {
        (Some(e), None) => Ok(e),
        (Some(_), Some(_)) => Err(format!(
            "more than one output is named {device:?}; choose it by endpoint ID"
        )),
        _ => Err(format!("no active output is named {device:?}")),
    }
}

/// Bind `next`'s newly chosen followers (a device `old` has no follower
/// for) to exact endpoint ids, then refuse a follower that is one of
/// Audivane's inputs, the main output under another spelling, or another
/// follower's endpoint. Saved followers keep their ids untouched, present
/// or not. A new exact id that is not active now is kept (a restored
/// config waits for its DAC). Calibration parts on a renamed follower
/// follow it. Returns one log note per binding.
pub fn select(
    old: &EngineConfig,
    next: &mut EngineConfig,
    endpoints: &[RenderEndpoint],
) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let mut renamed: Vec<(String, String)> = Vec::new();
    for (i, f) in next.outputs.followers.iter_mut().enumerate() {
        if old.outputs.followers.iter().any(|g| g.device == f.device) {
            continue;
        }
        let at = format!("outputs.followers[{i}].device");
        let chosen = f.device.trim().to_string();
        match resolve(endpoints, &chosen) {
            Ok(e) if e.ours => {
                return Err(format!(
                    "{at} {chosen:?} is an Audivane input; a follower plays a physical output"
                ));
            }
            Ok(e) => {
                if e.id != f.device {
                    if !same_id(&e.id, &chosen) {
                        notes.push(format!("follower {chosen:?} is endpoint {}; stored", e.id));
                    }
                    renamed.push((f.device.clone(), e.id.clone()));
                    f.device.clone_from(&e.id);
                }
            }
            Err(_) if is_endpoint_id(&chosen) => {
                if chosen != f.device {
                    renamed.push((f.device.clone(), chosen.clone()));
                    f.device = chosen;
                }
            }
            Err(e) => return Err(format!("{at}: {e}")),
        }
    }
    if let Some(cal) = next.calibration.as_mut() {
        for part in cal.followers.iter_mut().filter(|p| p.removed.is_none()) {
            if let Some((_, id)) = renamed.iter().find(|(from, _)| *from == part.device) {
                part.device.clone_from(id);
            }
        }
    }

    // The main output may be saved by name or by id: compare endpoints.
    let main = resolve(endpoints, &next.device).ok();
    let mut seen: Vec<&str> = Vec::with_capacity(next.outputs.followers.len());
    for (i, f) in next.outputs.followers.iter().enumerate() {
        let at = format!("outputs.followers[{i}].device");
        if same_id(&f.device, &next.device) || main.is_some_and(|m| same_id(&m.id, &f.device)) {
            return Err(format!(
                "{at} {} is the main output ({}); a follower plays another one",
                f.device, next.device
            ));
        }
        if seen.iter().any(|d| same_id(d, &f.device)) {
            return Err(format!("{at} {} is listed twice", f.device));
        }
        seen.push(&f.device);
    }
    // Once a second device joins, bind both sides of the pair. A
    // recycled friendly name must never make the main DAC follow a sub.
    if !seen.is_empty()
        && let Some(e) = main
        && e.id != next.device
    {
        notes.push(format!(
            "main output {:?} is endpoint {}. Stored its ID.",
            next.device, e.id
        ));
        next.device.clone_from(&e.id);
    }
    Ok(notes)
}

/// Bind a calibration manifest's follower names to endpoint ids before
/// they are matched to saved parts. A name that does not resolve now is
/// left for the saved slot it matches, if any, and reported by
/// [`unbound_part`] otherwise. Our own inputs are refused outright.
pub fn bind_manifest(
    parts: &mut [audivane_protocol::ipc::CalibrationFollower],
    endpoints: &[RenderEndpoint],
) -> Result<(), String> {
    for part in parts.iter_mut().filter(|p| p.removed.is_none()) {
        match resolve(endpoints, &part.device) {
            Ok(e) if e.ours => {
                return Err(format!(
                    "{} is an Audivane input; a calibrated follower plays a physical output",
                    part.device
                ));
            }
            Ok(e) => part.device.clone_from(&e.id),
            Err(_) => {}
        }
    }
    Ok(())
}

/// After saved slots are matched: the first installed part still named by
/// something other than an endpoint id, and why.
pub fn unbound_part(
    parts: &[audivane_protocol::ipc::CalibrationFollower],
    endpoints: Option<&[RenderEndpoint]>,
) -> Option<String> {
    let part = parts
        .iter()
        .find(|p| p.removed.is_none() && !is_endpoint_id(&p.device))?;
    let why = endpoints
        .map(|all| resolve(all, &part.device).err())
        .unwrap_or_else(|| Some("the output endpoints cannot be listed".into()))
        .unwrap_or_else(|| "not bound to an output endpoint".into());
    Some(format!("{}: {why}", part.device))
}

#[cfg(test)]
mod tests;

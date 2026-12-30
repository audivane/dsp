//! Daemon-issued identifiers. A follower's ID travels with its config entry
//! through reconciliation and explicit device assignments.

use audivane_protocol::ipc::{FollowerConfig, OutputEqMode};
use serde_json::Value;

/// Repair missing and ambiguous IDs when loading an old config. Retire
/// *all* copies of a duplicate so an old draft cannot target either one.
pub(super) fn ensure_outputs(followers: &mut [FollowerConfig]) -> bool {
    let mut changed = false;
    for i in 0..followers.len() {
        let (f, rest) = followers[i..].split_first_mut().unwrap();
        let mut duplicate = false;
        if !f.output_id.is_empty() {
            for other in rest.iter_mut().filter(|g| g.output_id == f.output_id) {
                other.output_id.clear();
                duplicate = true;
            }
        }
        if duplicate
            || f.output_id.trim().is_empty()
            || f.output_id == super::device_identity::MASTER
        {
            f.output_id = fresh();
            changed = true;
        }
    }
    changed
}

/// Whole-config callers can omit IDs, including older clients. They cannot
/// create one, move one to another device or resurrect a removed slot.
pub(super) fn carry_outputs(
    old: &[FollowerConfig],
    next: &mut [FollowerConfig],
) -> Result<(), String> {
    for f in next {
        let previous = old.iter().find(|g| g.device == f.device);
        if !f.output_id.is_empty() && previous.is_none_or(|g| g.output_id != f.output_id) {
            return Err(format!(
                "{}: output_id does not match the current follower",
                f.device
            ));
        }
        if let Some(previous) = previous {
            // Older whole-config clients round-trip the patch but omit
            // the ownership flag. Compare only EQ so an edit to a sibling
            // stage cannot make an independent profile start inheriting.
            // Explicit set_follower patch replacements bypass this path.
            if !f.replace_eq
                && previous.eq_mode() == OutputEqMode::Own
                && let Some(old_eq) = previous.chain_patch.as_ref().and_then(|p| p.get("eq"))
                && let Some(eq) = f.chain_patch.as_ref().and_then(|p| p.get("eq"))
                && same_eq_patch(old_eq, eq)
            {
                f.replace_eq = true;
            }
            f.output_id.clone_from(&previous.output_id);
        }
    }
    Ok(())
}

/// JSON clients can return -3.0 as -3. Compare numbers by value, but keep
/// the exact keys: decoding as EqProfile would fill in a partial patch.
fn same_eq_patch(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, v)| b.get(key).is_some_and(|w| same_eq_patch(v, w)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same_eq_patch(v, w))
        }
        _ => a == b,
    }
}

/// 128 bits from the OS random source, in hex.
pub(super) fn fresh() -> String {
    let mut bytes = [0u8; 16];
    if !read_urandom(&mut bytes) {
        // std's hasher keys come from the OS's random source too
        // (getrandom, or ProcessPrng on Windows), freshly per RandomState.
        use std::hash::{BuildHasher, Hasher};
        for half in bytes.chunks_mut(8) {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u8(0);
            half.copy_from_slice(&h.finish().to_le_bytes());
        }
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fill `bytes` from `/dev/urandom`; false where there is none.
#[cfg(unix)]
fn read_urandom(bytes: &mut [u8]) -> bool {
    use std::io::Read;
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(bytes)) {
        Ok(()) => true,
        Err(err) => {
            // Never expected on Linux.
            log::warn!("cannot read /dev/urandom ({err}); using the hasher's random keys");
            false
        }
    }
}

#[cfg(not(unix))]
fn read_urandom(_bytes: &mut [u8]) -> bool {
    false
}

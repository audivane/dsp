//! The request checked against the config and the file: what plays where.

use super::registry::RunFailure;
use crate::control::device_identity::{endpoints::is_endpoint_id, same_output};
use crate::engine::measure::OutputPairGuard;
use audivane_protocol::ipc::{
    EngineConfig, MeasureChain, MeasureErrorCode, MeasureErrorReason, MeasurePlayRequest,
    OutputChannels,
};
use std::collections::BTreeMap;

use super::limits::{KEEPALIVE_DB, LEAD_IN_MS, max_peak_dbfs, peak_dbfs};
use super::wav::Wav;

/// A route resolved against the config: the device (`None`: the master)
/// and its channel.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Route {
    follower: Option<String>,
    channel: usize,
}

/// One device's routes: (device, [(channel, file channel)]).
pub(super) type DeviceRoutes = Vec<(Option<String>, Vec<(usize, usize)>)>;

pub(super) fn output_pair_guard(
    mut pairs: BTreeMap<String, OutputChannels>,
    master: &str,
    routes: &DeviceRoutes,
) -> Result<OutputPairGuard, RunFailure> {
    for (device, pair) in &pairs {
        if device.trim().is_empty() || device == "master" {
            return Err(RunFailure::invalid(
                MeasureErrorCode::InvalidParams,
                "expect.output_pairs requires resolved device names",
            ));
        }
        if let Some(message) = pair.error() {
            return Err(RunFailure::invalid(
                MeasureErrorCode::InvalidParams,
                format!("{device}: {message}"),
            ));
        }
    }
    let mut main = None;
    let mut followers = BTreeMap::new();
    for (follower, _) in routes {
        let device = follower.as_deref().unwrap_or(master);
        let key = pairs.keys().find(|k| same_output(k, device)).cloned();
        let pair = key.and_then(|k| pairs.remove(&k)).ok_or_else(|| {
            RunFailure::precondition(
                MeasureErrorReason::OutputPair,
                format!("no confirmed physical output pair for routed device {device}"),
            )
        })?;
        if follower.is_some() {
            followers.insert(device.to_owned(), pair);
        } else {
            main = Some((device.to_owned(), pair));
        }
    }
    if let Some((device, _)) = pairs.first_key_value() {
        return Err(RunFailure::precondition(
            MeasureErrorReason::OutputPair,
            format!("confirmed output {device} is not routed by this measurement"),
        ));
    }
    Ok(OutputPairGuard::new(main, followers))
}

/// Check the request against the config and the file: what plays where.
pub(super) fn check_request(
    req: &MeasurePlayRequest,
    cfg: &EngineConfig,
    endpoint_id: Option<&str>,
    channels: usize,
    guarded: bool,
    wav: &Wav,
) -> Result<DeviceRoutes, RunFailure> {
    let invalid = |msg: String| RunFailure::invalid(MeasureErrorCode::InvalidParams, msg);
    let route = |msg: String| RunFailure::invalid(MeasureErrorCode::RouteInvalid, msg);
    if req.routes.is_empty() {
        return Err(route("measure_play: routes is empty".into()));
    }
    if let Some(db) = req.keepalive_db
        && !(KEEPALIVE_DB.0..=KEEPALIVE_DB.1).contains(&db)
    {
        return Err(invalid(format!(
            "measure_play: keepalive_db must be between {} and {} dBFS (got {db})",
            KEEPALIVE_DB.0, KEEPALIVE_DB.1
        )));
    }
    if !(LEAD_IN_MS.0..=LEAD_IN_MS.1).contains(&req.lead_in_ms) {
        return Err(invalid(format!(
            "measure_play: lead_in_ms must be between {} and {} ms (got {})",
            LEAD_IN_MS.0, LEAD_IN_MS.1, req.lead_in_ms
        )));
    }
    let mut routes: Vec<Route> = Vec::new();
    for (i, r) in req.routes.iter().enumerate() {
        let device = r.device.trim();
        let follower = if device == "master"
            || same_output(device, &cfg.device)
            || endpoint_id.is_some_and(|id| same_output(id, device))
        {
            None
        } else if let Some((slot, f)) = cfg
            .outputs
            .followers
            .iter()
            .enumerate()
            .find(|(_, f)| same_output(&f.device, device))
        {
            if slot >= cfg.outputs.playing().len() {
                return Err(route(format!(
                    "measure_play: routes[{i}]: follower {device} is parked"
                )));
            }
            if !f.enabled {
                return Err(route(format!(
                    "measure_play: routes[{i}]: follower {device} is disabled"
                )));
            }
            Some(f.device.clone())
        } else if guarded && is_endpoint_id(device) {
            let open = endpoint_id.unwrap_or(&cfg.device);
            return Err(RunFailure::precondition(
                MeasureErrorReason::OutputPair,
                format!(
                    "measure_play: routes[{i}]: output endpoint {device} does not match the open output ({open})"
                ),
            ));
        } else {
            return Err(route(format!(
                "measure_play: routes[{i}]: {device} is neither the main device ({}) nor a follower",
                cfg.device
            )));
        };
        let channel = r.channel as usize;
        if channel >= channels {
            return Err(route(format!(
                "measure_play: routes[{i}]: channel {channel} (the engine plays {channels} channels, from 0)"
            )));
        }
        let resolved = Route { follower, channel };
        if routes.contains(&resolved) {
            return Err(route(format!(
                "measure_play: routes[{i}]: {device} channel {channel} is listed twice"
            )));
        }
        routes.push(resolved);
    }
    let file_ch = wav.channels.len();
    if file_ch != 1 && file_ch != routes.len() {
        return Err(route(format!(
            "measure_play: the file has {file_ch} channels: give one route per channel ({} routes), or a mono file",
            routes.len()
        )));
    }
    let limit = max_peak_dbfs(req.chain);
    for (c, x) in wav.channels.iter().enumerate() {
        let p = peak_dbfs(x);
        if p > limit {
            return Err(invalid(format!(
                "measure_play: the file's channel {c} peaks at {p:.2} dBFS, above {limit} dBFS{}",
                match req.chain {
                    MeasureChain::Bypass =>
                        " (bypass skips the limiter and leaves room for a follower's resampler)",
                    MeasureChain::Active => "",
                }
            )));
        }
    }
    let mut by_device: DeviceRoutes = Vec::new();
    for (i, r) in routes.into_iter().enumerate() {
        let src = if file_ch == 1 { 0 } else { i };
        match by_device.iter_mut().find(|(d, _)| *d == r.follower) {
            Some((_, v)) => v.push((r.channel, src)),
            None => by_device.push((r.follower, vec![(r.channel, src)])),
        }
    }
    // The master first: the status lists it first.
    by_device.sort_by_key(|(d, _)| d.is_some());
    Ok(by_device)
}

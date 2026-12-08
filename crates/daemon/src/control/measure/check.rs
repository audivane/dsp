//! The request checked against the config and the file: what plays where.

use super::registry::RunFailure;
use audivane_protocol::ipc::{EngineConfig, MeasureChain, MeasureErrorCode, MeasurePlayRequest};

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

/// Check the request against the config and the file: what plays where.
pub(super) fn check_request(
    req: &MeasurePlayRequest,
    cfg: &EngineConfig,
    channels: usize,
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
        let follower = if device == "master" || device == cfg.device {
            None
        } else if let Some(f) = cfg.outputs.followers.iter().find(|f| f.device == device) {
            if !f.enabled {
                return Err(route(format!(
                    "measure_play: routes[{i}]: follower {device} is disabled"
                )));
            }
            Some(f.device.clone())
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

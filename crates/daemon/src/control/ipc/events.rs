//! Subscription snapshots and periodic event delivery.

use super::{EVENT_HZ, ServerInner};
use audivane_protocol::ipc::{Event, Status, StreamInfo, Topic};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// Seed a new subscriber with the current state of its topics, so `watch`
/// shows something before the first pump tick.
pub(super) fn send_snapshots(inner: &ServerInner, id: u64, topics: &[Topic]) {
    if topics.contains(&Topic::Status)
        && let Ok(bytes) = event_bytes(&Event::Status(inner.service.status()))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::Streams)
        && let Ok(bytes) = event_bytes(&Event::Streams(inner.service.streams()))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::NowPlaying)
        && let Ok(bytes) = event_bytes(&Event::NowPlaying(inner.service.now_playing()))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::Config)
        && let Ok(bytes) = event_bytes(&Event::Config(inner.service.config()))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::Presets)
        && let Ok(bytes) = event_bytes(&Event::Presets(inner.service.presets_info()))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::Spectrum)
        && let Some(spectrum) = inner.service.spectrum()
        && let Ok(bytes) = event_bytes(&Event::Spectrum(spectrum))
    {
        inner.connections.send(id, bytes);
    }
    if topics.contains(&Topic::Devices)
        && let Ok(bytes) = event_bytes(&Event::Devices(inner.service.devices()))
    {
        inner.connections.send(id, bytes);
    }
}

pub(super) fn event_loop(inner: Arc<ServerInner>) {
    let period = Duration::from_millis(1000 / EVENT_HZ);
    let mut last_status = None;
    let mut last_streams: Option<Vec<StreamInfo>> = None;
    let mut last_now: Option<Option<audivane_protocol::ipc::NowPlaying>> = None;
    let mut last_config_gen: Option<u64> = None;
    let mut last_presets_gen: Option<u64> = None;
    let mut last_spectrum_gen: Option<u64> = None;
    let mut last_overload_gen = inner.service.overload_generation();
    let mut spectrum_enabled = false;
    let mut last_devices: Option<Vec<audivane_protocol::ipc::DeviceInfo>> = None;
    let mut devices_checked: Option<Instant> = None;

    while inner.running.load(Ordering::Relaxed) {
        let topics = inner.connections.subscribers();
        if topics.is_empty() {
            if spectrum_enabled {
                inner.service.set_spectrum_enabled(false);
                spectrum_enabled = false;
                last_spectrum_gen = None;
            }
            thread::sleep(period);
            continue;
        }
        // The RT thread only copies spectrum taps while someone listens.
        let want_spectrum = topics.contains(&Topic::Spectrum);
        if want_spectrum != spectrum_enabled {
            inner.service.set_spectrum_enabled(want_spectrum);
            spectrum_enabled = want_spectrum;
            last_spectrum_gen = None;
        }

        if topics.contains(&Topic::Meters) {
            let meters = inner.service.meters();
            if let Ok(bytes) = event_bytes(&Event::Meters(meters)) {
                inner.connections.broadcast(Topic::Meters, bytes);
            }
        }
        let overload_gen = inner.service.overload_generation();
        if overload_gen != last_overload_gen {
            last_overload_gen = overload_gen;
            if topics.contains(&Topic::Status)
                && let Some(report) = inner.service.overload_report()
                && let Ok(bytes) = event_bytes(&Event::Overload(report))
            {
                inner.connections.broadcast(Topic::Status, bytes);
            }
        }
        if topics.contains(&Topic::Status)
            && let Some(event) =
                status_event(&mut last_status, inner.service.status(), Instant::now())
            && let Ok(bytes) = event_bytes(&event)
        {
            inner.connections.broadcast(Topic::Status, bytes);
        }
        if topics.contains(&Topic::Streams) {
            let streams = inner.service.streams();
            if last_streams.as_ref() != Some(&streams) {
                if let Ok(bytes) = event_bytes(&Event::Streams(streams.clone())) {
                    inner.connections.broadcast(Topic::Streams, bytes);
                }
                last_streams = Some(streams);
            }
        }
        if topics.contains(&Topic::NowPlaying) {
            let now = inner.service.now_playing();
            if last_now.as_ref() != Some(&now) {
                if let Ok(bytes) = event_bytes(&Event::NowPlaying(now.clone())) {
                    inner.connections.broadcast(Topic::NowPlaying, bytes);
                }
                last_now = Some(now);
            }
        }
        // Config changes are rare: a generation counter avoids cloning (and
        // comparing) the config 30 times a second.
        if topics.contains(&Topic::Config) {
            let generation = inner.service.config_generation();
            if last_config_gen != Some(generation) {
                if let Ok(bytes) = event_bytes(&Event::Config(inner.service.config())) {
                    inner.connections.broadcast(Topic::Config, bytes);
                }
                last_config_gen = Some(generation);
            }
        }
        if topics.contains(&Topic::Presets) {
            let generation = inner.service.presets_generation();
            if last_presets_gen != Some(generation) {
                if let Ok(bytes) = event_bytes(&Event::Presets(inner.service.presets_info())) {
                    inner.connections.broadcast(Topic::Presets, bytes);
                }
                last_presets_gen = Some(generation);
            }
        }
        if topics.contains(&Topic::Spectrum) {
            let generation = inner.service.spectrum_generation();
            if last_spectrum_gen != Some(generation)
                && let Some(spectrum) = inner.service.spectrum()
            {
                if let Ok(bytes) = event_bytes(&Event::Spectrum(spectrum)) {
                    inner.connections.broadcast(Topic::Spectrum, bytes);
                }
                last_spectrum_gen = Some(generation);
            }
        }
        // Sound cards come and go (a USB DAC plugged in or out): the list
        // is read from `/proc/asound` once a second while someone listens.
        if topics.contains(&Topic::Devices) {
            if devices_checked.is_none_or(|at| at.elapsed() >= DEVICES_CHECK) {
                devices_checked = Some(Instant::now());
                let devices = inner.service.devices();
                if last_devices.as_ref() != Some(&devices) {
                    if last_devices.is_some()
                        && let Ok(bytes) = event_bytes(&Event::Devices(devices.clone()))
                    {
                        inner.connections.broadcast(Topic::Devices, bytes);
                    }
                    last_devices = Some(devices);
                }
            }
        } else {
            last_devices = None;
        }
        thread::sleep(period);
    }
}

/// Compare against the last broadcast so continuous changes cannot postpone
/// the next update. Only the three live readings may wait for a second.
pub(super) fn status_event(
    last: &mut Option<(Instant, Status)>,
    mut status: Status,
    now: Instant,
) -> Option<Event> {
    if let Some((sent, previous)) = last.as_ref() {
        if now.duration_since(*sent) < Duration::from_secs(1) {
            // Mask the readings for comparison without cloning the entire snapshot.
            let readings = (status.dsp_load, status.latency_ms, status.rt_load_max);
            status.dsp_load = previous.dsp_load;
            status.latency_ms = previous.latency_ms;
            status.rt_load_max = previous.rt_load_max;
            if status == *previous {
                return None;
            }
            (status.dsp_load, status.latency_ms, status.rt_load_max) = readings;
        } else if status == *previous {
            return None;
        }
    }
    *last = Some((now, status.clone()));
    Some(Event::Status(status))
}

/// How often the event loop reads the device list for `devices` events.
const DEVICES_CHECK: Duration = Duration::from_secs(1);

fn event_bytes(event: &Event) -> serde_json::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(event)?;
    bytes.push(b'\n');
    Ok(bytes)
}

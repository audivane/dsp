//! Per-node events: properties, negotiated formats and reported parameters.

use super::registry::parse_u32;
use super::*;

impl Graph {
    // -------------------------------------------------------- node events

    pub(super) fn on_node_props(&mut self, id: u32, dict: &DictRef) {
        let mut changed = false;
        {
            let Some(node) = self.nodes.get_mut(&id) else {
                return;
            };
            let update = |slot: &mut Option<String>, key: &str, changed: &mut bool| {
                if let Some(value) = dict.get(key)
                    && slot.as_deref() != Some(value)
                {
                    *slot = Some(value.to_string());
                    *changed = true;
                }
            };
            update(&mut node.app_name, "application.name", &mut changed);
            update(&mut node.binary, "application.process.binary", &mut changed);
            update(&mut node.media_name, "media.name", &mut changed);
            update(&mut node.media_class, "media.class", &mut changed);
            update(&mut node.node_name, "node.name", &mut changed);
            if let Some(pid) = dict
                .get("application.process.id")
                .and_then(|v| v.parse().ok())
                && node.pid != Some(pid)
            {
                node.pid = Some(pid);
                changed = true;
            }
            if let Some(client) = dict.get("client.id").and_then(parse_u32)
                && node.client != Some(client)
            {
                node.client = Some(client);
                changed = true;
            }
            if let Some(serial) = dict.get("object.serial").and_then(|v| v.parse().ok())
                && node.serial != Some(serial)
            {
                node.serial = Some(serial);
                changed = true;
            }
            if node.rate.is_none()
                && let Some(rate) = dict.get("audio.rate").and_then(|v| v.parse().ok())
            {
                node.rate = Some(rate);
                changed = true;
            }
            if node.channels.is_none()
                && let Some(channels) = dict.get("audio.channels").and_then(|v| v.parse().ok())
            {
                node.channels = Some(channels);
                changed = true;
            }
        }
        if changed {
            self.refresh_role(id);
            self.publish();
        }
    }

    /// After properties change, work out whether this node is one of our sinks.
    pub(super) fn refresh_role(&mut self, id: u32) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        let is_sink = node.media_class.as_deref() == Some("Audio/Sink");
        let choice = if is_sink {
            match node.node_name.as_deref() {
                Some(name) if name == self.opts.dsp_sink_name => Some(SinkChoice::Dsp),
                Some(name) if name == self.opts.direct_sink_name => Some(SinkChoice::Direct),
                _ => None,
            }
        } else {
            None
        };
        if let Some(node) = self.nodes.get_mut(&id) {
            node.choice = choice;
        }
    }

    pub(super) fn on_param(&mut self, id: u32, param: ParamType, pod: &Pod) {
        log::debug!("node {id} param {param:?} ({} bytes)", pod.as_bytes().len());
        if param == ParamType::Format {
            let mut info = AudioInfoRaw::new();
            if let Err(err) = info.parse(pod) {
                log::debug!("node {id}: cannot parse Format param: {err:?}");
                return;
            }
            let rate = (info.rate() > 0).then_some(info.rate());
            let channels = (info.channels() > 0).then_some(info.channels());
            let format = format_name(info.format());
            log::debug!(
                "node {id} format: {} Hz, {} ch, {:?}",
                info.rate(),
                info.channels(),
                format
            );
            let Some(node) = self.nodes.get_mut(&id) else {
                return;
            };
            let changed = node.rate != rate || node.channels != channels || node.format != format;
            if changed {
                node.rate = rate;
                node.channels = channels;
                node.format = format;
            }
            if changed {
                self.publish();
            }
        } else if param == ParamType::Props {
            let Some((volume, muted)) = parse_props(pod) else {
                return;
            };
            let props = audivane_io_pw::sink_volume::parse_props(pod);
            let Some(node) = self.nodes.get_mut(&id) else {
                return;
            };
            if node.apply_props(volume, muted, props) {
                self.publish();
            }
            self.guard_stream(id);
        }
    }
}

/// `AudioFormat::S32LE` -> `S32LE`.
fn format_name(format: spa::param::audio::AudioFormat) -> Option<String> {
    let debug = format!("{format:?}");
    debug
        .strip_prefix("AudioFormat::")
        .filter(|name| *name != "Unknown" && *name != "Encoded")
        .map(str::to_string)
}

/// Extract the effective volume and mute flag from a `Props` pod.
///
/// `channelVolumes` are linear volumes (1.0 = unity); we report the loudest
/// channel so `volume == 1.0` means "no channel is attenuated". Both `mute`
/// and `softMute` are folded into one flag.
pub(super) fn parse_props(pod: &Pod) -> Option<(Option<f64>, bool)> {
    let value =
        spa::pod::deserialize::PodDeserializer::deserialize_from::<spa::pod::Value>(pod.as_bytes())
            .ok()?
            .1;
    let spa::pod::Value::Object(object) = value else {
        return None;
    };
    let mut volume = None;
    let mut muted = false;
    for property in object.properties {
        let key = property.key;
        if key == spa::sys::SPA_PROP_channelVolumes {
            if let spa::pod::Value::ValueArray(spa::pod::ValueArray::Float(values)) = property.value
            {
                volume = values
                    .into_iter()
                    .map(f64::from)
                    .reduce(f64::max)
                    .or(volume);
            }
        } else if key == spa::sys::SPA_PROP_volume {
            if let spa::pod::Value::Float(v) = property.value {
                volume = Some(f64::from(v));
            }
        } else if (key == spa::sys::SPA_PROP_mute || key == spa::sys::SPA_PROP_softMute)
            && let spa::pod::Value::Bool(value) = property.value
        {
            muted |= value;
        }
    }
    Some((volume, muted))
}

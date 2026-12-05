//! Live event subscription and meter output.

use super::*;

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Restrict to one event topic (default: meters, status, streams,
    /// now_playing, config and presets).
    #[arg(value_enum)]
    pub topic: Option<WatchTopic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WatchTopic {
    Meters,
    Status,
    Streams,
    NowPlaying,
    Config,
    Presets,
    Spectrum,
    Devices,
}

// ---------------------------------------------------------------- watch

pub(crate) fn watch(client: &mut Client, topic: Option<WatchTopic>, json: bool) -> CtlResult<i32> {
    let topics = match topic {
        Some(WatchTopic::Meters) => vec![Topic::Meters],
        Some(WatchTopic::Status) => vec![Topic::Status],
        Some(WatchTopic::Streams) => vec![Topic::Streams],
        Some(WatchTopic::NowPlaying) => vec![Topic::NowPlaying],
        Some(WatchTopic::Config) => vec![Topic::Config],
        Some(WatchTopic::Presets) => vec![Topic::Presets],
        Some(WatchTopic::Spectrum) => vec![Topic::Spectrum],
        Some(WatchTopic::Devices) => vec![Topic::Devices],
        None => vec![
            Topic::Meters,
            Topic::Status,
            Topic::Streams,
            Topic::NowPlaying,
            Topic::Config,
            Topic::Presets,
        ],
    };
    client.call(Call::Subscribe { topics })?;
    // Events can legitimately be minutes apart (e.g. `watch status` on an
    // idle daemon); block until one arrives or the daemon goes away.
    client
        .stream
        .set_read_timeout(None)
        .context("clear the socket read timeout")?;
    // Only a terminal gets in-place meter updates; redirected output is
    // plain newline-delimited text. `--json` selects raw event lines.
    let tty = std::io::stdout().is_terminal();
    let mut line = String::new();
    loop {
        line.clear();
        let read = client
            .reader
            .read_line(&mut line)
            .map_err(|err| anyhow::anyhow!("reading events failed: {err}"))?;
        if read == 0 {
            return Ok(0);
        }
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if json {
            println!("{}", serde_json::to_string(&value)?);
            let _ = std::io::stdout().flush();
            continue;
        }
        let Some((text, in_place)) = human_event(&value) else {
            continue;
        };
        if tty && in_place {
            print!("\r{text}");
        } else if tty {
            // Leave the in-place meter line, then start a fresh one.
            print!("\n{text}\n");
        } else {
            println!("{text}");
        }
        let _ = std::io::stdout().flush();
    }
}

/// Human rendering of one event line: the text, and whether it may overwrite
/// the previous line (meters only).
pub(crate) fn human_event(value: &Value) -> Option<(String, bool)> {
    use audivane_protocol::ipc::{Meters, NowPlaying, Status, StreamInfo};
    let data = value.get("data")?;
    match value.get("event").and_then(Value::as_str)? {
        "meters" => {
            let meters: Meters = serde_json::from_value(data.clone()).ok()?;
            Some((meter_line(&meters), true))
        }
        "status" => {
            let status: Status = serde_json::from_value(data.clone()).ok()?;
            Some((status_line(&status), false))
        }
        "streams" => {
            let streams: Vec<StreamInfo> = serde_json::from_value(data.clone()).ok()?;
            let mut text = format!("{} stream(s):", streams.len());
            for stream in &streams {
                text.push('\n');
                text.push_str("  ");
                text.push_str(&stream_line(stream));
            }
            Some((text, false))
        }
        "overload" => {
            let report: audivane_protocol::ipc::OverloadReport =
                serde_json::from_value(data.clone()).ok()?;
            Some((format!("overload: {}", report.message), false))
        }
        "now_playing" => {
            let now: Option<NowPlaying> = serde_json::from_value(data.clone()).ok()?;
            Some((
                match now {
                    Some(now) => format!(
                        "now playing: {} [{}]",
                        now.title.as_deref().unwrap_or("(no title)"),
                        now.status
                    ),
                    None => "now playing: nothing".to_string(),
                },
                false,
            ))
        }
        "config" => {
            let config: audivane_protocol::ipc::EngineConfig =
                serde_json::from_value(data.clone()).ok()?;
            Some((config_line(&config), false))
        }
        "presets" => {
            let presets: Vec<audivane_protocol::ipc::PresetInfo> =
                serde_json::from_value(data.clone()).ok()?;
            let mut text = format!("{} preset(s):", presets.len());
            for preset in &presets {
                text.push('\n');
                text.push_str("  ");
                text.push_str(&preset_line(preset));
            }
            Some((text, false))
        }
        "spectrum" => {
            let spectrum: audivane_protocol::ipc::Spectrum =
                serde_json::from_value(data.clone()).ok()?;
            Some((spectrum_line(&spectrum), true))
        }
        "devices" => {
            let devices: Vec<audivane_protocol::ipc::DeviceInfo> =
                serde_json::from_value(data.clone()).ok()?;
            let mut text = format!("{} device(s):", devices.len());
            for device in &devices {
                text.push_str(&format!(
                    "\n  {}{}  {}",
                    if device.active { "* " } else { "  " },
                    device.id,
                    device.name
                ));
            }
            Some((text, false))
        }
        _ => None,
    }
}

pub(crate) fn meter_line(meters: &audivane_protocol::ipc::Meters) -> String {
    let peaks = meters
        .peak_db
        .iter()
        .map(|db| format!("{db:6.1}"))
        .collect::<Vec<_>>()
        .join(" ");
    let rms = meters
        .rms_db
        .iter()
        .map(|db| format!("{db:6.1}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "peak [{peaks}] dBFS   rms [{rms}]   load {:5.1}%   xruns {}   clipped {}   {}",
        meters.dsp_load * 100.0,
        meters.xruns,
        meters.clipped,
        clip_line(meters)
    )
}

/// Per-channel clip counters, e.g. `clips [L:0 R:3]`.
pub(crate) fn clip_line(meters: &audivane_protocol::ipc::Meters) -> String {
    if meters.clipped_ch.is_empty() {
        return "clips []".to_string();
    }
    let labels = ["L", "R", "C", "LFE", "SL", "SR", "BL", "BR"];
    let values = meters
        .clipped_ch
        .iter()
        .enumerate()
        .map(|(channel, count)| {
            let label = labels.get(channel).copied().unwrap_or("CH");
            if meters.clipped_ch.len() > 2 && channel >= 2 {
                format!("{label}{channel}:{count}")
            } else {
                format!("{label}:{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!("clips [{values}]")
}

/// Coarse spectrum view: one bar per octave from 20 Hz to 20 kHz.
pub(crate) fn spectrum_line(spectrum: &audivane_protocol::ipc::Spectrum) -> String {
    let bars = |levels: &[f32]| -> String {
        const GLYPHS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        levels
            .iter()
            .map(|&db| {
                if !db.is_finite() || db <= -90.0 {
                    '·'
                } else {
                    let t = ((db + 90.0) / 90.0).clamp(0.0, 1.0);
                    GLYPHS[((t * 7.0).round() as usize).min(7)]
                }
            })
            .collect()
    };
    let octave_peaks = |bins: &[f32]| -> Vec<f32> {
        let per_octave = f64::from(spectrum.bins_per_octave.max(1));
        (0..10)
            .map(|octave| {
                let lo = 20.0 * 2.0_f64.powi(octave);
                let hi = lo * 2.0;
                let mut peak = f32::NEG_INFINITY;
                for (bin, &db) in bins.iter().enumerate() {
                    let hz = spectrum.f_min_hz * 2.0_f64.powf((bin as f64 + 0.5) / per_octave);
                    if hz >= lo && hz < hi {
                        peak = peak.max(db);
                    }
                }
                peak
            })
            .collect()
    };
    format!(
        "spectrum {:>6.1}k  pre {}  post {}  (20 Hz..20 kHz, 1 bar/octave, -90..0 dBFS)",
        f64::from(spectrum.rate) / 1000.0,
        bars(&octave_peaks(&spectrum.pre)),
        bars(&octave_peaks(&spectrum.post))
    )
}

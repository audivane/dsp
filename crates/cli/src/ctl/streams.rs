//! PipeWire streams.

use super::*;

#[derive(Subcommand, Debug)]
pub enum StreamCommand {
    /// Show or set one stream's volume in dB (0 = 100 %) and mute. The
    /// level is capped by the guard's stream maximum (`volume
    /// --stream-max`) and becomes the level the guard holds.
    Volume(StreamVolumeArgs),
}

#[derive(Args, Debug)]
pub struct StreamVolumeArgs {
    /// PipeWire node id (see `avdsp ctl streams`).
    pub node: u32,
    /// Level in dB (-120..=0). Omit with no flags to show the current one.
    #[arg(allow_hyphen_values = true)]
    pub db: Option<f64>,
    /// Mute the stream.
    #[arg(long, conflicts_with = "unmute")]
    pub mute: bool,
    /// Unmute the stream.
    #[arg(long, conflicts_with = "mute")]
    pub unmute: bool,
}

pub(crate) fn print_streams(streams: &[audivane_protocol::ipc::StreamInfo]) -> CtlResult<()> {
    if streams.is_empty() {
        println!("no streams");
        return Ok(());
    }
    println!(
        "{:>6}  {:<20} {:<28} {:>8} {:>3} {:<7} {:<8} {:>8}  {:>5}",
        "NODE", "APP", "STREAM", "RATE", "CH", "FORMAT", "SINK", "VOL", "MUTE"
    );
    for stream in streams {
        println!("{}", stream_row(stream));
    }
    Ok(())
}

pub(crate) fn stream_row(stream: &audivane_protocol::ipc::StreamInfo) -> String {
    format!(
        "{:>6}  {:<20} {:<28} {:>8} {:>3} {:<7} {:<8} {:>8}  {:>5}",
        stream.node,
        truncate(stream.app_name.as_deref().unwrap_or("-"), 20),
        truncate(stream.media_name.as_deref().unwrap_or("-"), 28),
        stream
            .rate
            .map(|r| r.to_string())
            .unwrap_or_else(|| "-".into()),
        stream
            .channels
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".into()),
        truncate(stream.format.as_deref().unwrap_or("-"), 7),
        stream.sink.map(sink_name).unwrap_or("-"),
        match (stream.volume_db, stream.volume) {
            (Some(db), _) => format!("{db:.1}dB"),
            (None, Some(v)) => format!("{v:.2}"),
            (None, None) => "-".into(),
        },
        if stream.muted { "yes" } else { "no" },
    )
}

pub(crate) fn stream_volume_line(
    volume: &audivane_protocol::ipc::StreamVolume,
    requested_db: Option<f64>,
) -> String {
    use audivane_protocol::ipc::StreamVolumeLimit;
    let mut line = format!(
        "stream {}: {:.2} dB{}",
        volume.node,
        volume.volume_db,
        if volume.muted { ", muted" } else { "" }
    );
    match (volume.limited_by, requested_db) {
        (Some(StreamVolumeLimit::StreamMax), Some(req)) => line.push_str(&format!(
            " (asked {req:.2} dB; the stream maximum is {:.2} dB, see `volume --stream-max`)",
            volume.max_db
        )),
        (Some(StreamVolumeLimit::AppVolume), Some(req)) => line.push_str(&format!(
            " (asked {req:.2} dB; the app's own volume allows at most {:.2} dB, raise it in the app)",
            volume.max_db
        )),
        _ => {}
    }
    line
}

pub(crate) fn stream_line(stream: &audivane_protocol::ipc::StreamInfo) -> String {
    format!(
        "#{} {} ({} Hz, {} ch, {}) -> {}",
        stream.node,
        stream.app_name.as_deref().unwrap_or("-"),
        stream.rate.map(|r| r.to_string()).unwrap_or_default(),
        stream.channels.map(|c| c.to_string()).unwrap_or_default(),
        stream.format.as_deref().unwrap_or("?"),
        stream.sink.map(sink_name).unwrap_or("not routed")
    )
}

pub(crate) fn streams_list(client: &mut Client, json: bool) -> CtlResult<i32> {
    let value = client.call(Call::ListStreams)?;
    if json {
        print_json(&value)?;
    } else {
        let streams: Vec<audivane_protocol::ipc::StreamInfo> = serde_json::from_value(value)?;
        print_streams(&streams)?;
    }
    Ok(0)
}

pub(crate) fn stream_set_volume(
    client: &mut Client,
    args: StreamVolumeArgs,
    json: bool,
) -> CtlResult<i32> {
    let value = client.call(Call::SetStreamVolume {
        node: args.node,
        volume_db: args.db,
        muted: args.muted(),
    })?;
    if json {
        print_json(&value)?;
    } else {
        let volume: audivane_protocol::ipc::StreamVolume = serde_json::from_value(value)?;
        println!("{}", stream_volume_line(&volume, args.db));
    }
    Ok(0)
}

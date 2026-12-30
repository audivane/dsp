//! "Is what reaches the DAC bit-identical to the source?"
//!
//! This module is pure: it turns an engine snapshot plus the PipeWire facts
//! about the streams feeding the active sink into a `Passthrough`. Anything
//! that changes the samples on the way to the DAC becomes one
//! [`PassthroughBreak`]; an empty list means the path is intact.

use crate::api::EngineSnapshot;
use audivane_protocol::ipc::{
    BypassResampler, BypassResamplerStatus, EngineConfig, EngineState, Passthrough,
    PassthroughBreak, PassthroughCaveat, SinkChoice,
};

/// What the graph watcher knows about one playing stream.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamView {
    /// PipeWire node id (used in `Volume` breaks).
    pub node: u32,
    /// Native rate in Hz, when negotiated.
    pub rate: Option<u32>,
    /// Negotiated channel count.
    pub channels: Option<u32>,
    /// Negotiated PipeWire format, e.g. `S32LE` or `F32LE`.
    pub format: Option<String>,
    /// Linear software volume, 1.0 = unity.
    pub volume: Option<f64>,
    pub muted: bool,
}

/// What the graph watcher knows about the sink feeding the DAC.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SinkView {
    pub node: u32,
    pub volume: Option<f64>,
    pub muted: bool,
    pub channels: Option<u32>,
}

/// Significant bits a PipeWire format carries.
///
/// Floats are reported as 32 bits: an `f32` bus holds 24-bit integers exactly,
/// but a float source itself can carry more precision than that, so it is not
/// a bit-perfect carrier in the sense used here.
pub fn format_bits(format: &str) -> Option<u32> {
    let name = format.trim().to_ascii_uppercase();
    let name = name
        .strip_suffix("LE")
        .or_else(|| name.strip_suffix("BE"))
        .unwrap_or(&name);
    let mut chars = name.chars();
    let kind = chars.next()?;
    let digits: String = chars.take_while(char::is_ascii_digit).collect();
    let bits: u32 = digits.parse().ok()?;
    match kind {
        // `F32`, `F64`: floating point, not bit-exact for >24-bit sources.
        'F' => Some(bits),
        // `S16`, `S24`, `S24_3`, `S24_32`, `S32`, `U8`: the first number is the
        // significant bit depth (the rest describes the container).
        'S' | 'U' => Some(bits),
        _ => None,
    }
}

/// True when the format name is an integer sample format (`S16LE`, `U8`, ...).
fn is_int_format(format: &str) -> bool {
    matches!(
        format.trim().to_ascii_uppercase().chars().next(),
        Some('S' | 'U')
    )
}

/// The source precision we can actually prove for one stream, if any.
///
/// A negotiated *container* is not the source precision: `pw-play` opens a
/// 24-bit WAV as `S32LE`, and a float bus says nothing about the file behind it.
/// Only two things count as knowledge:
///
/// * `hint`: the player's own metadata (MPRIS `native_bits`), passed in only
///   when one stream fills the sink and is therefore the file that player plays;
/// * an integer format of at most 24 bits, whose first number *is* the
///   significant depth (`S16LE`, `S24_3LE`, ...).
fn known_source_bits(stream: &StreamView, hint: Option<u32>) -> Option<u32> {
    source_bits_of(stream.format.as_deref(), hint)
}

/// `known_source_bits` from a stream's format and the player's hint.
pub fn source_bits_of(format: Option<&str>, hint: Option<u32>) -> Option<u32> {
    if let Some(bits) = hint.filter(|bits| *bits > 0) {
        return Some(bits);
    }
    let format = format?;
    let bits = format_bits(format)?;
    (is_int_format(format) && bits <= 24).then_some(bits)
}

/// Compute the passthrough status.
///
/// `streams` must be the streams currently feeding the active sink (not every
/// stream in the graph). `sink` is that sink's node when known. `source_bits`
/// is the playing file's native bit depth from the player (MPRIS), used only
/// when it can be attributed to the single stream feeding the sink.
pub fn compute(
    snap: &EngineSnapshot,
    streams: &[StreamView],
    sink: Option<&SinkView>,
    source_bits: Option<u32>,
) -> Passthrough {
    let mut broken = Vec::new();
    let mut caveats = Vec::new();

    if streams.is_empty() {
        broken.push(PassthroughBreak::NotPlaying);
    } else if snap.format.is_none() || snap.state != EngineState::Playing {
        // Streams are linked, but the output is not writing them (no
        // format negotiated, a reopen in flight, an error): nothing reaches
        // the DAC, so nothing is bit-perfect.
        broken.push(PassthroughBreak::NoOutput);
    }
    let varispeed_active = snap.varispeed.as_ref().filter(|v| v.active);
    if snap.dsp_active || varispeed_active.is_some() {
        broken.push(PassthroughBreak::DspActive);
    }
    match snap.ratio.as_integer() {
        Some(1) => {}
        Some(ratio) => broken.push(PassthroughBreak::Upsampling { ratio }),
        None => broken.push(PassthroughBreak::RateConversion {
            graph_rate: snap.graph_rate,
            output_rate: snap.output_rate,
        }),
    }
    if let Some(vs) = varispeed_active {
        broken.push(PassthroughBreak::Varispeed { speed: vs.speed });
    }

    if !streams.is_empty() {
        if let Some(sink) = sink
            && (sink.muted || sink.volume.is_some_and(|v| v != 1.0))
        {
            broken.push(PassthroughBreak::Volume {
                node: sink.node,
                volume: effective_volume(sink.muted, sink.volume),
            });
        }
        let mut ordered: Vec<&StreamView> = streams.iter().collect();
        ordered.sort_by_key(|s| s.node);
        for stream in &ordered {
            if stream.muted || stream.volume.is_some_and(|v| v != 1.0) {
                broken.push(PassthroughBreak::Volume {
                    node: stream.node,
                    volume: effective_volume(stream.muted, stream.volume),
                });
            }
        }

        if streams.len() > 1 {
            broken.push(PassthroughBreak::Mixing {
                streams: u32::try_from(streams.len()).unwrap_or(u32::MAX),
            });
        }

        // A player's native bit depth is only the *source* precision when it
        // is clear which stream it belongs to.
        let hint = if ordered.len() == 1 {
            source_bits
        } else {
            None
        };

        let mut known: Vec<(&StreamView, Option<u32>)> = Vec::with_capacity(ordered.len());
        for stream in &ordered {
            let bits = known_source_bits(stream, hint);
            if bits.is_none()
                && let Some(format) = stream.format.as_deref()
                && !caveats.iter().any(|caveat| {
                    matches!(
                        caveat,
                        PassthroughCaveat::UnknownSourcePrecision { format: seen }
                            if seen == format
                    )
                })
            {
                caveats.push(PassthroughCaveat::UnknownSourcePrecision {
                    format: format.to_string(),
                });
            }
            known.push((stream, bits));
        }

        for (stream, source_bits) in &known {
            if let (Some(rate), true) = (stream.rate, snap.graph_rate > 0)
                && rate != snap.graph_rate
            {
                broken.push(PassthroughBreak::Resampled {
                    stream_rate: rate,
                    graph_rate: snap.graph_rate,
                });
            }
            if let (Some(stream_channels), Some(sink_channels)) =
                (stream.channels, sink.and_then(|s| s.channels))
                && stream_channels != sink_channels
            {
                broken.push(PassthroughBreak::ChannelMix {
                    stream_channels,
                    sink_channels,
                });
            }
            if source_bits.is_some_and(|bits| bits > 24) {
                broken.push(PassthroughBreak::SourceOver24Bit);
            }
        }

        // The DAC only receives `output_bits` significant bits; compare with
        // the widest *known* source so a 24-bit stream into S16 is reported
        // while an unlabelled S32LE container is not.
        let output_bits = snap.format.map(|f| f.bits());
        let widest_source = known.iter().filter_map(|(_, bits)| *bits).max();
        if let (Some(source_bits), Some(output_bits)) = (widest_source, output_bits)
            && output_bits < source_bits
        {
            broken.push(PassthroughBreak::Truncated {
                source_bits,
                output_bits,
            });
        }
    }

    Passthrough {
        intact: broken.is_empty(),
        broken_because: broken,
        caveats,
    }
}

/// Linux only: the engine bypass resampler's status (`engine`, from the
/// engine snapshot) with the reason filled in when it is on but PipeWire still
/// resamples a stream feeding Direct or DSP off (passthrough reports it as
/// `resampled`): rate following off, a rate outside `rate.allowed_rates`,
/// another stream deciding the graph rate, or a rate the engine cannot
/// convert to one the DAC plays (`landing`: where the engine would take a
/// stream rate, [`audivane_io_core::lifecycle::DesiredDspConfig::bypass_landing`]).
pub fn bypass_resampler_status(
    engine: Option<BypassResamplerStatus>,
    cfg: &EngineConfig,
    snap: &EngineSnapshot,
    streams: &[StreamView],
    active_sink: Option<SinkChoice>,
    landing: impl Fn(u32) -> Option<u32>,
) -> Option<BypassResamplerStatus> {
    let mut status = engine?;
    let bypass_path = active_sink == Some(SinkChoice::Direct) || !cfg.dsp_enabled;
    if status.mode != BypassResampler::Engine
        || status.active
        || status.reason.is_some()
        || !bypass_path
        || snap.graph_rate == 0
    {
        return Some(status);
    }
    let Some(rate) = streams
        .iter()
        .filter_map(|s| s.rate)
        .find(|&r| r != snap.graph_rate)
    else {
        return Some(status);
    };
    let why = if !cfg.rate.follow_source {
        "rate following is off".to_string()
    } else if !cfg.rate.allowed_rates.contains(&rate) {
        format!("{rate} Hz is not in the allowed rates")
    } else if streams.iter().any(|s| s.rate == Some(snap.graph_rate)) {
        format!("another stream plays at {} Hz", snap.graph_rate)
    } else if landing(rate).is_none() {
        format!("the engine cannot convert {rate} Hz to a rate the DAC plays")
    } else {
        "the graph has not moved yet".to_string()
    };
    status.reason = Some(format!("PipeWire resamples the {rate} Hz stream: {why}"));
    Some(status)
}

/// The volume a break reports: 0 when muted (what is heard, and what
/// clients show as "muted"), else the linear slider volume.
fn effective_volume(muted: bool, volume: Option<f64>) -> f64 {
    if muted { 0.0 } else { volume.unwrap_or(0.0) }
}

//! The player feed's pure audio path: channel conversion, gapless versus
//! explicit stream transitions, position as heard, and the decode/write
//! pump. The wasi service supplies a sink backed by `SoftWriter`; native
//! tests supply a recording fake and real `web-decode` decoders.
//!
//! Channel conversion: mono is duplicated to both stereo channels, stereo
//! passes through unchanged, and more than two channels are downmixed to
//! stereo by averaging the even-indexed channels into left and the
//! odd-indexed channels into right.

use super::source::{Mixer, Source};
use audivane_web_decode::Decoder;
use std::time::Duration;

/// Where decoded interleaved stereo f32 goes.
pub trait Sink {
    fn begin(&mut self, rate: u32, timeout: Duration) -> bool;
    fn end(&mut self);
    fn write_paced(&mut self, samples: &[f32], target: usize, stop: &dyn Fn() -> bool) -> usize;
    fn target_frames(&self, rate: u32) -> usize;
}

/// Convert interleaved source frames (`channels` per frame) to interleaved
/// stereo in `out`.
pub fn to_stereo(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if channels == 0 {
        return;
    }
    let frames = input.len() / channels;
    out.reserve(frames * 2);
    match channels {
        1 => {
            for &sample in &input[..frames] {
                out.push(sample);
                out.push(sample);
            }
        }
        2 => {
            out.extend_from_slice(&input[..frames * 2]);
        }
        _ => {
            let even = channels.div_ceil(2);
            let odd = channels / 2;
            for frame in input[..frames * channels].chunks_exact(channels) {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                for (index, &sample) in frame.iter().enumerate() {
                    if index % 2 == 0 {
                        left += sample;
                    } else {
                        right += sample;
                    }
                }
                out.push(left / even as f32);
                out.push(right / odd.max(1) as f32);
            }
        }
    }
}

/// How a new track joins the current endpoint stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    /// Same source rate and channel count: keep writing into the same
    /// stream (`seq`) with no end or begin between tracks.
    Gapless,
    /// Different rate or channel count (or a forced skip/seek/resume): end
    /// the old stream and begin a new one at the new rate.
    NewStream,
}

/// Decide the transition from the stream's current `(rate, channels)` to
/// the next track's. Only automatic queue advances can be gapless; a
/// forced new stream always gets its own `seq`.
pub fn transition(
    current: Option<(u32, u16)>,
    next: (u32, u16),
    force_new_stream: bool,
) -> Transition {
    if !force_new_stream && current == Some(next) {
        Transition::Gapless
    } else {
        Transition::NewStream
    }
}

/// Position accounting for one endpoint stream. `track_base` is the stream's
/// written total when the current track started, so a gapless next track
/// reports 0 until the previous track's queued tail has been heard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamTimeline {
    pub stream_written: u64,
    pub track_base: u64,
    pub track_start: u64,
    pub track_written: u64,
}

impl StreamTimeline {
    pub fn new_stream(&mut self, start_frame: u64) {
        *self = Self {
            stream_written: 0,
            track_base: 0,
            track_start: start_frame,
            track_written: 0,
        };
    }

    pub fn next_track(&mut self, gapless: bool, start_frame: u64) {
        if gapless {
            self.track_base = self.stream_written;
            self.track_start = start_frame;
            self.track_written = 0;
        } else {
            self.new_stream(start_frame);
        }
    }

    pub fn record_written(&mut self, frames: u64) {
        self.stream_written = self.stream_written.saturating_add(frames);
        self.track_written = self.track_written.saturating_add(frames);
    }

    /// Absolute frame after everything written for this track has played.
    pub fn end_frame(&self) -> u64 {
        self.track_start.saturating_add(self.track_written)
    }

    /// Position as heard: subtract the frames still queued in the endpoint
    /// and the driver's reported in-flight latency before mapping into the
    /// track.
    pub fn heard_position(&self, queued: u64, in_flight: i64) -> u64 {
        let latency = queued.saturating_add(in_flight.max(0) as u64);
        let heard_stream = self.stream_written.saturating_sub(latency);
        let heard_track = heard_stream.saturating_sub(self.track_base);
        self.track_start
            .saturating_add(heard_track.min(self.track_written))
    }
}

pub enum PumpOutcome {
    End,
    Interrupted,
}

/// Decode `decoder` from its current position and queue stereo frames of
/// the current track into `sink`, paced by the endpoint. Stops early when
/// `stop` returns true (pause, seek, skip, next track generation) and
/// reports progress through `on_progress` after every written block.
pub(super) fn pump_track<S: Sink>(
    sink: &mut S,
    decoder: &mut Decoder,
    timeline: &mut StreamTimeline,
    stop: &dyn Fn() -> bool,
    mix: Mixer,
    mut on_progress: impl FnMut(&StreamTimeline),
) -> Result<PumpOutcome, String> {
    const BLOCK_FRAMES: usize = 1024;
    let target = sink.target_frames(decoder.sample_rate());
    let mut source = Source::new(decoder, BLOCK_FRAMES, mix, None)?;
    let mut stereo = Vec::with_capacity(BLOCK_FRAMES * 2);
    loop {
        if stop() {
            return Ok(PumpOutcome::Interrupted);
        }
        let read = source.read(&mut stereo, stop);
        if stop() {
            return Ok(PumpOutcome::Interrupted);
        }
        let frames = read?;
        if frames == 0 {
            return Ok(PumpOutcome::End);
        }
        let written = sink.write_paced(&stereo, target, stop);
        timeline.record_written(written as u64);
        on_progress(timeline);
        if written < frames {
            return Ok(PumpOutcome::Interrupted);
        }
    }
}

#[cfg(test)]
mod tests;

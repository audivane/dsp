use super::*;
use audivane_web_decode::{AudioInfo, open};
use std::io::Cursor;

const RATE: u32 = 48_000;
const FRAMES: usize = 4800;

fn pcm16(seed: u32, frames: usize, channels: usize) -> Vec<i16> {
    let mut state = seed;
    let mut out = Vec::with_capacity(frames * channels);
    for _ in 0..frames * channels {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        out.push((state >> 16) as u16 as i16);
    }
    out
}

fn pack_i16(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn wav(rate: u32, channels: u16, bits: u16, pcm: &[u8], streaming: bool) -> Vec<u8> {
    let bytes_per_sample = u32::from(bits / 8);
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&1u16.to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&rate.to_le_bytes());
    fmt.extend_from_slice(&(rate * u32::from(channels) * bytes_per_sample).to_le_bytes());
    fmt.extend_from_slice(&(channels * bytes_per_sample as u16).to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    body.extend_from_slice(&fmt);
    body.extend_from_slice(b"data");
    body.extend_from_slice(
        &(if streaming {
            u32::MAX
        } else {
            pcm.len() as u32
        })
        .to_le_bytes(),
    );
    body.extend_from_slice(pcm);

    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(
        &(if streaming {
            u32::MAX
        } else {
            body.len() as u32
        })
        .to_le_bytes(),
    );
    out.extend_from_slice(&body);
    out
}

fn stereo_wav(seed: u32) -> (Vec<u8>, Vec<f32>) {
    let samples = pcm16(seed, FRAMES, 2);
    let expected: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32_768.0).collect();
    (wav(RATE, 2, 16, &pack_i16(&samples), false), expected)
}

struct FakeSink {
    begins: Vec<u32>,
    ends: usize,
    written: Vec<f32>,
    allow: bool,
}

impl FakeSink {
    fn new() -> Self {
        Self {
            begins: Vec::new(),
            ends: 0,
            written: Vec::new(),
            allow: true,
        }
    }
}

impl Sink for FakeSink {
    fn begin(&mut self, rate: u32, _timeout: Duration) -> bool {
        self.begins.push(rate);
        true
    }

    fn end(&mut self) {
        self.ends += 1;
    }

    fn write_paced(&mut self, samples: &[f32], _target: usize, stop: &dyn Fn() -> bool) -> usize {
        if !self.allow || stop() {
            return 0;
        }
        let frames = samples.len() / 2;
        self.written.extend_from_slice(samples);
        frames
    }

    fn target_frames(&self, _rate: u32) -> usize {
        4096
    }
}

#[test]
fn stereo_conversion_duplicates_mono_and_downmixes_multichannel() {
    let mut out = Vec::new();
    to_stereo(&[0.25, -0.5, 0.75], 1, &mut out);
    assert_eq!(out, vec![0.25, 0.25, -0.5, -0.5, 0.75, 0.75]);

    to_stereo(&[0.1, 0.2, 0.3, 0.4], 2, &mut out);
    assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);

    // Three channels: left averages even channels 0 and 2, right is 1.
    to_stereo(&[0.2, 0.4, 0.6], 3, &mut out);
    assert!((out[0] - 0.4).abs() < 1e-6 && out[1] == 0.4);

    // Four channels: left = mean(0, 2), right = mean(1, 3).
    to_stereo(&[0.0, 0.5, 1.0, 0.5], 4, &mut out);
    assert_eq!(out, vec![0.5, 0.5]);
}

#[test]
fn gapless_boundary_reuses_the_stream_and_rate_change_is_explicit() {
    let (wav_a, expected_a) = stereo_wav(0x1111_2222);
    let (wav_b, expected_b) = stereo_wav(0x3333_4444);
    let mut decoder_a = open(Cursor::new(wav_a), Some("wav")).unwrap();
    let mut decoder_b = open(Cursor::new(wav_b), Some("wav")).unwrap();
    let mut sink = FakeSink::new();

    assert!(sink.begin(RATE, Duration::from_secs(1)));
    let mut timeline = StreamTimeline::default();
    timeline.new_stream(0);
    let stop = || false;
    assert!(matches!(
        pump_track(
            &mut sink,
            &mut decoder_a,
            &mut timeline,
            &stop,
            Mixer::default(),
            |_| {}
        ),
        Ok(PumpOutcome::End)
    ));
    assert_eq!(timeline.end_frame(), FRAMES as u64);

    let next_kind = (decoder_b.sample_rate(), decoder_b.channels());
    assert_eq!(
        transition(Some((RATE, 2)), next_kind, false),
        Transition::Gapless
    );
    timeline.next_track(true, 0);
    assert!(matches!(
        pump_track(
            &mut sink,
            &mut decoder_b,
            &mut timeline,
            &stop,
            Mixer::default(),
            |_| {}
        ),
        Ok(PumpOutcome::End)
    ));
    // One stream, no end or begin at the gapless boundary.
    assert_eq!(sink.begins, vec![RATE]);
    assert_eq!(sink.ends, 0);
    assert_eq!(sink.written.len(), (FRAMES * 2) * 2);
    assert_eq!(&sink.written[..FRAMES * 2], expected_a.as_slice());
    assert_eq!(&sink.written[FRAMES * 2..], expected_b.as_slice());

    // A different rate ends the old stream and begins a new one.
    let (wav_c, _) = stereo_wav(0x5555_6666);
    let mut decoder_c = open(Cursor::new(wav_c), Some("wav")).unwrap();
    assert_eq!(
        transition(Some((RATE, 2)), (44_100, 2), false),
        Transition::NewStream
    );
    sink.end();
    assert!(sink.begin(44_100, Duration::from_secs(1)));
    timeline.next_track(false, 0);
    assert_eq!(sink.begins, vec![RATE, 44_100]);
    assert_eq!(sink.ends, 1);
    assert!(matches!(
        pump_track(
            &mut sink,
            &mut decoder_c,
            &mut timeline,
            &stop,
            Mixer::default(),
            |_| {}
        ),
        Ok(PumpOutcome::End)
    ));
    assert_eq!(timeline.end_frame(), FRAMES as u64);
}

#[test]
fn seek_mapping_positions_the_decoder_sample_accurately() {
    let (wav_data, expected) = stereo_wav(0x7777_8888);
    let frame_count = Some(FRAMES as u64);
    let target = super::super::model::seek_frame(0.05, RATE, frame_count);
    assert_eq!(target, 2400);
    let mut decoder = open(Cursor::new(wav_data), Some("wav")).unwrap();
    decoder.seek(target).unwrap();
    assert_eq!(decoder.position(), target);
    let mut sink = FakeSink::new();
    assert!(sink.begin(RATE, Duration::from_secs(1)));
    let mut timeline = StreamTimeline::default();
    timeline.new_stream(target);
    assert!(matches!(
        pump_track(
            &mut sink,
            &mut decoder,
            &mut timeline,
            &|| false,
            Mixer::default(),
            |_| {}
        ),
        Ok(PumpOutcome::End)
    ));
    let start = target as usize * 2;
    assert_eq!(sink.written, &expected[start..]);
    assert_eq!(timeline.track_start, target);
    assert_eq!(timeline.track_written, (FRAMES as u64) - target);
    assert_eq!(timeline.end_frame(), FRAMES as u64);
}

#[test]
fn unknown_length_decoder_plays_to_eof_and_seeks() {
    let samples = pcm16(0x9999_aaaa, FRAMES, 2);
    let expected: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32_768.0).collect();
    let data = wav(RATE, 2, 16, &pack_i16(&samples), true);
    let mut decoder = open(Cursor::new(data), Some("wav")).unwrap();
    let info: AudioInfo = decoder.info().clone();
    assert_eq!(info.frame_count, None);
    assert_eq!(info.duration_seconds, None);
    assert_eq!(decoder.frame_count(), None);
    let target = super::super::model::seek_frame(0.02, RATE, decoder.frame_count());
    assert_eq!(target, 960);
    decoder.seek(target).unwrap();
    let mut sink = FakeSink::new();
    assert!(sink.begin(RATE, Duration::from_secs(1)));
    let mut timeline = StreamTimeline::default();
    timeline.new_stream(target);
    assert!(matches!(
        pump_track(
            &mut sink,
            &mut decoder,
            &mut timeline,
            &|| false,
            Mixer::default(),
            |_| {}
        ),
        Ok(PumpOutcome::End)
    ));
    assert_eq!(sink.written, &expected[target as usize * 2..]);
    assert_eq!(timeline.end_frame(), FRAMES as u64);
}

#[test]
fn heard_position_subtracts_queued_and_driver_in_flight_frames() {
    let mut timeline = StreamTimeline::default();
    timeline.new_stream(0);
    timeline.record_written(10_000);
    assert_eq!(timeline.heard_position(4096, 480), 10_000 - 4096 - 480);
    assert_eq!(timeline.heard_position(4096, -1), 10_000 - 4096);
    assert_eq!(timeline.heard_position(20_000, 0), 0);

    // Gapless next track: its position stays at 0 while the previous
    // track's queued tail still occupies the endpoint.
    let previous_written = timeline.stream_written;
    timeline.next_track(true, 0);
    timeline.record_written(2000);
    assert_eq!(timeline.heard_position(previous_written, 0), 0);
    assert_eq!(timeline.heard_position(previous_written - 1000, 0), 0);
    assert_eq!(timeline.heard_position(1500, 0), 500);
    assert_eq!(timeline.heard_position(0, 0), 2000);
}

#[test]
fn interrupted_pump_keeps_the_frames_it_actually_queued() {
    let (wav_data, _) = stereo_wav(0xbbbb_cccc);
    let mut decoder = open(Cursor::new(wav_data), Some("wav")).unwrap();
    let mut sink = FakeSink::new();
    sink.allow = false;
    let mut timeline = StreamTimeline::default();
    timeline.new_stream(0);
    let outcome = pump_track(
        &mut sink,
        &mut decoder,
        &mut timeline,
        &|| false,
        Mixer::default(),
        |_| {},
    );
    assert!(matches!(outcome, Ok(PumpOutcome::Interrupted)));
    assert_eq!(timeline.track_written, 0);
}

#[test]
fn live_mixer_preserves_source_clock_across_bypass_and_reenable() {
    use crate::separation::{Mix, Tier};
    if !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/r48/small/weights.bin")
        .exists()
    {
        return;
    }
    let (bytes, expected) = stereo_wav(0x1111_2222);
    let mut decoder = open(Cursor::new(bytes), Some("wav")).unwrap();
    let mixer = Mixer::default();
    let unity = Mix {
        tier: Tier::Small,
        gains: [1.; 6],
    };
    mixer.set(Some(unity)).unwrap();
    let mut timeline = StreamTimeline::default();
    let mut sink = FakeSink::new();
    let mut writes = 0;
    let result = pump_track(
        &mut sink,
        &mut decoder,
        &mut timeline,
        &|| false,
        mixer.clone(),
        |_| {
            writes += 1;
            match writes {
                1 => mixer.set(None).unwrap(),
                3 => mixer.set(Some(unity)).unwrap(),
                _ => {}
            }
        },
    );
    assert!(matches!(result, Ok(PumpOutcome::End)));
    assert!(writes > 3);
    assert_eq!(timeline.end_frame(), FRAMES as u64);
    assert_eq!(sink.written, expected);
}

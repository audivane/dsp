//! Whole-track render for the local player. Decode the mounted track directly
//! into the file chain and stream its stereo tap to a job-local float WAV.
use super::source::{Mixer, Source};
use crate::separation::Mix;
use audivane_protocol::{ChainConfig, ipc::VolumeConfig};
use audivane_web_decode::Format;
use serde::Deserialize;
use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "../../../../app/src-tauri/src/files/render/build.rs"]
mod build;
#[path = "../../../../app/src-tauri/src/files/render/level.rs"]
mod level;

#[cfg(test)]
mod tests;

const SETTINGS_LIMIT: u64 = 4 << 20;
// Reserve space for the RIFF header, including WAVE_FORMAT_EXTENSIBLE.
const MAX_FRAMES: u64 = ((256 << 20) - 128) / 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    stems: Option<Mix>,
    stem_index: Option<usize>,
    chain: ChainConfig,
    quantum: u32,
    volume: VolumeConfig,
    destination: bool,
    tail: bool,
    #[serde(default)]
    match_level: bool,
    physical_design: Option<audivane_dsp_core::coupled_fit::physical::PhysicalDesign>,
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
}

pub(super) fn music_path(path: &str) -> bool {
    path.strip_prefix("/music/")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|x| x.is_ascii_digit()))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Render cancelled.".into())
    } else {
        Ok(())
    }
}

fn io(err: std::io::Error) -> String {
    err.to_string()
}

fn settings(dir: &Path) -> Result<Settings, String> {
    let file = File::open(dir.join("settings.json")).map_err(io)?;
    let mut bytes = Vec::new();
    file.take(SETTINGS_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > SETTINGS_LIMIT {
        return Err("Render settings are too large.".into());
    }
    let settings: Settings =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid render settings: {e}"))?;
    if let Some(speaker) = &settings.chain.speaker
        && dir.join("speaker.json").to_str() != Some(speaker.path.as_str())
    {
        return Err("Select a Speaker Lab profile for this render.".into());
    }
    Ok(settings)
}

fn output_frames(input: u64, up: u32, down: u32, tail: usize) -> Result<u64, String> {
    let frames = (u128::from(input) * u128::from(up)).div_ceil(u128::from(down)) + tail as u128;
    if frames > u128::from(MAX_FRAMES) {
        return Err("The rendered WAV would exceed 256 MiB.".into());
    }
    Ok(frames as u64)
}

pub(super) fn run(dir: &Path, source: &Path, cancel: &AtomicBool) -> Result<(), String> {
    check_cancel(cancel)?;
    let mut opts = settings(dir)?;
    // A dry stem is independent of the monitor, destination, effects and tail.
    if let Some(index) = opts.stem_index {
        if opts.stems.is_none() || index >= 6 {
            return Err("Invalid isolated stem".into());
        }
        opts.chain = ChainConfig::neutral();
        opts.physical_design = None;
        opts.destination = false;
        opts.tail = false;
    }
    let mut decoder = audivane_web_decode::open(File::open(source).map_err(io)?, None)
        .map_err(|err| err.to_string())?;
    let match_level = opts.match_level && opts.chain.speaker.as_ref().is_some_and(|s| s.enabled);
    let limiter = opts.chain.limiter.clone();
    let mut input_level = level::Level::default();
    let (mut chain, mut gain) = build::build(
        opts.chain,
        decoder.sample_rate(),
        opts.quantum,
        opts.destination,
        &opts.volume,
        build::SpeakerInput {
            uploaded: true,
            design: opts.physical_design,
            ..Default::default()
        },
        cancel,
    )?;
    let ratio = chain.ratio();
    let mut skip = chain.latency_out_frames();
    let extra = if opts.tail {
        chain
            .tail_out_frames()
            .checked_sub(skip)
            .ok_or("Invalid chain tail")?
    } else {
        0
    };
    let expected = |frames| output_frames(frames, ratio.up, ratio.down, extra);
    // Container edit lists and compressed-stream durations can be rounded.
    // Only enforce exact lengths for formats with an exact sample count.
    let exact_frames = match decoder.format() {
        Format::Wav | Format::Aiff | Format::Flac => decoder.info().frame_count,
        _ => None,
    };
    if let Some(frames) = exact_frames {
        expected(frames)?;
    }
    let block = chain.max_block();
    let source_rate = decoder.sample_rate();
    let mixer = Mixer::default();
    mixer.set(opts.stems)?;
    let mut source = Source::new(&mut decoder, block, mixer, opts.stem_index)?;
    let mut stereo = Vec::with_capacity(2 * block);
    let mut tap = vec![0f32; 2 * chain.max_output_frames()];
    let mut quantized = vec![0i32; tap.len()];
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: chain.output_rate(),
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    check_cancel(cancel)?;
    let output = dir.join("output.wav");
    let mut file = File::options()
        .read(match_level)
        .write(true)
        .create_new(true)
        .open(&output)
        .map_err(io)?;
    let result = (|| {
        let mut writer = hound::WavWriter::new(BufWriter::with_capacity(256 << 10, &file), spec)
            .map_err(|e| e.to_string())?;
        let mut read = 0u64;
        let mut written = 0u64;
        let mut eof = false;
        loop {
            check_cancel(cancel)?;
            if !eof {
                let n = source.read(&mut stereo, &|| cancel.load(Ordering::Relaxed))?;
                eof = n == 0;
                if !eof {
                    read += n as u64;
                    if match_level {
                        for &sample in &stereo {
                            input_level.push(sample);
                        }
                    }
                    if stereo.iter().any(|x| !x.is_finite()) {
                        return Err("Non-finite input sample".into());
                    }
                } else if read == 0 || exact_frames.is_some_and(|n| read != n) {
                    return Err("Empty or truncated source file.".into());
                }
            }
            // Unknown-length decoders are bounded on every block. Determine
            // the final length from actual input frames, rounding only once.
            let total = expected(read)?;
            if eof {
                if written == total {
                    break;
                }
                stereo.clear();
                stereo.resize(block * 2, 0.);
            }
            let produced = chain.output_frames(stereo.len() / 2);
            let start = skip.min(produced);
            skip -= start;
            chain.process_f32_with_gain_tapped(
                &stereo,
                &mut quantized[..2 * produced],
                &mut gain,
                Some(&mut tap[..2 * produced]),
            );
            if chain.codec_fault() {
                return Err("Codec processing failed.".into());
            }
            if let Some(fault) = chain.speaker_fault() {
                return Err(format!("Speaker Lab render failed: {fault:?}"));
            }
            let keep = (produced - start).min((total - written) as usize);
            for &sample in &tap[2 * start..2 * (start + keep)] {
                if !sample.is_finite() {
                    return Err("Non-finite rendered sample".into());
                }
                writer.write_sample(sample).map_err(|e| e.to_string())?;
            }
            written += keep as u64;
        }
        writer.finalize().map_err(|e| e.to_string())?;
        if match_level {
            // This writer emits only a header followed by stereo f32 frames.
            let start = file
                .metadata()
                .map_err(io)?
                .len()
                .checked_sub(written * 8)
                .ok_or("Incomplete WAV")?;
            level::match_source(
                &mut file,
                start,
                input_level,
                source_rate,
                spec.sample_rate,
                &limiter,
                cancel,
            )
            .map_err(io)?;
        }
        file.sync_all().map_err(io)?;
        check_cancel(cancel)
    })();
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

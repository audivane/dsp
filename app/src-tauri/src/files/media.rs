//! File preparation runs off the audio thread. Only raw stereo PCM crosses
//! the boundary between the local media tools and the playback engine.
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, tempdir, tempfile};

const RATE: u64 = 48_000;
const BYTES: u64 = 8;
const MAX_SECONDS: u64 = 7200;
const FORMATS: &str = "wav,flac,aiff,mp3,ogg,mov,mp4,m4a,3gp,3g2,mj2,aac,matroska,webm,wv,ape,caf";

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub codec: String,
    pub kbps: u32,
}

struct Codec {
    id: &'static str,
    encoder: &'static str,
    extension: &'static str,
    rates: &'static [u32],
}

const COMMON: &[u32] = &[64, 96, 128, 160, 192, 256, 320];
const CODECS: &[Codec] = &[
    Codec {
        id: "noop_passthrough",
        encoder: "pcm_s16le",
        extension: "wav",
        rates: &[0],
    },
    Codec {
        id: "opus",
        encoder: "libopus",
        extension: "opus",
        rates: &[16, 24, 32, 48, 64, 96, 128, 160, 192, 256, 320],
    },
    Codec {
        id: "aac",
        encoder: "aac",
        extension: "m4a",
        rates: &[48, 64, 80, 96, 128, 160, 192, 256, 320],
    },
    Codec {
        id: "ogg_vorbis",
        encoder: "libvorbis",
        extension: "ogg",
        rates: COMMON,
    },
    Codec {
        id: "mp3",
        encoder: "libmp3lame",
        extension: "mp3",
        rates: COMMON,
    },
    Codec {
        id: "mp2",
        encoder: "mp2",
        extension: "mp2",
        rates: &[64, 96, 128, 160, 192, 224, 256, 320, 384],
    },
    Codec {
        id: "lc3",
        encoder: "liblc3",
        extension: "lc3",
        rates: &[32, 48, 64, 96, 128, 160, 192, 256, 320],
    },
    Codec {
        id: "sbc",
        encoder: "sbc",
        extension: "sbc",
        rates: &[96, 128, 160, 192, 256, 320],
    },
    // At this deck's 48 kHz clock aptX encodes one byte per stereo frame.
    Codec {
        id: "aptx",
        encoder: "aptx",
        extension: "aptx",
        rates: &[384],
    },
    Codec {
        id: "aptx_hd",
        encoder: "aptx_hd",
        extension: "aptxhd",
        rates: &[576],
    },
    Codec {
        id: "ldac",
        encoder: "ldac_helper",
        extension: "ldac",
        rates: &[330, 660, 990],
    },
];

impl Codec {
    fn probe_rate(&self) -> u32 {
        if self.rates.contains(&128) {
            128
        } else {
            self.rates[0]
        }
    }
}

pub(super) fn validate_stages(stages: &[Stage]) -> io::Result<()> {
    if stages.len() > 2 {
        return Err(io::Error::other("Choose up to two codec stages"));
    }
    for stage in stages {
        stage.validate()?;
    }
    Ok(())
}

impl Stage {
    fn validate(&self) -> io::Result<&'static Codec> {
        CODECS
            .iter()
            .find(|c| c.id == self.codec && c.rates.contains(&self.kbps))
            .ok_or_else(|| io::Error::other("Unsupported codec or bitrate"))
    }
}

fn check(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::other("Cancelled"));
    }
    Ok(())
}

pub(super) fn ffmpeg() -> Command {
    let mut cmd = super::tool("ffmpeg");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-filter_threads",
        "1",
        "-threads",
        "1",
    ]);
    cmd
}

fn local(cmd: &mut Command, path: &Path) {
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        FORMATS,
        "-i",
    ])
    .arg(path);
}

// No pipes to drain or worker threads to join. The process writes into a
// private file and every cancellation, timeout or wait error reaps it.
pub(super) fn run(
    cmd: &mut Command,
    input: Option<File>,
    output: &File,
    limit: u64,
    seconds: u64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    check(cancel)?;
    // The LDAC helper starts an isolated decoder child. Contain its
    // lifetime with the media process on cancellation and timeout.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(input.map_or_else(Stdio::null, Stdio::from))
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let result = (|| {
        loop {
            check(cancel)?;
            if Instant::now() >= deadline {
                return Err(io::Error::other("Media tool timed out"));
            }
            let status = child.try_wait()?;
            if output.metadata()?.len() > limit {
                return Err(io::Error::other("Media exceeds size or duration limit"));
            }
            if let Some(status) = status {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "Media processing failed ({status})"
                    )))
                };
            }
            std::thread::park_timeout(Duration::from_millis(10));
        }
    })();
    if result.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        #[cfg(target_os = "linux")]
        // SAFETY: process_group(0) made this unreaped child its own group
        // leader, so this cannot signal another invocation or the caller.
        unsafe {
            libc::killpg(child.id() as i32, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn source(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Err(io::Error::other("Expected a local regular file"));
    }
    Ok(path)
}

fn probe(path: &Path, cancel: &AtomicBool) -> io::Result<(u32, u32)> {
    #[derive(Deserialize)]
    struct Info {
        streams: Vec<Audio>,
    }
    #[derive(Deserialize)]
    struct Audio {
        channels: u32,
        sample_rate: String,
    }
    let mut cmd = super::tool("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "a:0",
        "-show_entries",
        "stream=sample_rate,channels",
        "-of",
        "json",
    ]);
    local(&mut cmd, path);
    let mut data = tempfile()?;
    run(&mut cmd, None, &data, 65536, 20, cancel)?;
    data.rewind()?;
    let info: Info = serde_json::from_reader(data)?;
    let stream = info
        .streams
        .first()
        .ok_or_else(|| io::Error::other("Missing audio stream"))?;
    let rate = stream.sample_rate.parse().unwrap_or(0);
    if !(8000..=192000).contains(&rate) || !(1..=2).contains(&stream.channels) {
        return Err(io::Error::other(
            "Expected mono or stereo audio at 8 to 192 kHz",
        ));
    }
    Ok((rate, stream.channels))
}

pub(super) fn pcm_output(cmd: &mut Command, rate: u32, limit: u64) {
    cmd.args([
        "-map",
        "0:a:0",
        "-ac",
        "2",
        "-ar",
        &rate.to_string(),
        "-fs",
        &(limit + BYTES).to_string(),
        "-f",
        "f32le",
        "pipe:1",
    ]);
}

fn samples(
    file: &mut File,
    frames: u64,
    cancel: &AtomicBool,
    mut accept: impl FnMut(f32),
) -> io::Result<()> {
    let mut buf = [0u8; 65536];
    let mut left = frames * BYTES;
    while left > 0 {
        check(cancel)?;
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        for bytes in buf[..n].as_chunks::<4>().0 {
            let value = f32::from_le_bytes(*bytes);
            if !value.is_finite() {
                return Err(io::Error::other("Non-finite audio sample"));
            }
            accept(value);
        }
        left -= n as u64;
    }
    Ok(())
}

pub(super) fn decode(
    input: &Path,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<(u32, u64), String> {
    decode_file(input, output, cancel).map_err(|e| e.to_string())
}

fn decode_file(input: &Path, output: &Path, cancel: &AtomicBool) -> io::Result<(u32, u64)> {
    check(cancel)?;
    let path = source(input)?;
    let (rate, channels) = probe(&path, cancel)?;
    let temp = NamedTempFile::new_in(output.parent().unwrap_or(Path::new(".")))?;
    let limit = u64::from(rate) * MAX_SECONDS * BYTES;
    let mut cmd = ffmpeg();
    local(&mut cmd, &path);
    if channels == 1 {
        cmd.args(["-af", "pan=stereo|c0=c0|c1=c0"]);
    }
    pcm_output(&mut cmd, rate, limit);
    run(&mut cmd, None, temp.as_file(), limit, 600, cancel)?;
    let len = temp.as_file().metadata()?.len();
    if len == 0 || !len.is_multiple_of(BYTES) {
        return Err(io::Error::other("Empty or incomplete audio"));
    }
    // The owner checks all samples for finiteness while fingerprinting and
    // computing the displayed envelope, before exposing the decoded track.
    check(cancel)?;
    temp.persist_noclobber(output)?;
    Ok((rate, len / BYTES))
}

pub(super) fn raw(cmd: &mut Command, rate: u32) {
    cmd.args([
        "-protocol_whitelist",
        "pipe",
        "-f",
        "f32le",
        "-ar",
        &rate.to_string(),
        "-ac",
        "2",
        "-i",
        "pipe:0",
    ]);
}

// 46,080 is an integral number of frames for every supported codec.
pub(super) const BLOCK: u64 = 46080;
const MARK: u64 = 4800;

// Match a windowed 200 Hz to 6.4 kHz sweep in the silent guards. Lossy
// encoders can move the largest sample of an isolated impulse.
fn sweep() -> &'static [f32] {
    static SIGNAL: OnceLock<Vec<f32>> = OnceLock::new();
    SIGNAL.get_or_init(|| {
        use std::f64::consts::PI;
        (0..7680)
            .map(|i| {
                let t = f64::from(i) / 7680.;
                let phase = 2. * PI * f64::from(i) * (200. + 3100. * t) / RATE as f64;
                (0.7 * (PI * t).sin().powi(2) * phase.sin()) as f32
            })
            .collect()
    })
}

fn write_marker(file: &mut File, center: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start((center - sweep().len() as u64 / 2) * BYTES))?;
    let mut buf = Vec::with_capacity(sweep().len() * BYTES as usize);
    for value in sweep() {
        for _ in 0..2 {
            buf.extend_from_slice(&value.to_le_bytes());
        }
    }
    file.write_all(&buf)
}

fn verify_marker(file: &mut File, center: u64, cancel: &AtomicBool) -> io::Result<()> {
    const RADIUS: usize = 8;
    let signal = sweep();
    let count = signal.len() + 2 * RADIUS;
    file.seek(SeekFrom::Start((center - count as u64 / 2) * BYTES))?;
    let mut decoded = Vec::with_capacity(2 * count);
    samples(file, count as u64, cancel, |v| decoded.push(v))?;
    let energy: f32 = signal.iter().map(|v| v * v).sum();
    for channel in 0..2 {
        let score = |lag: usize| -> f32 {
            decoded[2 * lag + channel..]
                .iter()
                .step_by(2)
                .zip(signal)
                .map(|(x, y)| x * y)
                .sum()
        };
        let aligned = score(RADIUS);
        if aligned < 0.5 * energy || (0..=2 * RADIUS).any(|i| i != RADIUS && score(i) >= aligned) {
            return Err(io::Error::other("Codec priming or timing mismatch"));
        }
    }
    Ok(())
}

#[path = "media/roundtrip.rs"]
mod roundtrip;
pub(super) use roundtrip::roundtrip;

pub(super) fn codecs(cancel: &AtomicBool) -> Result<Vec<String>, String> {
    static AVAILABLE: OnceLock<Vec<String>> = OnceLock::new();
    discover(&AVAILABLE, cancel, |stage| {
        let file = tempfile()?;
        file.set_len(2 * BLOCK * BYTES)?;
        roundtrip(file, 2 * BLOCK, stage, cancel).map(drop)
    })
    .map_err(|e| e.to_string())
}

fn discover(
    cache: &OnceLock<Vec<String>>,
    cancel: &AtomicBool,
    mut probe: impl FnMut(&Stage) -> io::Result<()>,
) -> io::Result<Vec<String>> {
    check(cancel)?;
    if let Some(available) = cache.get() {
        return Ok(available.clone());
    }
    let mut available = Vec::new();
    for codec in CODECS {
        let stage = Stage {
            codec: codec.id.into(),
            kbps: codec.probe_rate(),
        };
        let result = probe(&stage);
        check(cancel)?;
        if result.is_ok() {
            available.push(stage.codec);
        }
    }
    Ok(cache.get_or_init(|| available).clone())
}

pub(super) fn passage(
    input: &Path,
    rate: u32,
    start: u64,
    frames: usize,
    stages: &[Stage],
    cancel: &AtomicBool,
) -> Result<Vec<f32>, String> {
    render(input, rate, start, frames as u64, stages, cancel).map_err(|e| e.to_string())
}

fn render(
    input: &Path,
    rate: u32,
    start: u64,
    frames: u64,
    stages: &[Stage],
    cancel: &AtomicBool,
) -> io::Result<Vec<f32>> {
    check(cancel)?;
    if !(8000..=audivane_protocol::MAX_OUTPUT_RATE).contains(&rate)
        || frames == 0
        || frames > 30 * RATE
    {
        return Err(io::Error::other("Invalid passage parameters"));
    }
    validate_stages(stages)?;
    let mut file = File::open(source(input)?)?;
    let len = file.metadata()?.len();
    let hz = u64::from(rate);
    let end = start
        .checked_add(frames)
        .ok_or_else(|| io::Error::other("Invalid passage offset"))?;
    if !len.is_multiple_of(BYTES)
        || len / BYTES > MAX_SECONDS * hz
        || end > (len / BYTES * RATE).div_ceil(hz)
    {
        return Err(io::Error::other("Passage outside audio"));
    }
    let mut offset = start;
    if rate != RATE as u32 || !stages.is_empty() {
        // Start on a whole second to preserve resampler phase. Include at
        // least one second of real context where available on either side.
        let first = (start / RATE).saturating_sub(1);
        let seconds = end.div_ceil(RATE) + 1 - first;
        let count = (len / BYTES - first * hz).min(seconds * hz);
        file.seek(SeekFrom::Start(first * hz * BYTES))?;
        offset -= first * RATE;
        // Stream the window from the seeked handle. A rendered prefix may
        // run at several MHz, so avoid copying it to a second scratch file.
        let available = if hz == RATE {
            count
        } else {
            let out = tempfile()?;
            let mut cmd = ffmpeg();
            raw(&mut cmd, rate);
            cmd.args([
                "-af",
                &format!("atrim=end_sample={count},apad=whole_len={}", seconds * hz),
            ]);
            pcm_output(&mut cmd, RATE as u32, seconds * RATE * BYTES);
            run(
                &mut cmd,
                Some(file),
                &out,
                seconds * RATE * BYTES,
                90,
                cancel,
            )?;
            if out.metadata()?.len() != seconds * RATE * BYTES {
                return Err(io::Error::other("Resampler changed duration"));
            }
            file = out;
            seconds * RATE
        };
        if !stages.is_empty() {
            let padded = (seconds * RATE).next_multiple_of(BLOCK) + 2 * BLOCK;
            let mut pcm = tempfile()?;
            pcm.seek(SeekFrom::Start(BLOCK * BYTES))?;
            if hz != RATE {
                file.rewind()?;
            }
            let mut left = available * BYTES;
            let mut buf = vec![0; 262144];
            while left > 0 {
                check(cancel)?;
                let n = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n])?;
                if buf[..n]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|v| !f32::from_le_bytes(*v).is_finite())
                {
                    return Err(io::Error::other("Non-finite source sample"));
                }
                pcm.write_all(&buf[..n])?;
                left -= n as u64;
            }
            pcm.set_len(padded * BYTES)?;
            offset += BLOCK;
            for stage in stages {
                pcm = roundtrip(pcm, padded, stage, cancel)?;
            }
            file = pcm;
        }
    }
    file.seek(SeekFrom::Start(offset * BYTES))?;
    let mut out = Vec::with_capacity(frames as usize * 2);
    samples(&mut file, frames, cancel, |v| out.push(v))?;
    Ok(out)
}

#[cfg(test)]
#[path = "media/tests.rs"]
mod tests;

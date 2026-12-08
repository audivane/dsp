//! Play a WAV file into a running engine's software endpoint, and check a
//! wire tap against the file.
//!
//! ```text
//! soft_play play <dsp|direct> FILE.wav [--socket PATH]
//! soft_play verify TAP FILE.wav --format <s16|s24|s24_3|s32> [--channels N] [--from BYTES]
//! ```
//!
//! `play` streams the file through the feed socket (see
//! `audivane_io_win::feed`) at its own rate and prints the SHA-256 of the
//! samples it sent. `verify` compares the bytes the engine handed to the
//! DAC (a tap file written with `AUDIVANE_WIN_TAP`) with the file's
//! samples in that container, from byte `--from` of the tap (to check one
//! of several plays in one tap): the file's first 16 sounding frames must
//! appear unchanged (so a fade or a cut at the start fails), then every
//! frame must match. It prints where the next play may start.

use anyhow::{Context, bail};
use audivane_platform::transport::Stream;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("play") => play(&args[1..]),
        Some("verify") => verify(&args[1..]),
        _ => bail!(
            "usage: soft_play play <dsp|direct> FILE.wav [--socket PATH] | \
             verify TAP FILE.wav --format <s16|s24|s24_3|s32> [--channels N] [--from BYTES]"
        ),
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// The file's samples, left-justified in i32, and its format.
struct Wav {
    rate: u32,
    channels: usize,
    bits: u16,
    samples: Vec<i32>,
}

fn read_wav(path: &str) -> anyhow::Result<Wav> {
    let mut r = hound::WavReader::open(path).with_context(|| format!("opening {path}"))?;
    let spec = r.spec();
    if spec.sample_format != hound::SampleFormat::Int || !(9..=32).contains(&spec.bits_per_sample) {
        bail!("{path}: 16, 24 or 32-bit integer PCM only");
    }
    let shift = 32 - u32::from(spec.bits_per_sample);
    let samples = r
        .samples::<i32>()
        .map(|s| s.map(|v| v << shift))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Wav {
        rate: spec.sample_rate,
        channels: usize::from(spec.channels),
        bits: spec.bits_per_sample,
        samples,
    })
}

fn play(args: &[String]) -> anyhow::Result<()> {
    let ep = args.first().context("play <dsp|direct> FILE.wav")?;
    let file = args.get(1).context("play <dsp|direct> FILE.wav")?;
    let wav = read_wav(file)?;
    if wav.channels != 2 {
        bail!(
            "{file}: {} channels; the endpoints are stereo",
            wav.channels
        );
    }
    if wav.bits > 24 {
        eprintln!(
            "note: {}-bit samples are rounded to 24 bits on the endpoint",
            wav.bits
        );
    }
    let socket = flag(args, "--socket")
        .map(PathBuf::from)
        .unwrap_or_else(audivane_io_win::feed::socket_path);
    let stream =
        Stream::connect(&socket).with_context(|| format!("connecting to {}", socket.display()))?;
    let mut out = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    writeln!(out, "play {ep} {}", wav.rate)?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.trim() != "ok" {
        bail!("feed refused: {}", line.trim());
    }
    let mut hash = Sha256::new();
    let mut bytes = Vec::with_capacity(1 << 16);
    for chunk in wav.samples.chunks(8192) {
        bytes.clear();
        for &s in chunk {
            hash.update(s.to_le_bytes());
            bytes.extend_from_slice(&(s as f32 / 2_147_483_648.0).to_le_bytes());
        }
        out.write_all(&bytes)?;
    }
    out.shutdown(Shutdown::Write)?;
    line.clear();
    reader.read_line(&mut line)?;
    println!(
        "{} frames at {} Hz into {ep}; sent sha256 {:x}; feed said: {}",
        wav.samples.len() / 2,
        wav.rate,
        hash.finalize(),
        line.trim()
    );
    Ok(())
}

/// Writes a left-justified sample into a container.
type Put = fn(i32, &mut Vec<u8>);

/// Bytes per sample of a container, and how a sample is written into it.
fn container(format: &str) -> anyhow::Result<(usize, Put)> {
    Ok(match format {
        "s16" => (2, |s, o| {
            o.extend_from_slice(&((s >> 16) as i16).to_le_bytes())
        }),
        // 24 valid bits in a 32-bit container, left-justified (Windows).
        "s24" => (4, |s, o| o.extend_from_slice(&(s & !0xff).to_le_bytes())),
        "s24_3" => (3, |s, o| o.extend_from_slice(&(s >> 8).to_le_bytes()[..3])),
        "s32" => (4, |s, o| o.extend_from_slice(&s.to_le_bytes())),
        other => bail!("unknown format {other}"),
    })
}

fn verify(args: &[String]) -> anyhow::Result<()> {
    let tap_path = args.first().context("verify TAP FILE.wav")?;
    let file = args.get(1).context("verify TAP FILE.wav")?;
    let (width, put) = container(flag(args, "--format").context("--format")?)?;
    let channels: usize = flag(args, "--channels").unwrap_or("2").parse()?;
    let wav = read_wav(file)?;
    if wav.channels != channels {
        bail!("{file}: {} channels, the tap {channels}", wav.channels);
    }
    let from: usize = flag(args, "--from").unwrap_or("0").parse()?;
    let tap = std::fs::read(tap_path).with_context(|| format!("reading {tap_path}"))?;
    let tap = tap
        .get(from..)
        .context("--from is past the end of the tap")?;
    let frame = width * channels;
    if !tap.len().is_multiple_of(frame) {
        bail!(
            "tap of {} bytes is not whole {frame}-byte frames",
            tap.len()
        );
    }
    let mut want = Vec::with_capacity(wav.samples.len() * width);
    for &s in &wav.samples {
        put(s, &mut want);
    }
    let first_sound = |b: &[u8]| {
        b.chunks_exact(frame)
            .position(|f| f.iter().any(|&x| x != 0))
            .map(|i| i * frame)
    };
    let w0 = first_sound(&want).context("the file is silent")?;
    let want = &want[w0..];
    // The file's start: its first 16 sounding frames, on the frame grid.
    let head = &want[..want.len().min(16 * frame)];
    let Some(t0) = (0..tap.len().saturating_sub(head.len() - 1))
        .step_by(frame)
        .find(|&i| tap[i..].starts_with(head))
    else {
        bail!(
            "NOT FOUND: the file's first {} frames are not in the tap unchanged \
             (a fade or a cut at its start?)",
            head.len() / frame
        );
    };
    let got = &tap[t0..];
    if got.len() < want.len() {
        bail!(
            "the tap holds {} frames from the file's start; the file {}",
            got.len() / frame,
            want.len() / frame
        );
    }
    if let Some(i) = got.iter().zip(want).position(|(a, b)| a != b) {
        bail!(
            "MISMATCH at frame {} of {} (sample bytes {:02x?} vs {:02x?})",
            i / frame,
            want.len() / frame,
            &got[i / frame * frame..i / frame * frame + frame],
            &want[i / frame * frame..i / frame * frame + frame]
        );
    }
    // What follows: silence up to the next sound (another play), if any.
    let tail = &got[want.len()..];
    let silent = first_sound(tail).unwrap_or(tail.len());
    let hash = |b: &[u8]| format!("{:x}", Sha256::digest(b));
    println!(
        "BIT-PERFECT: {} frames match from tap byte {} ({} silent frames right before it); \
         sha256 {} both; {} silent frames after; the next play starts at \
         or after --from {}",
        want.len() / frame,
        from + t0,
        tap[..t0]
            .chunks_exact(frame)
            .rev()
            .take_while(|f| f.iter().all(|&x| x == 0))
            .count(),
        hash(&got[..want.len()]),
        silent / frame,
        from + t0 + want.len()
    );
    Ok(())
}

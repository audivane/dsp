//! Continuous file codec processing. One guarded stream per stage avoids
//! resetting the encoder or adding priming gaps at passage boundaries.
use super::{CLOCK, FRAME_BYTES, check, media};
use media::{BLOCK, Stage};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn copy_frames(from: &mut File, to: &mut File, frames: u64, cancel: &AtomicBool) -> io::Result<()> {
    let mut buf = vec![0; 256 * 1024];
    let mut left = frames * FRAME_BYTES;
    while left > 0 {
        check(cancel).map_err(io::Error::other)?;
        let n = left.min(buf.len() as u64) as usize;
        from.read_exact(&mut buf[..n])?;
        to.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

pub(super) fn process(
    input: &Path,
    rate: u32,
    stages: &[Stage],
    target: &Path,
    cancel: &AtomicBool,
) -> io::Result<()> {
    check(cancel).map_err(io::Error::other)?;
    let mut source = File::open(input)?;
    let bytes = source.metadata()?.len();
    if rate == 0
        || bytes == 0
        || !bytes.is_multiple_of(FRAME_BYTES)
        || bytes / FRAME_BYTES > 7200 * u64::from(rate)
    {
        return Err(io::Error::other("Expected up to two hours of stereo audio"));
    }
    let frames = (bytes / FRAME_BYTES * CLOCK).div_ceil(u64::from(rate));
    let padded = frames.next_multiple_of(BLOCK) + 2 * BLOCK;
    let mut pcm = tempfile::tempfile()?;
    pcm.seek(SeekFrom::Start(BLOCK * FRAME_BYTES))?;
    if u64::from(rate) == CLOCK {
        copy_frames(&mut source, &mut pcm, frames, cancel)?;
    } else {
        let mut cmd = media::ffmpeg();
        media::raw(&mut cmd, rate);
        // Flush the resampler on short inputs and trim at the exact end.
        cmd.args([
            "-af",
            &format!("apad=pad_len={rate},aresample={CLOCK},atrim=end_sample={frames}"),
        ]);
        media::pcm_output(&mut cmd, CLOCK as u32, frames * FRAME_BYTES);
        let end = (BLOCK + frames) * FRAME_BYTES;
        media::run(&mut cmd, Some(source), &pcm, end, 600, cancel)?;
        if pcm.metadata()?.len() != end {
            return Err(io::Error::other("Resampler changed duration"));
        }
    }
    pcm.set_len(padded * FRAME_BYTES)?;
    for stage in stages {
        pcm = media::roundtrip(pcm, padded, stage, cancel)?;
    }
    pcm.seek(SeekFrom::Start(BLOCK * FRAME_BYTES))?;
    let mut out = File::create_new(target)?;
    copy_frames(&mut pcm, &mut out, frames, cancel)
}

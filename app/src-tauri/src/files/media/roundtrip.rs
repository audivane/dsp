//! Guarded 48 kHz stereo codec round trips for ABX and whole-file exports.
//! The caller owns a private file with one BLOCK of guard at either end.
//! Only those guards may be overwritten, trimmed or padded.
use super::*;

pub(in crate::files) fn roundtrip(
    mut pcm: File,
    frames: u64,
    stage: &Stage,
    cancel: &AtomicBool,
) -> io::Result<File> {
    check(cancel)?;
    let codec = stage.validate()?;
    if !(2 * BLOCK..=(RATE * MAX_SECONDS).next_multiple_of(BLOCK) + 3 * BLOCK).contains(&frames)
        || !frames.is_multiple_of(BLOCK)
        || pcm.metadata()?.len() != frames * BYTES
    {
        return Err(io::Error::other("Invalid guarded stereo PCM length"));
    }
    let marks = [MARK, frames - MARK];
    for index in marks {
        write_marker(&mut pcm, index)?;
    }
    pcm.rewind()?;
    let dir = tempdir()?;
    let path = dir.path().join("stage").with_extension(codec.extension);
    let timeout = if frames == 2 * BLOCK {
        5
    } else {
        90 + frames / RATE
    };
    let mut encode = ffmpeg();
    raw(&mut encode, RATE as u32);
    let mut decode = ffmpeg();
    if codec.id == "ldac" {
        ldac(
            &mut encode,
            &mut decode,
            pcm,
            frames,
            stage.kbps,
            &path,
            timeout,
            cancel,
        )?;
    } else {
        if codec.id == "opus" {
            // Keep Opus in CELT mode. Automatic SILK/hybrid transitions
            // can shift phase even after exact container trimming.
            encode.args(["-application", "lowdelay"]);
        }
        encode.args(["-c:a", codec.encoder]);
        if stage.kbps != 0 {
            encode.args(["-b:a", &format!("{}k", stage.kbps)]);
        }
        encode
            .args(["-threads", "1", "-fs", &(frames * BYTES).to_string(), "-n"])
            .arg(&path);
        run(&mut encode, Some(pcm), &tempfile()?, 0, timeout, cancel)?;
        // Keep private codec demuxers out of the user-file allowlist.
        let format = match codec.id {
            "aptx" | "aptx_hd" | "lc3" | "sbc" => Some(codec.id),
            "mp2" => Some("mp3"),
            _ => None,
        };
        if let Some(fmt) = format {
            decode
                .args(["-protocol_whitelist", "file", "-f", fmt, "-i"])
                .arg(&path);
        } else {
            local(&mut decode, &path);
        }
    }
    // Raw Bluetooth and MP2 bitstreams have no priming metadata.
    // The LC3 container carries a final decoder flush packet. Other
    // codecs either trim themselves or lose only unused trailing guard.
    let delay = match codec.id {
        "mp2" => 481,
        "aptx" | "aptx_hd" => 90,
        "sbc" => 73,
        _ => 0,
    };
    if delay != 0 {
        decode.args(["-af", &format!("atrim=start_sample={delay}")]);
    }
    // LC3 10 ms packets have 120 samples of pre-skip. FFmpeg removes
    // them and may leave 360 samples of trailing padding. Some Vorbis
    // builds also discard the final 128 guard frames.
    let limit = (frames + if codec.id == "lc3" { 360 } else { 0 }) * BYTES;
    pcm_output(&mut decode, RATE as u32, limit);
    let mut out = tempfile()?;
    run(&mut decode, None, &out, limit, timeout, cancel)?;
    let bytes = out.metadata()?.len();
    if bytes != (frames - delay) * BYTES
        && !(codec.id == "lc3" && bytes == (frames + 360) * BYTES)
        && !(codec.id == "ogg_vorbis" && bytes == (frames - 128) * BYTES)
    {
        return Err(io::Error::other(format!(
            "{} changed the frame count ({} bytes for {frames} frames)",
            codec.id, bytes
        )));
    }
    for index in marks {
        verify_marker(&mut out, index, cancel)?;
    }
    if bytes != frames * BYTES {
        out.set_len(frames * BYTES)?;
    }
    out.rewind()?;
    samples(&mut out, frames, cancel, |_| {})?;
    out.rewind()?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn ldac(
    encode: &mut Command,
    decode: &mut Command,
    pcm: File,
    frames: u64,
    kbps: u32,
    encoded: &Path,
    timeout: u64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    // The helper takes seekable stereo S16 files and compensates its
    // 128-sample MDCT overlap. All paths stay under this job's tempdir.
    let source = encoded.with_extension("input");
    let decoded = encoded.with_extension("decoded");
    let bytes = frames * 4;
    let input = File::create_new(&source)?;
    encode.args(["-map", "0:a:0", "-f", "s16le", "pipe:1"]);
    run(encode, Some(pcm), &input, bytes, timeout, cancel)?;
    if input.metadata()?.len() != bytes {
        return Err(io::Error::other("Truncated LDAC input"));
    }
    drop(input);
    for (mode, src, dst) in [
        ("encode", source.as_path(), encoded),
        ("decode", encoded, decoded.as_path()),
    ] {
        let mut helper = super::super::tool("ldac_helper");
        helper
            .args([
                mode,
                "--rate",
                "48000",
                "--channels",
                "2",
                "--bitrate",
                &kbps.to_string(),
                "--in",
            ])
            .arg(src)
            .arg("--out")
            .arg(dst);
        run(&mut helper, None, &tempfile()?, 0, timeout, cancel)?;
        std::fs::remove_file(src)?;
    }
    if decoded.metadata()?.len() != bytes {
        return Err(io::Error::other("LDAC changed the frame count"));
    }
    decode
        .args([
            "-protocol_whitelist",
            "file",
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
        ])
        .arg(decoded);
    Ok(())
}

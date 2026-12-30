//! Offline delivery. Replay the render with identical quantization to check
//! every decoded sample before the temporary file becomes visible.
use super::level::meter::Meter;
#[cfg(test)]
use super::level::meter::TAPS;
use audivane_dsp_core::output::dither::TpdfDither;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use serde::Serialize;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

#[cfg(test)]
mod tests;

type Checked<T> = Result<T, Box<dyn std::error::Error>>;
// No paths, identities or settings in shared audio. A marker survives a
// rename, so a reopened render can default to bypass.
const WAV_MARKER: &[u8; 12] = b"avdn\x04\x00\x00\x00DSP1";
const FLAC_MARKER: &str = "AUDIVANE_RENDER=1";

pub(super) fn marked(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0; 4096];
    let Ok(n) = file.read(&mut header) else {
        return false;
    };
    if header.starts_with(b"fLaC") {
        return header[..n]
            .windows(FLAC_MARKER.len())
            .any(|s| s == FLAC_MARKER.as_bytes());
    }
    let mut marker = [0; 12];
    header.starts_with(b"RIFF")
        && file.seek(SeekFrom::End(-12)).is_ok()
        && file.read_exact(&mut marker).is_ok()
        && &marker == WAV_MARKER
}

const BUFFER: usize = 256 * 1024;
const FLAC_STALL: Duration = Duration::from_secs(90);
const SCALE: f64 = 8_388_608.0;

#[derive(Debug, Serialize)]
pub struct Report {
    pub frames: u64,
    pub rate: u32,
    pub peak: f64,
    pub true_peak: f64,
    pub verified: bool,
}

pub(super) fn save(
    input: &Path,
    output: &Path,
    rate: u32,
    format: &str,
    trim_db: f64,
    dither: bool,
    cancel: &AtomicBool,
) -> Result<Report, String> {
    let deliver = || -> Checked<Report> {
        check(cancel)?;
        if !(-60.0..=0.0).contains(&trim_db) {
            return Err("Trim must be between -60 and 0 dB".into());
        }
        let float = match format {
            "wav32" if dither => return Err("Dither requires integer output".into()),
            "wav32" => true,
            "wav24" | "flac24" => false,
            _ => return Err("Unsupported delivery format".into()),
        };
        if output.try_exists()? {
            return Err("Destination already exists".into());
        }
        let mut source = File::open(input)?;
        let metadata = source.metadata()?;
        let frames = metadata.len() / 8;
        if !metadata.is_file() || frames == 0 || !metadata.len().is_multiple_of(8) {
            return Err("Expected nonempty stereo f32le audio".into());
        }
        let flac = format == "flac24";
        if flac {
            if !(1..=1_048_575).contains(&rate) || frames >= 1 << 36 {
                return Err("Rate or length exceeds FLAC STREAMINFO limits".into());
            }
        } else {
            // Hound writes a 68-byte extensible header (RIFF size excludes 8).
            let stride = if float { 8 } else { 6 };
            if rate == 0
                || rate.checked_mul(stride).is_none()
                || frames > u64::from((u32::MAX - 72) / stride)
            {
                return Err("Rate or length exceeds WAV limits".into());
            }
        }
        let render = Render {
            frames,
            rate,
            float,
            gain: 10f64.powf(trim_db / 20.0),
            dither,
            cancel,
        };
        let mut temp = NamedTempFile::new_in(output.parent().ok_or("Invalid destination")?)?;
        let mut meter = Meter::new();
        if flac {
            render.flac(&mut source, temp.as_file_mut(), &mut meter)?;
        } else {
            render.wav(&mut source, temp.as_file_mut(), &mut meter)?;
        }
        let peak = meter.peak;
        let true_peak = meter.finish();
        if !float && true_peak > 1.0 {
            let reduction = (200.0 * true_peak.log10()).ceil() / 10.0;
            return Err(format!(
                "24-bit true peak exceeds full scale. Reduce trim by at least {reduction:.1} dB and retry"
            ).into());
        }
        temp.as_file().sync_all()?;
        check(cancel)?;
        temp.persist_noclobber(output).map_err(|e| e.error)?;
        Ok(Report {
            frames,
            rate,
            peak,
            true_peak,
            verified: true,
        })
    };
    deliver().map_err(|e| e.to_string())
}

fn check(cancel: &AtomicBool) -> Checked<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    Ok(())
}

struct Render<'a> {
    frames: u64,
    rate: u32,
    float: bool,
    gain: f64,
    dither: bool,
    cancel: &'a AtomicBool,
}

impl Render<'_> {
    // All 24-bit PCM codes are exactly representable in normalized f32.
    fn samples(
        &self,
        source: &mut File,
        progress: Option<&AtomicBool>,
        mut visit: impl FnMut(f32) -> Checked<()>,
    ) -> Checked<()> {
        source.rewind()?;
        let mut buffer = vec![0u8; BUFFER];
        let mut noise = TpdfDither::new(0x5265_6e64_6572);
        let mut remaining = self.frames * 8;
        while remaining > 0 {
            let count = remaining.min(BUFFER as u64) as usize;
            check(self.cancel)?;
            source.read_exact(&mut buffer[..count])?;
            for block in buffer[..count].chunks(8192 * 4) {
                check(self.cancel)?;
                for &bytes in block.as_chunks::<4>().0 {
                    let x = f64::from(f32::from_le_bytes(bytes)) * self.gain;
                    if !x.is_finite() {
                        return Err("Non-finite render sample".into());
                    }
                    if self.float {
                        visit(x as f32)?;
                    } else {
                        let code =
                            (x * SCALE + if self.dither { noise.next_lsb() } else { 0.0 }).round();
                        if x.abs() > 1.0 || !(-SCALE..SCALE).contains(&code) {
                            return Err("24-bit output would clip. Reduce trim and retry".into());
                        }
                        visit((code / SCALE) as f32)?;
                    }
                }
            }
            remaining -= count as u64;
            if let Some(progress) = progress {
                progress.store(true, Ordering::Relaxed);
            }
        }
        if source.read(&mut [0])? != 0 {
            return Err("Render length changed".into());
        }
        Ok(())
    }

    fn wav(&self, source: &mut File, file: &mut File, meter: &mut Meter) -> Checked<()> {
        let spec = WavSpec {
            channels: 2,
            sample_rate: self.rate,
            bits_per_sample: if self.float { 32 } else { 24 },
            sample_format: if self.float {
                SampleFormat::Float
            } else {
                SampleFormat::Int
            },
        };
        let mut writer = WavWriter::new(BufWriter::with_capacity(BUFFER, &mut *file), spec)?;
        self.samples(source, None, |x| {
            if self.float {
                writer.write_sample(x)?;
            } else {
                writer.write_sample(pcm(x))?;
            }
            Ok(())
        })?;
        writer.finalize()?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(WAV_MARKER)?;
        let riff = u32::try_from(file.stream_position()? - 8)?;
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&riff.to_le_bytes())?;
        file.rewind()?;
        let reader = WavReader::new(BufReader::with_capacity(BUFFER, file))?;
        if reader.spec() != spec || u64::from(reader.duration()) != self.frames {
            return Err("WAV format or length mismatch".into());
        }
        if self.float {
            let mut samples = reader.into_samples::<f32>();
            self.samples(source, None, |expected| {
                meter.verify(expected, samples.next().ok_or("Short WAV")??)
            })
        } else {
            let mut samples = reader.into_samples::<i32>();
            self.samples(source, None, |expected| {
                let actual = samples.next().ok_or("Short WAV")?? as f32 / SCALE as f32;
                meter.verify(expected, actual)
            })
        }
    }

    fn flac(&self, source: &mut File, file: &mut File, meter: &mut Meter) -> Checked<()> {
        // fd: lets the muxer seek back to finalize STREAMINFO. No filenames
        // or caller-controlled options are passed to the subprocess.
        let mut encoder = ffmpeg()
            .args([
                "-f",
                "s24le",
                "-ar",
                &self.rate.to_string(),
                "-ac",
                "2",
                "-i",
                "pipe:0",
                "-threads",
                "1",
                "-metadata",
                FLAC_MARKER,
                "-c:a",
                "flac",
                "-f",
                "flac",
                "-fd",
                "1",
                "fd:",
            ])
            .stdin(Stdio::piped())
            .stdout(file.try_clone()?)
            .spawn()?;
        let mut stdin = BufWriter::with_capacity(BUFFER, encoder.stdin.take().unwrap());
        let input = &mut *source;
        transfer(encoder, self.cancel, FLAC_STALL, move |progress| {
            self.samples(input, Some(progress), |x| {
                stdin.write_all(&pcm(x).to_le_bytes()[..3])?;
                Ok(())
            })?;
            stdin.flush()?;
            Ok(())
        })?;
        check(self.cancel)?;
        file.rewind()?;
        let mut header = [0; 26];
        file.read_exact(&mut header)?;
        let info = u64::from_be_bytes(header[18..].try_into().unwrap());
        // Packed sample rate, channels minus one, bits minus one, total frames.
        let expected = (u64::from(self.rate) << 44) | (1 << 41) | (23 << 36) | self.frames;
        if &header[..4] != b"fLaC"
            || header[4] & 127 != 0
            || header[5..8] != [0, 0, 34]
            || info != expected
        {
            return Err("FLAC format or length mismatch".into());
        }
        file.rewind()?;
        let mut decoder = ffmpeg()
            .args([
                "-threads",
                "1",
                "-f",
                "flac",
                "-i",
                "pipe:0",
                "-c:a",
                "pcm_s24le",
                "-f",
                "s24le",
                "pipe:1",
            ])
            .stdin(file.try_clone()?)
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdout = BufReader::with_capacity(BUFFER, decoder.stdout.take().unwrap());
        transfer(decoder, self.cancel, FLAC_STALL, move |progress| {
            self.samples(source, Some(progress), |expected| {
                let mut bytes = [0; 4];
                stdout.read_exact(&mut bytes[1..])?;
                let actual = (i32::from_le_bytes(bytes) >> 8) as f32 / SCALE as f32;
                meter.verify(expected, actual)
            })?;
            if stdout.read(&mut [0])? != 0 {
                return Err("Extra FLAC samples".into());
            }
            Ok(())
        })
    }
}

fn pcm(x: f32) -> i32 {
    (f64::from(x) * SCALE) as i32
}

fn ffmpeg() -> Command {
    let mut cmd = super::tool("ffmpeg");
    cmd.stderr(Stdio::null()).args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "pipe,fd",
    ]);
    cmd
}

// A blocked pipe cannot check the cancellation flag. Keep the child
// handle on a separate thread so killing it also wakes the blocked I/O.
fn transfer(
    mut child: Child,
    cancel: &AtomicBool,
    stall: Duration,
    io: impl FnOnce(&AtomicBool) -> Checked<()>,
) -> Checked<()> {
    let progress = AtomicBool::new(false);
    let abort = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let abort_ref = &abort;
        let progress_ref = &progress;
        let worker = scope.spawn(move || {
            let mut last_progress = Instant::now();
            loop {
                if cancel.load(Ordering::Relaxed) || abort_ref.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    return child.wait();
                }
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(status),
                    Ok(None) => {
                        if progress_ref.swap(false, Ordering::Relaxed) {
                            last_progress = Instant::now();
                        } else if last_progress.elapsed() >= stall {
                            let _ = child.kill();
                            child.wait()?;
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "FFmpeg FLAC timed out",
                            ));
                        }
                        std::thread::park_timeout(Duration::from_millis(20));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(e);
                    }
                }
            }
        });
        let result = io(&progress);
        abort.store(result.is_err(), Ordering::Relaxed);
        worker.thread().unpark();
        let status = worker.join().map_err(|_| "FLAC worker failed")??;
        check(cancel)?;
        result?;
        if !status.success() {
            return Err(format!("FFmpeg FLAC failed ({status})").into());
        }
        Ok(())
    })
}

impl Meter {
    fn verify(&mut self, expected: f32, actual: f32) -> Checked<()> {
        if !actual.is_finite() || actual != expected {
            return Err("Decoded audio mismatch".into());
        }
        self.push(f64::from(actual));
        Ok(())
    }
}

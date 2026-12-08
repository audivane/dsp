//! Minimal WAV files for the capture checks: write what the driver hands
//! over (bytes in the stream's format), read a file back, generate a
//! deterministic test signal, and compare a capture with its source.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WavFormat {
    pub rate: u32,
    pub channels: u16,
    pub container_bits: u16,
    pub valid_bits: u16,
    pub float: bool,
}

impl WavFormat {
    pub fn block_align(&self) -> usize {
        self.channels as usize * self.container_bits as usize / 8
    }

    pub fn describe(&self) -> String {
        format!(
            "{} Hz {}ch {}{}/{}",
            self.rate,
            self.channels,
            if self.float { "float" } else { "pcm" },
            self.valid_bits,
            self.container_bits
        )
    }
}

/// Writes a WAVE_FORMAT_EXTENSIBLE file; the sizes are filled in by `finish`.
pub struct WavWriter {
    out: BufWriter<File>,
    format: WavFormat,
    data_bytes: u64,
}

impl WavWriter {
    pub fn create(path: &str, format: WavFormat) -> io::Result<Self> {
        let mut out = BufWriter::new(File::create(path)?);
        write_header(&mut out, &format, 0)?;
        Ok(Self {
            out,
            format,
            data_bytes: 0,
        })
    }

    pub fn format(&self) -> WavFormat {
        self.format
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.data_bytes += bytes.len() as u64;
        Ok(())
    }

    pub fn frames(&self) -> u64 {
        self.data_bytes / self.format.block_align() as u64
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.out.flush()?;
        let mut file = self.out.into_inner().map_err(|e| e.into_error())?;
        file.seek(SeekFrom::Start(0))?;
        write_header(&mut file, &self.format, self.data_bytes)?;
        file.flush()
    }
}

fn write_header(out: &mut impl Write, f: &WavFormat, data_bytes: u64) -> io::Result<()> {
    let data = u32::try_from(data_bytes).unwrap_or(u32::MAX - 68);
    let block = f.block_align() as u16;
    let mut h = Vec::with_capacity(68);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(60 + data).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&40u32.to_le_bytes());
    h.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
    h.extend_from_slice(&f.channels.to_le_bytes());
    h.extend_from_slice(&f.rate.to_le_bytes());
    h.extend_from_slice(&(f.rate * block as u32).to_le_bytes());
    h.extend_from_slice(&block.to_le_bytes());
    h.extend_from_slice(&f.container_bits.to_le_bytes());
    h.extend_from_slice(&22u16.to_le_bytes());
    h.extend_from_slice(&f.valid_bits.to_le_bytes());
    let mask: u32 = if f.channels == 2 { 0x3 } else { 0 };
    h.extend_from_slice(&mask.to_le_bytes());
    // KSDATAFORMAT_SUBTYPE_PCM / _IEEE_FLOAT: {0000000X-0000-0010-8000-00AA00389B71}
    let tag: u32 = if f.float {
        WAVE_FORMAT_IEEE_FLOAT as u32
    } else {
        WAVE_FORMAT_PCM as u32
    };
    h.extend_from_slice(&tag.to_le_bytes());
    h.extend_from_slice(&[
        0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
    ]);
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data.to_le_bytes());
    out.write_all(&h)
}

pub struct Wav {
    pub format: WavFormat,
    pub data: Vec<u8>,
}

impl Wav {
    pub fn frames(&self) -> usize {
        self.data.len() / self.format.block_align()
    }

    pub fn frame(&self, i: usize) -> &[u8] {
        let b = self.format.block_align();
        &self.data[i * b..(i + 1) * b]
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub fn read(path: &str) -> io::Result<Wav> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad("not a RIFF WAVE file"));
    }
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut format = None;
    let mut data = None;
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32_at(&bytes, pos + 4) as usize;
        let body = pos + 8;
        let end = (body + len).min(bytes.len());
        if id == b"fmt " && len >= 16 {
            let tag = u16_at(&bytes, body);
            let channels = u16_at(&bytes, body + 2);
            let rate = u32_at(&bytes, body + 4);
            let bits = u16_at(&bytes, body + 14);
            let (float, valid) = match tag {
                WAVE_FORMAT_PCM => (false, bits),
                WAVE_FORMAT_IEEE_FLOAT => (true, bits),
                WAVE_FORMAT_EXTENSIBLE if len >= 40 => {
                    let sub = u32_at(&bytes, body + 24);
                    (
                        sub == WAVE_FORMAT_IEEE_FLOAT as u32,
                        u16_at(&bytes, body + 18),
                    )
                }
                _ => return Err(bad("unsupported WAV format tag")),
            };
            format = Some(WavFormat {
                rate,
                channels,
                container_bits: bits,
                valid_bits: valid,
                float,
            });
        } else if id == b"data" {
            data = Some(bytes[body..end].to_vec());
        }
        pos = body + len + (len & 1);
    }
    let format = format.ok_or_else(|| bad("no fmt chunk"))?;
    let mut data = data.ok_or_else(|| bad("no data chunk"))?;
    let b = format.block_align();
    if b == 0 {
        return Err(bad("zero block align"));
    }
    data.truncate(data.len() / b * b);
    Ok(Wav { format, data })
}

/// Deterministic full-range noise: every frame differs from its neighbours,
/// so a capture lines up with its source at exactly one offset.
pub fn generate(format: WavFormat, frames: usize) -> Wav {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 32) as u32
    };
    let b = format.block_align();
    let sample_bytes = format.container_bits as usize / 8;
    let mut data = Vec::with_capacity(frames * b);
    for _ in 0..frames * format.channels as usize {
        let r = next();
        if format.float {
            // Multiples of 2^-24 in [-0.5, 0.5): exact in f32.
            let v = ((r >> 8) as i32 - (1 << 23)) as f32 / (1u32 << 24) as f32;
            data.extend_from_slice(&v.to_le_bytes());
        } else {
            // Valid bits only, left-justified in the container.
            let shift = 32 - format.valid_bits as u32;
            let v =
                (r as i32 >> shift) << (format.container_bits as u32 - format.valid_bits as u32);
            data.extend_from_slice(&v.to_le_bytes()[..sample_bytes]);
        }
    }
    Wav { format, data }
}

pub fn write(path: &str, wav: &Wav) -> io::Result<()> {
    let mut w = WavWriter::create(path, wav.format)?;
    w.write(&wav.data)?;
    w.finish()
}

pub struct Comparison {
    /// Where the source's first frame is in the capture.
    pub offset: Option<usize>,
    pub compared: usize,
    pub mismatches: usize,
    pub first_mismatch: Option<usize>,
}

/// Finds the source's first frame in the capture and compares from there.
pub fn compare(source: &Wav, capture: &Wav) -> Comparison {
    let mut result = Comparison {
        offset: None,
        compared: 0,
        mismatches: 0,
        first_mismatch: None,
    };
    if source.format.block_align() != capture.format.block_align() || source.frames() == 0 {
        return result;
    }
    let first = source.frame(0);
    let Some(offset) = (0..capture.frames()).find(|&i| capture.frame(i) == first) else {
        return result;
    };
    result.offset = Some(offset);
    for i in 0..source.frames() {
        if offset + i >= capture.frames() {
            break;
        }
        result.compared += 1;
        if capture.frame(offset + i) != source.frame(i) {
            result.mismatches += 1;
            result.first_mismatch.get_or_insert(i);
        }
    }
    result
}

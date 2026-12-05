//! Packing left-justified `i32` samples into the ALSA wire formats.

use audivane_protocol::SampleFormat;

/// Bytes per sample on the ALSA wire for a [`SampleFormat`].
pub const fn bytes_per_sample(fmt: SampleFormat) -> usize {
    match fmt {
        SampleFormat::S16 => 2,
        SampleFormat::S24 | SampleFormat::S32 => 4,
        SampleFormat::S24_3 => 3,
    }
}

/// Pack left-justified `i32` samples into `dst` in `fmt` byte layout.
/// Returns the number of bytes written to `dst`.
///
/// `dst` must have length `>= samples.len() * bytes_per_sample(fmt)`.
#[inline]
pub fn pack_left_justified_i32(fmt: SampleFormat, samples: &[i32], dst: &mut [u8]) -> usize {
    match fmt {
        SampleFormat::S32 => {
            let mut off = 0;
            for &s in samples {
                dst[off..off + 4].copy_from_slice(&s.to_le_bytes());
                off += 4;
            }
            off
        }
        SampleFormat::S24 => {
            // ALSA S24_LE: 24-bit signed sample in the low 3 bytes of a 32-bit LE word.
            let mut off = 0;
            for &s in samples {
                dst[off..off + 4].copy_from_slice(&(s >> 8).to_le_bytes());
                off += 4;
            }
            off
        }
        SampleFormat::S24_3 => {
            // ALSA S24_3LE: packed 3-byte little-endian (bits [31:8] of left-justified i32).
            let mut off = 0;
            for &s in samples {
                let b = s.to_le_bytes();
                dst[off] = b[1];
                dst[off + 1] = b[2];
                dst[off + 2] = b[3];
                off += 3;
            }
            off
        }
        SampleFormat::S16 => {
            let mut off = 0;
            for &s in samples {
                let v = (s >> 16) as i16;
                dst[off..off + 2].copy_from_slice(&v.to_le_bytes());
                off += 2;
            }
            off
        }
    }
}
/// Pack one left-justified sample at the start of `dst` in `fmt` layout.
#[inline]
fn pack_one(fmt: SampleFormat, s: i32, dst: &mut [u8]) {
    match fmt {
        SampleFormat::S32 => dst[..4].copy_from_slice(&s.to_le_bytes()),
        SampleFormat::S24 => dst[..4].copy_from_slice(&(s >> 8).to_le_bytes()),
        SampleFormat::S24_3 => {
            let b = s.to_le_bytes();
            dst[..3].copy_from_slice(&b[1..4]);
        }
        SampleFormat::S16 => dst[..2].copy_from_slice(&((s >> 16) as i16).to_le_bytes()),
    }
}

/// Pack interleaved `samples` (`map.len()` channels per frame) into frames
/// of `device_channels`, sample `i` of each frame on device channel
/// `map[i]`, the other channels exact zeros. Returns the bytes written.
/// Allocation-free (the audio path).
///
/// `dst` must hold `frames * device_channels * bytes_per_sample(fmt)`; every
/// `map` entry is below `device_channels`.
#[inline]
pub fn pack_mapped_i32(
    fmt: SampleFormat,
    samples: &[i32],
    map: &[usize],
    device_channels: usize,
    dst: &mut [u8],
) -> usize {
    let bps = bytes_per_sample(fmt);
    let ch = map.len().max(1);
    let frames = samples.len() / ch;
    let frame_bytes = device_channels * bps;
    let n_bytes = frames * frame_bytes;
    dst[..n_bytes].fill(0);
    for (frame, out) in samples
        .chunks_exact(ch)
        .zip(dst[..n_bytes].chunks_exact_mut(frame_bytes))
    {
        for (&s, &slot) in frame.iter().zip(map) {
            pack_one(fmt, s, &mut out[slot * bps..]);
        }
    }
    n_bytes
}

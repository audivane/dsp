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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_plan::FORMAT_PREFERENCE;

    #[test]
    fn a_mapped_pack_places_the_pair_and_zeros_the_rest() {
        // Two frames, L = 0x1111_1100 / 0x3333_3300, R = negative values.
        let samples = [0x1111_1100_i32, -0x2222_2200, 0x3333_3300, -0x4444_4400];
        for fmt in FORMAT_PREFERENCE {
            let bps = bytes_per_sample(fmt);
            let mut plain = [0u8; 16];
            let n_plain = pack_left_justified_i32(fmt, &samples, &mut plain);
            // In order on a stereo frame: the plain pack exactly.
            let mut same = [0xAAu8; 16];
            let n = pack_mapped_i32(fmt, &samples, &[0, 1], 2, &mut same);
            assert_eq!(&same[..n], &plain[..n_plain], "{fmt:?}");
            // On channels 5 and 2 of 8 (swapped on purpose).
            let mut wide = [0xAAu8; 2 * 8 * 4];
            let n = pack_mapped_i32(fmt, &samples, &[5, 2], 8, &mut wide);
            assert_eq!(n, 2 * 8 * bps, "{fmt:?}");
            for frame in 0..2 {
                for ch in 0..8 {
                    let at = (frame * 8 + ch) * bps;
                    let got = &wide[at..at + bps];
                    let src = match ch {
                        5 => Some(2 * frame),
                        2 => Some(2 * frame + 1),
                        _ => None,
                    };
                    match src {
                        Some(i) => assert_eq!(got, &plain[i * bps..(i + 1) * bps], "{fmt:?}"),
                        None => assert!(got.iter().all(|&b| b == 0), "{fmt:?} ch {ch}"),
                    }
                }
            }
            // Past the packed frames, `dst` is untouched.
            assert!(wide[n..].iter().all(|&b| b == 0xAA));
        }
    }

    #[test]
    fn pack_s32_exact() {
        let samples = [0x1234_5678_i32, -0x0102_0300_i32];
        let mut out = [0u8; 8];
        let n = pack_left_justified_i32(SampleFormat::S32, &samples, &mut out);
        assert_eq!(n, 8);
        assert_eq!(&out[0..4], &0x1234_5678_i32.to_le_bytes());
        assert_eq!(&out[4..8], &(-0x0102_0300_i32).to_le_bytes());
    }

    #[test]
    fn pack_s24_le_shifts_right_8() {
        let samples = [0x7FFF_FF00_i32, i32::MIN, -256_i32];
        let mut out = [0u8; 12];
        let n = pack_left_justified_i32(SampleFormat::S24, &samples, &mut out);
        assert_eq!(n, 12);
        assert_eq!(
            i32::from_le_bytes(out[0..4].try_into().unwrap()),
            0x007F_FFFF
        );
        assert_eq!(
            i32::from_le_bytes(out[4..8].try_into().unwrap()),
            -8_388_608
        );
        assert_eq!(i32::from_le_bytes(out[8..12].try_into().unwrap()), -1);
    }

    #[test]
    fn pack_s24_3le_exact_top_24_bits() {
        let samples = [0x7FFF_FF00_i32, i32::MIN, -256_i32];
        let mut out = [0u8; 9];
        let n = pack_left_justified_i32(SampleFormat::S24_3, &samples, &mut out);
        assert_eq!(n, 9);
        assert_eq!(&out[0..3], &[0xFF, 0xFF, 0x7F]);
        assert_eq!(&out[3..6], &[0x00, 0x00, 0x80]);
        assert_eq!(&out[6..9], &[0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn pack_s16_top_16_bits() {
        let samples = [0x7FFF_0000_i32, i32::MIN];
        let mut out = [0u8; 4];
        let n = pack_left_justified_i32(SampleFormat::S16, &samples, &mut out);
        assert_eq!(n, 4);
        assert_eq!(i16::from_le_bytes(out[0..2].try_into().unwrap()), i16::MAX);
        assert_eq!(i16::from_le_bytes(out[2..4].try_into().unwrap()), i16::MIN);
    }
}

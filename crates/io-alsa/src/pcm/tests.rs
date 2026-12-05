//! Tests for the open negotiation and the sample packing.

use super::FORMAT_PREFERENCE;
use super::config::AlsaConfig;
use super::negotiate::{HwSpace, choose_format};
use super::pack::{bytes_per_sample, pack_left_justified_i32, pack_mapped_i32};
use crate::error::{AlsaError, Result};
use audivane_protocol::SampleFormat;

/// A configuration space that fails the scripted steps with an errno.
#[derive(Default)]
struct Scripted {
    /// Rates the space holds (others round to the first one).
    rates: Vec<u32>,
    rate_errno: Option<i32>,
    install_errno: Option<i32>,
    buffer_errno: Option<i32>,
    installs: usize,
    /// (channels, format, rates) the space holds; empty: any channel
    /// count and format, at `rates`.
    modes: Vec<(u32, SampleFormat, Vec<u32>)>,
    /// The format and count set in the attempt that installed last.
    format: Option<SampleFormat>,
    set_channels: Option<u32>,
    opened: Option<(u32, SampleFormat)>,
}

impl Scripted {
    fn mode(&self) -> Option<&(u32, SampleFormat, Vec<u32>)> {
        self.modes
            .iter()
            .find(|m| Some(m.0) == self.set_channels && Some(m.1) == self.format)
    }
}

fn err(errno: i32) -> alsa::Error {
    alsa::Error::new("scripted", errno)
}

impl HwSpace for Scripted {
    fn begin(&mut self) -> std::result::Result<(), alsa::Error> {
        self.format = None;
        self.set_channels = None;
        Ok(())
    }
    fn set_access(&mut self) -> std::result::Result<(), alsa::Error> {
        Ok(())
    }
    fn set_format(&mut self, f: SampleFormat) -> std::result::Result<(), alsa::Error> {
        if !self.modes.is_empty() && !self.modes.iter().any(|m| m.1 == f) {
            return Err(err(libc::EINVAL));
        }
        self.format = Some(f);
        Ok(())
    }
    fn channel_counts(&mut self, min: u32) -> std::result::Result<Vec<u32>, alsa::Error> {
        if self.modes.is_empty() {
            return Ok(vec![min]);
        }
        let mut c: Vec<u32> = self
            .modes
            .iter()
            .map(|m| m.0)
            .filter(|&c| c >= min)
            .collect();
        c.sort_unstable();
        c.dedup();
        Ok(c)
    }
    fn set_channels(&mut self, channels: u32) -> std::result::Result<(), alsa::Error> {
        self.set_channels = Some(channels);
        if !self.modes.is_empty() && self.mode().is_none() {
            return Err(err(libc::EINVAL));
        }
        Ok(())
    }
    fn set_rate(&mut self, rate: u32) -> std::result::Result<u32, alsa::Error> {
        if let Some(errno) = self.rate_errno {
            return Err(err(errno));
        }
        let rates = match self.mode() {
            Some(m) => &m.2,
            None => &self.rates,
        };
        Ok(if rates.contains(&rate) {
            rate
        } else {
            rates[0]
        })
    }
    fn set_period_and_buffer(&mut self, _: u32, _: u32) -> std::result::Result<(), alsa::Error> {
        self.buffer_errno.map_or(Ok(()), |e| Err(err(e)))
    }
    fn install(&mut self) -> std::result::Result<(), alsa::Error> {
        self.installs += 1;
        self.install_errno.map_or(Ok(()), |e| Err(err(e)))?;
        self.opened = self.set_channels.zip(self.format);
        Ok(())
    }
}

fn cfg(rate: u32) -> AlsaConfig {
    AlsaConfig {
        device: "hw:Test".into(),
        rate,
        channels: 2,
        channel_map: Vec::new(),
        period_frames: 1024,
        buffer_periods: 4,
        preferred_format: None,
        strict_format: false,
        nonblock: true,
    }
}

fn choose(space: &mut Scripted, rate: u32) -> Result<SampleFormat> {
    choose_format(space, "hw:Test", &cfg(rate), &FORMAT_PREFERENCE, 2, || {
        "48000 Hz".into()
    })
}

#[test]
fn only_a_confirmed_rejection_is_a_capability() {
    let space = |rate_errno, install_errno, buffer_errno| Scripted {
        rates: vec![48_000],
        rate_errno,
        install_errno,
        buffer_errno,
        ..Default::default()
    };
    // The rate rounds away, or a setter or the install says EINVAL:
    // the device cannot do it.
    assert!(
        choose(&mut space(None, None, None), 288_000)
            .unwrap_err()
            .is_capability()
    );
    for (r, i, b) in [
        (Some(libc::EINVAL), None, None),
        (None, Some(libc::EINVAL), None),
        (None, Some(-libc::EINVAL), None),
        (None, None, Some(libc::EINVAL)),
    ] {
        let e = choose(&mut space(r, i, b), 48_000).unwrap_err();
        assert!(e.is_capability(), "{r:?} {i:?} {b:?}: {e}");
    }
    // Gone during a hot-plug at `set_rate`, busy or not permitted at
    // the install, an I/O error at the buffer: typed, never
    // unsupported, and the first one ends the attempt.
    for (r, i, b) in [
        (Some(libc::ENODEV), None, None),
        (Some(-libc::ENODEV), None, None),
        (None, Some(libc::EBUSY), None),
        (None, Some(libc::EPERM), None),
        (None, Some(libc::EBADFD), None),
        (None, None, Some(libc::EIO)),
    ] {
        let mut s = space(r, i, b);
        let e = choose(&mut s, 48_000).unwrap_err();
        assert!(!e.is_capability(), "{r:?} {i:?} {b:?}: {e}");
        assert!(matches!(e, AlsaError::Alsa(_)), "{e}");
        assert!(s.installs <= 1);
    }
    assert_eq!(
        choose(&mut space(None, None, None), 48_000).unwrap(),
        FORMAT_PREFERENCE[0]
    );
}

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

//! Tests for the open negotiation.

use super::FORMAT_PREFERENCE;
use super::config::AlsaConfig;
use super::negotiate::{HwSpace, choose_format};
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
fn probed_follower_retries_only_a_refused_layout() {
    use super::open::walk_probed;
    use SampleFormat::{S16, S32};
    use audivane_protocol::RateRatio;
    use audivane_protocol::ipc::{
        ChannelMode, DeviceCapabilities, FormatCapability, RateCapability,
    };

    let mode = |channels| ChannelMode {
        channels,
        rates: [48_000, 96_000, 192_000]
            .into_iter()
            .map(|rate| RateCapability {
                rate,
                formats: [S16, S32]
                    .into_iter()
                    .map(|format| FormatCapability {
                        format,
                        sbits: None,
                    })
                    .collect(),
            })
            .collect(),
    };
    let caps = DeviceCapabilities {
        modes: vec![mode(2), mode(4)],
        ..Default::default()
    };
    let mut config = cfg(48_000);
    config.channel_map = vec![2, 3];
    // The caller masked 96 kHz. Only 48 kHz remains after 192 kHz.
    let ladder = [RateRatio::integer(4), RateRatio::ONE];
    for errno in [libc::EINVAL, libc::EIO] {
        let mut space = Scripted {
            rates: vec![48_000, 192_000],
            ..Default::default()
        };
        let mut periods = Vec::new();
        let result = walk_probed(
            &config,
            48_000,
            &ladder,
            256,
            &FORMAT_PREFERENCE,
            &caps,
            |cfg, formats, channels| {
                assert_eq!(channels, 4);
                assert_eq!(formats, &[S32, S16]);
                periods.push(cfg.period_frames);
                space.buffer_errno = (cfg.period_frames > 256).then_some(errno);
                choose_format(&mut space, "hw:Test", cfg, formats, channels, String::new)
            },
        )
        .unwrap();
        if errno == libc::EINVAL {
            assert_eq!(result.unwrap(), (S32, RateRatio::ONE));
            assert_eq!(periods, [1024, 256]);
        } else {
            assert!(matches!(result, Err(AlsaError::Alsa(e)) if e.errno() == errno));
            assert_eq!(periods, [1024]);
        }
    }
}

//! All encoder and decoder state is constructed before the pipeline is published.
use audivane_live_codec::{Opus, aptx::Aptx, lc3::Lc3, ldac::Ldac, sbc::Sbc};
use audivane_protocol::{CodecConfig, LiveCodec};

/// Prepare both codecs before sizing the downstream stages, so any
/// difference in their delay can be handled on the original sample grid.
#[derive(Default)]
pub(super) struct PreparedCodec {
    pub stage: Option<RoundTrip>,
    pub pad: usize,
}

impl PreparedCodec {
    pub(super) fn new(
        spec: &super::ChainSpec,
        period: Option<usize>,
    ) -> Result<Self, super::ChainError> {
        use super::ChainError;
        let Some(config) = spec.config.codec.filter(|c| c.enabled) else {
            return Ok(Self::default());
        };
        config.validate().map_err(ChainError::Codec)?;
        if spec.sample_rate != 48_000 || spec.channels != 2 {
            return Err(ChainError::Codec(
                "Live codecs require 48 kHz stereo".into(),
            ));
        }
        let stage = RoundTrip::new(config, period).map_err(ChainError::Codec)?;
        Ok(Self {
            stage: Some(stage),
            pad: 0,
        })
    }

    pub(super) fn align(a: &mut Self, b: &mut Self) {
        let left = a.stage.as_ref().map_or(0, RoundTrip::latency_frames);
        let right = b.stage.as_ref().map_or(0, RoundTrip::latency_frames);
        a.pad = right.saturating_sub(left);
        b.pad = left.saturating_sub(right);
    }
}

pub(super) enum RoundTrip {
    Opus(Box<Opus>),
    Lc3(Box<Lc3>),
    Sbc(Box<Sbc>),
    Aptx(Box<Aptx>),
    Ldac(Box<Ldac>),
    Pcm16,
    #[cfg(target_os = "linux")]
    Worker(Box<audivane_live_codec::worker::Worker>),
}

impl RoundTrip {
    pub(super) fn new(c: CodecConfig, period: Option<usize>) -> Result<Self, String> {
        Ok(match c.kind {
            LiveCodec::Opus => Self::Opus(Box::new(Opus::new(c.kbps)?)),
            LiveCodec::Lc3 => Self::Lc3(Box::new(Lc3::new(c.kbps)?)),
            LiveCodec::Sbc => Self::Sbc(Box::new(Sbc::new(c.kbps)?)),
            LiveCodec::Aptx | LiveCodec::AptxHd => Self::Aptx(Box::new(Aptx::new(c.kbps)?)),
            LiveCodec::Ldac => Self::Ldac(Box::new(Ldac::new(c.kbps)?)),
            LiveCodec::Pcm16 => Self::Pcm16,
            LiveCodec::Aac | LiveCodec::Mp3 | LiveCodec::Mp2 | LiveCodec::OggVorbis => {
                #[cfg(target_os = "linux")]
                {
                    let id = c.kind.worker_id().expect("worker codec");
                    use audivane_live_codec::worker::Worker;
                    let worker = match period {
                        Some(q) => Worker::with_period(id, c.kbps, q)?,
                        None => Worker::new(id, c.kbps)?,
                    };
                    Self::Worker(Box::new(worker))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = period;
                    return Err("This codec requires the desktop codec bundle".into());
                }
            }
        })
    }

    pub(super) fn latency_frames(&self) -> usize {
        match self {
            Self::Opus(c) => c.latency_frames(),
            #[cfg(target_os = "linux")]
            Self::Worker(c) => c.latency_frames(),
            Self::Lc3(c) => c.latency_frames(),
            Self::Sbc(c) => c.latency_frames(),
            Self::Aptx(c) => c.latency_frames(),
            Self::Ldac(c) => c.latency_frames(),
            Self::Pcm16 => 0,
        }
    }

    pub(super) fn reset(&mut self) {
        match self {
            Self::Opus(c) => c.reset(),
            #[cfg(target_os = "linux")]
            Self::Worker(c) => c.reset(),
            Self::Lc3(c) => c.reset(),
            Self::Sbc(c) => c.reset(),
            Self::Aptx(c) => c.reset(),
            Self::Ldac(c) => c.reset(),
            Self::Pcm16 => (),
        }
    }

    pub(super) fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        match self {
            Self::Opus(c) => c.process(left, right),
            #[cfg(target_os = "linux")]
            Self::Worker(c) => c.process(left, right),
            Self::Lc3(c) => c.process(left, right),
            Self::Sbc(c) => c.process(left, right),
            Self::Aptx(c) => c.process(left, right),
            Self::Ldac(c) => c.process(left, right),
            Self::Pcm16 => {
                for sample in left.iter_mut().chain(right) {
                    if !sample.is_finite() {
                        return false;
                    }
                    *sample = (*sample * 32768.).round_ties_even().clamp(-32768., 32767.) / 32768.;
                }
                true
            }
        }
    }
}

/// Capability probe for the control thread. The audio callback never opens
/// the library, waits for packets, or resolves symbols.
pub fn codec_workers_available() -> bool {
    #[cfg(target_os = "linux")]
    return audivane_live_codec::worker::available();
    #[cfg(not(target_os = "linux"))]
    false
}

impl super::Chain {
    /// Opt in to worker backpressure on a private file renderer. A live
    /// pipeline must never switch to blocking playout.
    pub fn prepare_file_codec(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(RoundTrip::Worker(worker)) = &mut self.pipeline.codec {
            worker.set_offline();
        }
    }
}

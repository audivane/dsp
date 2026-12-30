//! Controlled, unequal faults inside a single block on a nonzero grid phase.

use super::*;
use crate::chain::{AbChain, Side};
use crate::level::ab_level::AbLevel;
use crate::level::gain::StereoGainRamp;
use crate::upsampling::resample::ManualConfig;
use audivane_protocol::{ChainConfig, DitherKind, LimiterMode, RateTarget, TapsUnit};

struct FailAfter {
    remaining: usize,
    valid: usize,
    reason: Fault,
    failed: bool,
}

impl Stage for FailAfter {
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.valid = self.remaining.min(chans[0].len());
        self.remaining -= self.valid;
        self.failed = self.valid < chans[0].len();
    }

    fn reset(&mut self) {
        self.failed = false;
    }
}

impl FailAfter {
    fn stage(remaining: usize, reason: Fault) -> Speaker {
        Speaker {
            model: Box::new(Self {
                remaining,
                valid: 0,
                reason,
                failed: false,
            }),
            single_driver: false,
            drive: 1.,
            trim: 1.,
        }
    }
}

impl Pressure for FailAfter {
    fn peak(&self) -> f64 {
        1.
    }
    fn has_destination(&self) -> bool {
        false
    }
    fn ir_tail_frames(&self) -> usize {
        0
    }
    fn fault(&self) -> Option<Fault> {
        self.failed.then_some(self.reason)
    }
    fn valid_frames(&self) -> usize {
        self.valid
    }
}

#[test]
fn earlier_speaker_fault_cuts_both_quantizers_and_limiter_on_the_current_grid() {
    let mut config = ChainConfig::neutral();
    config.upsampler = ManualConfig {
        target: RateTarget::Rate(44_100),
        taps: 64,
        taps_unit: TapsUnit::Input,
        cutoff: 0.95,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    config.limiter.mode = LimiterMode::Limit;
    config.output.dither = DitherKind::Tpdf;
    let a = ChainSpec {
        config,
        sample_rate: 48_000,
        channels: 2,
        max_block: 512,
        irs: None,
    };
    let mut b = a.clone();
    b.config.output.bits = 16;
    b.config.output.dither = DitherKind::Shaped;
    for side in [Side::A, Side::B] {
        let mut pair = AbChain::new(a.clone(), b.clone(), AbLevel::fixed(0.)).unwrap();
        pair.select(side, 0);
        let mut gain = StereoGainRamp::unity(pair.output_rate());
        let mut out = [0; 1024];
        let mut tap = [0.; 1024];
        pair.process_f32(&[0.25; 1024], &mut out);
        let pos = pair.input_pos();
        let valid = (1..100)
            .find(|&n| pair.ratio().frames_out(pos, n) != pair.ratio().frames_out(0, n))
            .unwrap();
        let prefix = 2 * pair.output_frames(valid);
        let end = 2 * pair.output_frames(256);
        pair.a.speaker = Some(FailAfter::stage(150, Fault::NonfiniteOutput));
        pair.b.speaker = Some(FailAfter::stage(valid, Fault::PeakExceeded));
        out.fill(1);
        tap.fill(1.);
        pair.process_f32_with_gain_tapped(&[0.25; 512], &mut out, &mut gain, Some(&mut tap));
        assert_eq!(pair.speaker_fault(), Some(Fault::PeakExceeded));
        assert!(out[..prefix].iter().all(|&x| x != 0));
        assert!(tap[..prefix].iter().all(|&x| x > 0.1));
        assert!(out[prefix..end].iter().all(|&x| x == 0));
        assert!(tap[prefix..end].iter().all(|&x| x == 0.));
        assert_eq!((out[end], tap[end]), (1, 1.));
        let next = 2 * pair.output_frames(256);
        pair.process_f32(&[0.25; 512], &mut out);
        assert!(out[..next].iter().all(|&x| x == 0));
        pair.reset();
        assert_eq!(pair.speaker_fault(), None);
    }
}

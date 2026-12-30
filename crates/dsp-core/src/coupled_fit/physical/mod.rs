//! Full offline Speaker Lab coupling. Unlike the fitted pressure model, this
//! advances a transactional amplifier/load solve at every electrical sample.
//! The solver, resamplers and propagation filters persist across file blocks.
mod profile;
mod resample;
mod speaker;
#[cfg(test)]
mod tests;

use super::{BLOCK, Fault, Fir, MAX_PROFILE_BYTES, Room, destination};
use crate::Stage;
use crate::harmonics::circuit::coupled::StereoPort;
use audivane_protocol::{CircuitModel, circuit::*};
use profile::Amplifier;
pub use profile::{PhysicalDesign, PhysicalProfile};
use resample::{DELAY, Pressure, Resampler};
use serde::Deserialize;
use speaker::{Config, Driver, Speaker, Tweeter};
use std::sync::atomic::{AtomicBool, Ordering};

// Fixed source jack volts per full scale from Speaker Lab's 8 ohm stock
// reference graphs. Do not recalibrate when the load or solver rate changes.
fn amplifier(
    profile: &PhysicalDesign,
    re: f64,
    rate: f64,
    cancel: &AtomicBool,
) -> Result<Option<Box<StereoPort>>, String> {
    let (model, peak) = match profile.amp {
        Amplifier::Ideal => return Ok(None),
        Amplifier::Ss => (CircuitModel::SsFeedback(SS_FEEDBACK_REFERENCE), 1.5),
        Amplifier::Set | Amplifier::SetTube => {
            let mut amp = SE_TRIODE_REFERENCE;
            if matches!(profile.amp, Amplifier::SetTube) {
                amp.supply.kind = SupplyKind::TubeRectifier;
            }
            amp.transformer.primary_h = profile.primary_h;
            (CircuitModel::SeTriode(amp), 2.2510250584592018)
        }
        Amplifier::Pp => (
            CircuitModel::PpPentode(PpPentodeCircuit {
                dual_mono: false,
                supply: PP_SILICON_SUPPLY,
                transformer: PP_OUTPUT_TRANSFORMER,
                screen_feed_ohm: 2200.,
            }),
            1.5355767470615553,
        ),
    };
    StereoPort::with_supply(&model, rate, peak, re, profile.shared, cancel)
        .map(|amp| Some(Box::new(amp)))
}

#[derive(Clone)]
struct Circuit {
    amp: Option<Box<StereoPort>>,
    loads: [Speaker; 2],
}

impl Circuit {
    fn step(&mut self, x: [f64; 2]) -> Result<Pressure, String> {
        let [l, r] = if let Some(amp) = &mut self.amp {
            amp.step(x, |ch, v| self.loads[ch].trial(v))?
                .map(|(_, sample, _, _)| sample)
        } else {
            [
                self.loads[0].trial(5. * x[0])?.1,
                self.loads[1].trial(5. * x[1])?.1,
            ]
        };
        self.loads[0].commit(l);
        self.loads[1].commit(r);
        Ok([l.woofer_pa, r.woofer_pa, l.tweeter_pa, r.tweeter_pa])
    }
}

/// 48 kHz stereo, post-drive samples in, coherent untrimmed pressure in Pa out.
/// Intended for file rendering only. A failed solve aborts the export.
pub struct PhysicalSpeaker {
    pub(crate) peak: f64,
    pub(crate) valid_frames: usize,
    destination: bool,
    initial: Circuit,
    circuit: Circuit,
    converter: Resampler,
    room: Option<[Fir; 2]>,
    tail: usize,
    discard: usize,
    fault: Option<Fault>,
}

impl PhysicalSpeaker {
    pub fn from_json(bytes: &[u8], cancel: &AtomicBool) -> Result<Self, String> {
        if bytes.len() > MAX_PROFILE_BYTES {
            return Err("oversized physical speaker profile".into());
        }
        Self::from_reader(bytes, cancel, |_| Ok(()))
    }

    /// Bounded streaming parse. Check the destination before settling any
    /// circuit or planning room FFTs, even for long measured responses.
    pub fn from_reader(
        input: impl std::io::Read,
        cancel: &AtomicBool,
        validate: impl FnOnce(bool) -> Result<(), String>,
    ) -> Result<Self, String> {
        let profile = PhysicalProfile::read(input, cancel)?;
        validate(profile.has_destination())?;
        profile.build(None, cancel)
    }

    pub fn has_destination(&self) -> bool {
        self.destination
    }
    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }
    /// Propagation and finite resampling support beyond the group delay.
    /// The thermal and mechanical states have no exact finite decay time.
    pub fn ir_tail_frames(&self) -> usize {
        self.tail
    }

    fn render(&mut self, left: &mut [f64], right: &mut [f64]) -> usize {
        let mut low = [[0.; BLOCK]; 2];
        let mut high = low;
        let mut valid = 0;
        for (k, (&l, &r)) in left.iter().zip(&*right).enumerate() {
            if !l.is_finite() || !r.is_finite() {
                self.fault = Some(Fault::NonfiniteInput);
                break;
            }
            if l.abs() > self.peak || r.abs() > self.peak {
                self.fault = Some(Fault::PeakExceeded);
                break;
            }
            let Ok([wl, wr, tl, tr]) = self.converter.step([l, r], |v| self.circuit.step(v)) else {
                self.fault = Some(Fault::NonfiniteOutput);
                break;
            };
            // Crop the negative-time skirts before room propagation.
            if self.discard > 0 {
                self.discard -= 1;
            } else {
                low[0][k] = wl;
                low[1][k] = wr;
                high[0][k] = tl;
                high[1][k] = tr;
            }
            valid += 1;
        }
        if valid > 0
            && let Some([woofer, tweeter]) = &mut self.room
        {
            woofer.filter(&mut low, valid);
            tweeter.filter(&mut high, valid);
        }
        for k in 0..valid {
            left[k] = low[0][k] + high[0][k];
            right[k] = low[1][k] + high[1][k];
            if !left[k].is_finite() || !right[k].is_finite() {
                self.fault = Some(Fault::NonfiniteOutput);
                return k;
            }
        }
        valid
    }
}

impl Stage for PhysicalSpeaker {
    fn latency_frames(&self) -> usize {
        DELAY
    }
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.valid_frames = 0;
        if chans.len() != 2 || chans[0].len() != chans[1].len() {
            self.fault.get_or_insert(Fault::InvalidLayout);
        }
        if self.fault.is_some() {
            for row in chans {
                row.fill(0.);
            }
            return;
        }
        let [left, right] = chans else { unreachable!() };
        for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
            let n = if self.fault.is_some() {
                0
            } else {
                self.render(l, r)
            };
            self.valid_frames += n;
            l[n..].fill(0.);
            r[n..].fill(0.);
        }
    }
    fn reset(&mut self) {
        self.circuit.clone_from(&self.initial);
        self.converter.reset();
        if let Some(filters) = &mut self.room {
            for filter in filters {
                filter.reset();
            }
        }
        self.discard = DELAY;
        self.fault = None;
        self.valid_frames = 0;
    }
}

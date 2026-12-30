//! Opt-in stereo speaker surrogate for the Speaker Lab coupled-fit-1 export.
//! Inputs are 48 kHz post-drive samples. Output is the coherent pressure sum
//! in Pa, optionally after separate diagonal room paths. No normalization,
//! clipping or automatic drain. The playback chain wraps this raw stage with
//! input drive, monitoring trim and a linked stereo ceiling.

mod fir;
mod model;
#[cfg(feature = "offline-physical-speaker")]
pub mod physical;
#[cfg(not(target_family = "wasm"))]
pub mod response;

use crate::Stage;
use crate::math::db::db_to_lin;
use fir::{BLOCK, Fir, Stereo};
use model::{Model, RawMode, State};
use serde::Deserialize;

const PRE: usize = 128;
const TAPS: usize = 16384;
/// Upper bound for the JSON coefficient export, including optional room IRs.
pub const MAX_PROFILE_BYTES: usize = 64 << 20;
/// Per-path cap on live convolution work and the histories cleared during
/// reset. Covers a 1.5 s room plus a 32768-tap destination filter.
pub const MAX_LIVE_ROOM_TAPS: usize = 131_072;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    version: String,
    rate: u32,
    peak: f64,
    fir: Quiet,
    weights: Weights,
    low: Option<Vec<f64>>,
    modes: Vec<RawMode>,
    feed: [f64; 3],
    room: Option<Room>,
    #[serde(default, deserialize_with = "destination")]
    destination: bool,
}

// Omission denotes an uncompensated export. Reject null and unknown markers
// so malformed compensation metadata can never enable a second correction.
fn destination<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match String::deserialize(d)?.as_str() {
        "neutral-roomcal" => Ok(true),
        _ => Err(serde::de::Error::custom(
            "expected neutral-roomcal destination",
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Quiet {
    woofer: Vec<f64>,
    tweeter: Vec<f64>,
    volts: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Weights {
    woofer: Vec<f64>,
    tweeter: Option<[f64; 7]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Room {
    woofer: [Vec<f64>; 2],
    tweeter: [Vec<f64>; 2],
}

/// A fault mutes both channels from the offending frame until reset.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Fault {
    InvalidLayout,
    NonfiniteInput,
    PeakExceeded,
    NonfiniteOutput,
}

pub struct CoupledFit {
    pub(crate) peak: f64,
    destination: bool,
    room_taps: [usize; 2],
    woofer_gain: f64,
    tweeter_gain: f64,
    model: Model,
    state: [State; 2],
    woofer: Fir,
    tweeter: Option<Fir>,
    volts: Fir,
    low: Option<Fir>,
    room_woofer: Option<Fir>,
    room_tweeter: Option<Fir>,
    discard: usize,
    fault: Option<Fault>,
    /// Valid prefix in the last block, for muting downstream tails and dither.
    pub(crate) valid_frames: usize,
}

impl CoupledFit {
    /// Parse a trusted coefficient export and plan all filters off the audio
    /// thread. The export includes the discrete modes and crossover taps.
    /// The Lab's original fit file alone does not contain them.
    pub fn from_json(json: &[u8]) -> Result<Self, String> {
        if json.len() > MAX_PROFILE_BYTES {
            return Err("oversized coefficient export".into());
        }
        // serde_json rejects nonfinite numbers, including exponent overflow.
        let p: Profile = serde_json::from_slice(json).map_err(|e| e.to_string())?;
        if p.version != "coupled-fit-1" || p.rate != 48000 || !(p.peak > 0.0 && p.peak <= 1.0) {
            return Err("expected coupled-fit-1 at 48 kHz with peak in (0, 1]".into());
        }
        if [&p.fir.woofer, &p.fir.tweeter, &p.fir.volts]
            .iter()
            .any(|h| h.len() != PRE + TAPS)
        {
            return Err("wrong quiet FIR length".into());
        }
        if p.low.as_ref().map(Vec::len) != p.weights.tweeter.map(|_| TAPS) {
            return Err("inconsistent crossover and tweeter".into());
        }
        if let Some(room) = &p.room
            && room
                .woofer
                .iter()
                .chain(&room.tweeter)
                .any(|h| h.is_empty() || h.len() > 576000)
        {
            return Err("expected room paths of 1 tap to 12 seconds".into());
        }
        if p.destination && p.room.is_none() {
            return Err("neutral-roomcal destination requires room paths".into());
        }
        let room_taps = p.room.as_ref().map_or([0; 2], |r| {
            [&r.woofer, &r.tweeter].map(|[l, r]| l.len().max(r.len()))
        });
        let model = Model::new(p.weights.woofer, p.weights.tweeter, p.modes, p.feed)?;
        let has_tweeter = p.low.is_some();
        let (room_woofer, room_tweeter) = match p.room {
            Some(r) => (
                Some(Fir::new(&r.woofer)),
                has_tweeter.then(|| Fir::new(&r.tweeter)),
            ),
            None => (None, None),
        };
        Ok(Self {
            peak: p.peak,
            destination: p.destination,
            room_taps,
            woofer_gain: 1.0,
            tweeter_gain: 1.0,
            model,
            state: Default::default(),
            woofer: Fir::new(&[p.fir.woofer]),
            tweeter: has_tweeter.then(|| Fir::new(&[p.fir.tweeter])),
            volts: Fir::new(&[p.fir.volts]),
            low: p.low.map(|h| Fir::new(&[h])),
            room_woofer,
            room_tweeter,
            discard: PRE,
            fault: None,
            valid_frames: 0,
        })
    }

    /// Scale each driver's pressure after its room path, leaving excitation
    /// and nonlinear state unchanged. Configure off the audio thread.
    pub fn set_driver_gains(&mut self, woofer_db: f64, tweeter_db: f64) -> Result<(), String> {
        audivane_protocol::SpeakerConfig::validate_driver_gains(woofer_db, tweeter_db)?;
        if self.tweeter.is_none() && tweeter_db != 0.0 {
            return Err("This Speaker Lab profile has no tweeter".into());
        }
        self.woofer_gain = db_to_lin(woofer_db);
        self.tweeter_gain = db_to_lin(tweeter_db);
        Ok(())
    }

    pub fn single_driver(&self) -> bool {
        self.tweeter.is_none()
    }

    /// Whether the exported room paths already include neutral Roomcal correction.
    pub fn has_destination(&self) -> bool {
        self.destination
    }

    /// Longer room exports remain valid for offline use.
    pub fn validate_live(&self) -> Result<(), String> {
        if self.room_taps.iter().any(|&taps| taps > MAX_LIVE_ROOM_TAPS) {
            return Err(format!(
                "live room paths allow at most {MAX_LIVE_ROOM_TAPS} taps"
            ));
        }
        Ok(())
    }

    /// Finite FIR history beyond the precursor delay. The longest route
    /// includes the voltage FIR, optional low crossover and room. Like other
    /// recursive stages, the modal states have no exact finite support.
    pub(crate) fn ir_tail_frames(&self) -> usize {
        let [woofer, tweeter] = self.room_taps.map(|n| n.saturating_sub(1));
        let after_quiet = if self.low.is_some() {
            (TAPS - 1 + woofer).max(tweeter)
        } else {
            woofer
        };
        TAPS - 1 + after_quiet
    }

    pub fn fault(&self) -> Option<Fault> {
        self.fault
    }

    /// Finish a finite source once, emitting the 128 frames still pending.
    /// The offline reference ends the excitation arrays at EOF. Simply
    /// feeding silence would keep the squared bass feature alive and leak
    /// it into the last samples via the quiet FIR precursors. Preserve the
    /// filters and driver states while ending the excitation. Reset before
    /// the next independent source.
    pub fn drain(&mut self, output: &mut [[f64; PRE]; 2]) {
        for state in &mut self.state {
            state.stop_excitation();
        }
        output.fill([0.0; PRE]);
        let [left, right] = output;
        self.process(&mut [left, right]);
    }

    fn render(&mut self, left: &mut [f64], right: &mut [f64]) {
        let n = left.len();
        let mut volts: Stereo = [[0.0; BLOCK]; 2];
        let mut woofer = volts;
        let mut tweeter = volts;
        let mut channels = [left, right];
        for ch in 0..2 {
            for (k, &x) in channels[ch].iter().enumerate() {
                volts[ch][k] = x;
                (woofer[ch][k], tweeter[ch][k]) = self.model.excite(&mut self.state[ch], x);
            }
        }
        self.woofer.filter(&mut woofer, n);
        if let Some(filter) = &mut self.tweeter {
            filter.filter(&mut tweeter, n);
        }
        self.volts.filter(&mut volts, n);

        // Drop the negative-time prefix of all three FIR results *before*
        // advancing the crossover, driver or room, as in the offline crop.
        let skip = n.min(self.discard);
        self.discard -= skip;
        for row in volts.iter_mut().chain(&mut woofer) {
            row[..skip].fill(0.0);
        }
        if self.tweeter.is_some() {
            for row in &mut tweeter {
                row[..skip].fill(0.0);
            }
        }
        if let Some(filter) = &mut self.low {
            filter.filter(&mut volts, n);
        }
        for ch in 0..2 {
            for k in skip..n {
                woofer[ch][k] += self.model.residual(&mut self.state[ch], volts[ch][k]);
            }
        }
        if let Some(low) = &mut self.room_woofer {
            low.filter(&mut woofer, n);
        }
        if let Some(high) = &mut self.room_tweeter {
            high.filter(&mut tweeter, n);
        }
        if self.tweeter.is_some() {
            for (ch, row) in channels.iter_mut().enumerate() {
                for (k, sample) in row.iter_mut().enumerate() {
                    *sample = self.woofer_gain * woofer[ch][k] + self.tweeter_gain * tweeter[ch][k];
                }
            }
        } else {
            for (ch, row) in channels.iter_mut().enumerate() {
                for (sample, pressure) in row.iter_mut().zip(&woofer[ch]) {
                    *sample = self.woofer_gain * pressure;
                }
            }
        }
    }
}

impl Stage for CoupledFit {
    fn latency_frames(&self) -> usize {
        PRE
    }

    fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.valid_frames = 0;
        let [left, right] = chans else {
            self.fault.get_or_insert(Fault::InvalidLayout);
            for row in chans {
                row.fill(0.0);
            }
            return;
        };
        if left.len() != right.len() {
            self.fault.get_or_insert(Fault::InvalidLayout);
            left.fill(0.0);
            right.fill(0.0);
            return;
        }
        for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
            let mut valid = 0;
            if self.fault.is_none() {
                for (&a, &b) in l.iter().zip(&*r) {
                    if !a.is_finite() || !b.is_finite() {
                        self.fault = Some(Fault::NonfiniteInput);
                        break;
                    }
                    if a.abs() > self.peak || b.abs() > self.peak {
                        self.fault = Some(Fault::PeakExceeded);
                        break;
                    }
                    valid += 1;
                }
                if valid > 0 {
                    self.render(&mut l[..valid], &mut r[..valid]);
                    if let Some(k) = (0..valid).find(|&k| !l[k].is_finite() || !r[k].is_finite()) {
                        self.fault = Some(Fault::NonfiniteOutput);
                        valid = k;
                    }
                }
            }
            self.valid_frames += valid;
            l[valid..].fill(0.0);
            r[valid..].fill(0.0);
        }
    }

    fn reset(&mut self) {
        self.state = Default::default();
        self.discard = PRE;
        self.fault = None;
        self.valid_frames = 0;
        self.woofer.reset();
        self.volts.reset();
        for filter in self
            .tweeter
            .iter_mut()
            .chain(&mut self.low)
            .chain(&mut self.room_woofer)
            .chain(&mut self.room_tweeter)
        {
            filter.reset();
        }
    }
}

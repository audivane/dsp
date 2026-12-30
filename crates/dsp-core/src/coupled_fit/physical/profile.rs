//! Parse the immutable source before considering any export-only edits.
use super::*;

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Amplifier {
    Ideal,
    Ss,
    Set,
    SetTube,
    Pp,
}

/// Only these controls may be supplied by the editor. Driver parameters,
/// propagation, compensation and calibration always come from the source.
#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalDesign {
    pub(super) amp: Amplifier,
    pub(super) primary_h: f64,
    pub(super) shared: bool,
    pub(super) factor: usize,
    scales: [f64; 5],
    crossover_hz: f64,
    tweeter: Tweeter,
}

impl PhysicalDesign {
    fn config(self, driver: Driver) -> Config {
        Config {
            driver,
            scales: self.scales,
            crossover_hz: self.crossover_hz,
            tweeter: self.tweeter,
        }
    }

    fn validate(self, driver: &Driver) -> Result<(), String> {
        if !matches!(self.factor, 4 | 8) || !(1.0..=500.).contains(&self.primary_h) {
            return Err(
                "Expected 4x or 8x electrical rate and primary inductance from 1 to 500 H.".into(),
            );
        }
        if self.shared && matches!(self.amp, Amplifier::Ideal) {
            return Err("An ideal source has no shared supply.".into());
        }
        if self.crossover_hz == 0. && matches!(self.tweeter, Tweeter::Physical) {
            return Err("A physical tweeter needs a crossover.".into());
        }
        // Reuse the solver's driver, crossover and mechanism bounds without
        // settling the amplifier or planning potentially large room FFTs.
        Speaker::from_config(
            self.config(driver.clone()),
            48_000. * self.factor as f64,
            0.,
        )?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    version: String,
    rate: u32,
    peak: f64,
    factor: usize,
    amp: Amplifier,
    primary_h: f64,
    driver: Driver,
    scales: [f64; 5],
    crossover_hz: f64,
    tweeter: Tweeter,
    shared: bool,
    room: Option<Room>,
    #[serde(default, deserialize_with = "destination")]
    destination: bool,
}

impl Profile {
    fn design(&self) -> PhysicalDesign {
        PhysicalDesign {
            amp: self.amp,
            primary_h: self.primary_h,
            shared: self.shared,
            factor: self.factor,
            scales: self.scales,
            crossover_hz: self.crossover_hz,
            tweeter: self.tweeter,
        }
    }
}

fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Render cancelled.".into())
    } else {
        Ok(())
    }
}

/// A bounded and validated Speaker Lab source, without any running DSP state.
pub struct PhysicalProfile {
    profile: Profile,
    tail: usize,
}

impl PhysicalProfile {
    pub fn read(input: impl std::io::Read, cancel: &AtomicBool) -> Result<Self, String> {
        use std::io::{BufReader, Read};
        struct Checked<'a, R>(R, &'a AtomicBool);
        impl<R: Read> Read for Checked<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.1.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("Render cancelled."));
                }
                self.0.read(buf)
            }
        }
        check(cancel)?;
        let mut reader = BufReader::with_capacity(
            65536,
            Checked(input.take(MAX_PROFILE_BYTES as u64 + 1), cancel),
        );
        let p: Profile = serde_json::from_reader(&mut reader).map_err(|e| e.to_string())?;
        if reader.get_ref().0.limit() == 0 {
            return Err("oversized physical speaker profile".into());
        }
        drop(reader);
        if p.version != "speaker-physical-1" || p.rate != 48000 || p.peak != 1.0 {
            return Err("expected speaker-physical-1 at 48 kHz with unit peak".into());
        }
        p.design().validate(&p.driver)?;
        if p.destination && p.room.is_none() {
            return Err("neutral-roomcal destination requires room paths".into());
        }
        let mut tail = DELAY;
        if let Some(room) = &p.room {
            let mut longest = 1;
            for path in room.woofer.iter().chain(&room.tweeter) {
                if path.is_empty() || path.len() > 576000 {
                    return Err("expected room paths of 1 tap to 12 seconds".into());
                }
                longest = longest.max(path.len());
            }
            tail += longest - 1;
        }
        check(cancel)?;
        Ok(Self { profile: p, tail })
    }

    pub fn design(&self) -> PhysicalDesign {
        self.profile.design()
    }
    pub fn has_destination(&self) -> bool {
        self.profile.destination
    }
    pub fn vented(&self) -> bool {
        self.profile.driver.vented
    }

    pub fn build(
        self,
        edits: Option<PhysicalDesign>,
        cancel: &AtomicBool,
    ) -> Result<PhysicalSpeaker, String> {
        let Self { profile: p, tail } = self;
        let design = if let Some(edits) = edits {
            edits.validate(&p.driver)?;
            edits
        } else {
            p.design()
        };
        check(cancel)?;
        let rate = 48_000. * design.factor as f64;
        let amp = amplifier(&design, p.driver.re, rate, cancel)?;
        check(cancel)?;
        let config = design.config(p.driver);
        let driver = Speaker::from_config(config, rate, amp.as_ref().map_or(0., |a| a.idle_v()))?;
        let initial = Circuit {
            amp,
            loads: [driver.clone(), driver],
        };
        let room = if let Some(r) = p.room {
            let low = Fir::new(&r.woofer);
            drop(r.woofer);
            check(cancel)?;
            Some([low, Fir::new(&r.tweeter)])
        } else {
            None
        };
        check(cancel)?;
        Ok(PhysicalSpeaker {
            peak: p.peak,
            valid_frames: 0,
            destination: p.destination,
            circuit: initial.clone(),
            initial,
            converter: Resampler::new(design.factor),
            room,
            tail,
            discard: DELAY,
            fault: None,
        })
    }
}

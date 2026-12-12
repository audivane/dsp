use super::ss_feedback;

/// Times are in seconds of accumulated hot drive, observed at the DAC rate.
pub(super) const FEEDBACK_OVERLOAD_ATTACK_S: f64 = 0.001;
const FEEDBACK_OVERLOAD_ENVELOPE_MAX_S: f64 = 0.0028;
/// At silence a fully charged envelope takes 3.6 ms to cross the threshold.
/// It drains more slowly through the trough of a driven waveform.
const FEEDBACK_OVERLOAD_RELEASE: f64 = 0.5;
/// A feedback amp's own drive at its clip (0.5 dB of compression, both
/// channels driven), in the units the thresholds below read: the class AB
/// amp the budget was tuned on clips there. The Source's drive is read
/// against the amp's measured clip in these units
/// ([`SourceScale`]).
pub(crate) const FEEDBACK_CLIP_DRIVE: f64 = 1.33;
/// Sustained drive the budget acts on: 1.25 dB over the amp's clip. A
/// sine charges the envelope from about 2 dB over this, so the amp solves
/// every sample up to 3 dB over its clip on bass and midrange tones and
/// music (the owner's bar is 2 dB at Standard), a 1 kHz tone falls to the
/// floor from 3.5 dB over it, and the clip probe's drive never qualifies.
/// A modest clipping tail can qualify release with ordinary credit. Read
/// both the source and the solver input so an upstream stage's attenuation
/// cannot hide heavy drive into the rails.
const FEEDBACK_OVERDRIVE: f64 = FEEDBACK_CLIP_DRIVE * 1.154_781_984_689_458_3;
/// Drive that is budgeted at once, without the sustained envelope: 6.6 dB
/// over the amp's clip.
pub(super) const FEEDBACK_HARD_DRIVE: f64 = 2.84;
const FEEDBACK_RAIL_DRIVE: f64 = 1.2;
pub(crate) const FEEDBACK_SOURCE_FRAMES: usize = audivane_protocol::ipc::MAX_QUANTUM as usize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum OverloadDrive {
    #[default]
    None = 0,
    Stage = 1,
    Source = 2,
    Hard = 3,
}

impl OverloadDrive {
    pub(super) fn starts_limit(
        self,
        amp: &ss_feedback::FeedbackAmp,
        input: f64,
        rail: Option<[f64; 2]>,
    ) -> bool {
        let threshold = match self {
            Self::None => return false,
            Self::Stage => FEEDBACK_OVERDRIVE,
            Self::Source => FEEDBACK_RAIL_DRIVE,
            Self::Hard => return true,
        };
        amp.heavy_rail_drive(input, rail, threshold)
    }
}

/// How a wired path's input reaches its amps, for the source drive below:
/// through the Source point's gain (its headroom and a knob there) and its
/// clip at full scale, then the knob where `volume_position` puts it and
/// the amp's gain switch, read against the amp's
/// clip measured at build (at [`FEEDBACK_CLIP_DRIVE`]), so the same drive
/// at the amp reads the same whatever the Source's voltage, the input
/// gains, the knob or the gain switch. The ramps (the Source's headroom
/// and the knob) play frame by frame as the stages will play them, and with amp protection on the drive stops at the protected
/// level. A bare stage passes its input as given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SourceScale {
    pub(crate) pre: f64,
    /// The Source point's gain ramp (its headroom, and a knob there).
    pub(crate) source: Option<crate::harmonics::volume::Knob>,
    pub(crate) clip: bool,
    pub(crate) post: f64,
    /// The knob's ramp on its stage.
    pub(crate) knob: Option<crate::harmonics::volume::Knob>,
    /// The most drive amp protection lets through (unbounded without it).
    pub(crate) cap: f64,
}

impl SourceScale {
    pub(crate) const UNITY: Self = Self {
        pre: 1.0,
        source: None,
        clip: false,
        post: 1.0,
        knob: None,
        cap: f64::INFINITY,
    };

    /// `x` as the amp's drive on the next frame (the ramps stay put).
    #[inline]
    pub(crate) fn apply(self, x: f64) -> f64 {
        let mut scale = self;
        scale.step(x)
    }

    /// `x` as the amp's drive on the next frame, then the ramps one frame on.
    #[inline]
    pub(crate) fn step(&mut self, x: f64) -> f64 {
        let mut y = x * self.pre;
        if let Some(source) = &mut self.source {
            y *= source.step();
        }
        if self.clip {
            y = y.clamp(-1.0, 1.0);
        }
        y *= self.post;
        if let Some(knob) = &mut self.knob {
            y *= knob.step();
        }
        y.clamp(-self.cap, self.cap)
    }
}

/// The original drive can precede in-place upstream stages. Store only its
/// qualification bit for each frame, computed from the source prefix.
#[derive(Clone, Debug)]
pub(super) struct SourceDrive {
    pub(super) envelope: f64,
    pub(super) frames: usize,
    pub(super) qualified: [u64; FEEDBACK_SOURCE_FRAMES / 64],
}

impl SourceDrive {
    pub(super) fn prepare(
        &mut self,
        input: &[f64],
        frames: usize,
        frame_time: f64,
        scale: SourceScale,
    ) {
        debug_assert!(frames <= FEEDBACK_SOURCE_FRAMES);
        let mut scale = scale;
        self.frames = frames;
        for (word, start) in self.qualified.iter_mut().zip((0..frames).step_by(64)) {
            *word = 0;
            for frame in start..(start + 64).min(frames) {
                let qualified = observe_overload(
                    scale.step(input.get(frame).copied().unwrap_or(0.0)),
                    frame_time,
                    &mut self.envelope,
                );
                *word |= u64::from(qualified) << (frame - start);
            }
        }
    }

    pub(super) fn qualified_at(&self, frame: usize) -> bool {
        frame < self.frames && self.qualified[frame / 64] & (1 << (frame % 64)) != 0
    }
}

/// Source limit: exact to this (+12 dBFS), soft to [`LIMIT_TOP`].
pub(super) const LIMIT_KNEE: f64 = 4.0;
const LIMIT_TOP: f64 = 8.0;

/// The source's own limit (module docs, "Bounded work and the floor").
#[inline]
pub fn source_limit(x: f64) -> f64 {
    limit_source(x, 1.0)
}

#[inline]
pub(super) fn limit_source(x: f64, scale: f64) -> f64 {
    let knee = LIMIT_KNEE * scale;
    if x.abs() <= knee {
        x
    } else {
        let width = (LIMIT_TOP - LIMIT_KNEE) * scale;
        x.signum() * (knee + width * ((x.abs() - knee) / width).tanh())
    }
}

/// A circuit of any kind, settled.
/// Accumulate drive above threshold before reconstructing solver samples.
/// The rate of change scales with the distance from threshold, so a brief
/// crest stores little time and sustained drive can bridge a bass trough.
#[inline]
pub(super) fn observe_overload(input: f64, frame_time: f64, envelope: &mut f64) -> bool {
    let release = frame_time * FEEDBACK_OVERLOAD_RELEASE;
    let level = if input.is_finite() { input.abs() } else { 0.0 };
    if level > FEEDBACK_OVERDRIVE {
        let attack = (2.0 * (level / FEEDBACK_OVERDRIVE - 1.0)).min(1.0);
        *envelope = (*envelope + frame_time * attack).min(FEEDBACK_OVERLOAD_ENVELOPE_MAX_S);
    } else {
        *envelope = (*envelope - release * (1.0 - level / FEEDBACK_OVERDRIVE)).max(0.0);
    }
    *envelope >= FEEDBACK_OVERLOAD_ATTACK_S
}

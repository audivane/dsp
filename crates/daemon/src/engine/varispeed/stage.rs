//! The stage in the slot (varispeed's resampler or the key-locked stretch),
//! the commands given to it, and the multi-device schedule.

use crate::engine::tee::VsCommand;
use audivane_dsp_core::time::tempo::TempoStretch;
use audivane_dsp_core::time::varispeed::{self as vsp, Varispeed};

/// Fades around installs, retirements and gaps, milliseconds (the
/// processor's swap fade half, as the stage's own cap-drop fade).
pub const STAGE_FADE_MS: f64 = vsp::CAP_FADE_MS;

/// Commands the slot records between two stage calls for the tee's log.
const ISSUED: usize = 16;

/// The stage in the slot: varispeed's resampler (speed and pitch together)
/// or, with Keep pitch, the key-locked stretch (route B). Both have the same pull contract, envelope and cap, so the
/// slot and the driver run either the same way.
pub enum Stage {
    Core(Box<Varispeed>),
    Stretch(Box<TempoStretch>),
}

/// Forward a method both stages have.
macro_rules! both {
    ($self:ident, $s:ident => $e:expr) => {
        match $self {
            Stage::Core($s) => $e,
            Stage::Stretch($s) => $e,
        }
    };
}

impl Stage {
    pub fn is_stretch(&self) -> bool {
        matches!(self, Self::Stretch(_))
    }

    pub fn sample_rate(&self) -> u32 {
        both!(self, s => s.sample_rate())
    }

    pub fn channels(&self) -> usize {
        both!(self, s => s.channels())
    }

    pub fn max_frames(&self) -> usize {
        both!(self, s => s.max_frames())
    }

    pub fn speed(&self) -> f64 {
        both!(self, s => s.speed())
    }

    pub fn step(&self) -> audivane_dsp_core::time::adaptive::Step {
        both!(self, s => s.step())
    }

    pub fn target(&self) -> f64 {
        both!(self, s => s.target())
    }

    pub fn requested(&self) -> f64 {
        both!(self, s => s.requested())
    }

    pub fn requested_ramp_ms(&self) -> f64 {
        both!(self, s => s.requested_ramp_ms())
    }

    pub fn speed_limit(&self) -> f64 {
        both!(self, s => s.speed_limit())
    }

    pub fn ramping(&self) -> bool {
        both!(self, s => s.ramping())
    }

    /// A cap drop's fade (varispeed only: the stretch jumps).
    pub fn fading(&self) -> bool {
        match self {
            Self::Core(s) => s.fading(),
            Self::Stretch(_) => false,
        }
    }

    pub fn command_seq(&self) -> u64 {
        both!(self, s => s.command_seq())
    }

    pub fn fallbacks(&self) -> u64 {
        both!(self, s => s.fallbacks())
    }

    pub fn latency_frames(&self) -> f64 {
        both!(self, s => s.latency_frames())
    }

    pub fn latency_exact(&self) -> bool {
        both!(self, s => s.latency_exact())
    }

    pub fn tail_frames_at(&self, speed: f64) -> usize {
        both!(self, s => s.tail_frames_at(speed))
    }

    pub fn peak_until_settled(&self) -> f64 {
        both!(self, s => s.peak_until_settled())
    }

    /// The source position the next plan starts at: the core's (64.64 on
    /// the ×2 grid) or the stretch's (64.64 source frames).
    pub fn position(&self) -> u128 {
        match self {
            Self::Core(s) => s.core().accumulator().position(),
            Self::Stretch(s) => s.accumulator().position(),
        }
    }

    /// The core's position after `n` more frames (varispeed only: the
    /// stretch's commands are not logged for followers).
    pub fn position_after(&self, n: usize) -> Option<u128> {
        match self {
            Self::Core(s) => s.position_after(n),
            Self::Stretch(_) => None,
        }
    }

    pub fn set_speed(&mut self, speed: f64, ramp_ms: f64) -> Result<(), String> {
        match self {
            Self::Core(s) => s.set_speed(speed, ramp_ms).map_err(|e| e.to_string()),
            Self::Stretch(s) => s.set_speed(speed, ramp_ms).map_err(|e| e.to_string()),
        }
    }

    pub fn set_speed_limit(&mut self, max: f64) {
        both!(self, s => s.set_speed_limit(max))
    }

    /// Latch a call of `n` frames; the source frames it takes (`None`: the
    /// stage refused it).
    pub fn plan(&mut self, n: usize) -> Option<usize> {
        match self {
            Self::Core(s) => s.plan(n).ok(),
            Self::Stretch(s) => s.plan(n).ok(),
        }
    }

    pub fn process(&mut self, input: &[&[f64]], output: &mut [&mut [f64]]) {
        both!(self, s => s.process(input, output))
    }

    pub fn reset(&mut self) {
        both!(self, s => s.reset())
    }
}

/// The commands given to the stage, for the tee's command log
/// (`tee::CommandLog`): each is stamped at the next plan with the core's
/// position, where it starts. A reset supersedes everything before it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Issued {
    cmds: [(VsCommand, Option<u128>); ISSUED],
    len: usize,
    lost: bool,
}

impl Default for Issued {
    fn default() -> Self {
        Self {
            cmds: [(VsCommand::Lost, None); ISSUED],
            len: 0,
            lost: false,
        }
    }
}

impl Issued {
    pub(super) fn push(&mut self, cmd: VsCommand) {
        if self.len == ISSUED {
            self.lost = true;
            return;
        }
        self.cmds[self.len] = (cmd, None);
        self.len += 1;
    }

    pub(super) fn reset_to(&mut self, cmd: VsCommand) {
        self.len = 0;
        self.lost = false;
        self.push(cmd);
    }

    /// A command logged ahead, at core position `pos` (it applies there).
    pub(super) fn push_at(&mut self, cmd: VsCommand, pos: u128) {
        self.push(cmd);
        if let Some(c) = self.cmds[..self.len].last_mut() {
            c.1 = Some(pos);
        }
    }

    /// A call is planned at core position `pos`: what was issued before it
    /// starts there.
    pub(super) fn stamp(&mut self, pos: u128) {
        for c in &mut self.cmds[..self.len] {
            c.1.get_or_insert(pos);
        }
    }

    /// Hand out the stamped commands (in order), keeping the others.
    pub(super) fn drain(&mut self, mut f: impl FnMut(u128, VsCommand)) {
        let stamped = self.cmds[..self.len]
            .iter()
            .take_while(|c| c.1.is_some())
            .count();
        if stamped == 0 {
            return;
        }
        if self.lost {
            self.lost = false;
            f(self.cmds[0].1.unwrap_or(0), VsCommand::Lost);
        }
        for &(cmd, at) in &self.cmds[..stamped] {
            f(at.unwrap_or(0), cmd);
        }
        self.cmds.copy_within(stamped..self.len, 0);
        self.len -= stamped;
    }
}

/// `set_speed_limit` on the stage, recorded when it changed the cap.
pub(super) fn limit_stage(st: &mut Stage, issued: &mut Issued, max: f64) {
    let before = st.speed_limit();
    st.set_speed_limit(max);
    if st.speed_limit() != before {
        issued.push(VsCommand::Limit(st.speed_limit()));
    }
}

/// `set_speed` on the stage, recorded when it issued a command.
pub(super) fn speed_stage(st: &mut Stage, issued: &mut Issued, speed: f64, ramp_ms: f64) {
    let before = st.command_seq();
    if st.set_speed(speed, ramp_ms).is_ok() && st.command_seq() != before {
        issued.push(VsCommand::Speed { speed, ramp_ms });
    }
}

/// The cap as the stage clamps it (`Varispeed::set_speed_limit`).
pub(super) fn clamp_limit(max: f64) -> f64 {
    if max.is_finite() {
        max.clamp(vsp::MIN_SPEED, vsp::MAX_SPEED)
    } else {
        vsp::MAX_SPEED
    }
}

/// Commands logged ahead (multi-device): the driver's cap and speed, given
/// to the stage at the call that starts at output frame `at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Scheduled {
    pub(super) at: u64,
    pub(super) limit: Option<f64>,
    pub(super) speed: Option<(f64, f64)>,
}

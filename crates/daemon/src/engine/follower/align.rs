//! The control-side pacing of the master's alignment, a follower's lateness,
//! its command lead, and the master's compensation.

use super::controls::{FollowerControls, MAX_LAG_MS};
use super::status::{FollowerSnapshot, FollowerState};

/// The master's alignment from `current` (ms) when the followers' least source
/// slack over the last second was `least_slack_ms` (at the worst phase of the
/// clocks): when a follower had less than 1 ms ahead, enough for 2 ms, within
/// the cap. It only grows: a change steps the master's position, and every
/// follower re-acquires (muted for a few seconds). `None`: leave it.
pub fn next_alignment_ms(current: f64, least_slack_ms: f64) -> Option<f64> {
    grow_ms(current, least_slack_ms, crate::engine::tee::MAX_ALIGN_MS)
}

/// A follower's lateness from `current` (ms) once the master's alignment
/// is at its cap, by the same rule as [`next_alignment_ms`], within
/// [`MAX_LAG_MS`] (it plays unaligned).
pub fn next_lag_ms(current: f64, slack_ms: f64) -> Option<f64> {
    grow_ms(current, slack_ms, MAX_LAG_MS)
}

/// A follower's lateness from `current` (ms) when its source slack (a lower
/// bound at the clocks' worst phase) is `slack_ms`: it steps back by the
/// whole milliseconds over 2 ms of it, so it never runs short and the
/// growth rule's 1 ms never comes back; all the way when it can (aligned
/// again), else only by [`SHRINK_MIN_MS`] or more (each step is a fade: not
/// one per millisecond the bound improves by as the phase drifts). `None`:
/// leave it.
pub fn shrunk_lag_ms(current: f64, slack_ms: f64) -> Option<f64> {
    if current.is_nan() || current <= 0.0 || !slack_ms.is_finite() {
        return None;
    }
    let spare = (slack_ms - 2.0).floor();
    if spare >= current {
        Some(0.0)
    } else if spare >= SHRINK_MIN_MS {
        Some(current - spare)
    } else {
        None
    }
}

/// The least step back of a late follower that does not reach aligned, ms:
/// more than [`expected_need_ms`] and its margin can be over what it
/// measures (about 20 ms at 2048-frame periods in the sim), so the
/// lateness a follower starts at is not stepped back from in play (a
/// fade) for a few milliseconds of latency.
pub const SHRINK_MIN_MS: f64 = 30.0;

fn grow_ms(current: f64, slack_ms: f64, cap: f64) -> Option<f64> {
    if !slack_ms.is_finite() || slack_ms >= 1.0 {
        return None;
    }
    let want = (current + (2.0 - slack_ms).ceil()).clamp(0.0, cap);
    (want > current).then_some(want)
}

/// The alignment a shrink leaves for followers that need `need_ms` (the
/// most of them): the need plus [`SHRINK_MARGIN_MS`], whole ms, within the
/// cap. `None`: the need is not known.
pub fn shrunk_alignment_ms(need_ms: f64) -> Option<f64> {
    need_ms.is_finite().then(|| {
        (need_ms + SHRINK_MARGIN_MS)
            .ceil()
            .clamp(0.0, crate::engine::tee::MAX_ALIGN_MS)
    })
}

/// What a shrink of the alignment leaves the followers at their worst
/// beyond what they needed, ms: a millisecond more than the growth rule's
/// 2 ms, so a shrink is never followed by a growth.
pub const SHRINK_MARGIN_MS: f64 = 3.0;

/// What a follower needs ahead beyond its queue and a wakeup, ms: its
/// fade, its stage's reach, the USB packets and the readings' spread (the
/// sim's measured need at 128- to 1024-frame periods and ±100 ppm, 2 ms
/// under this at the most).
pub const NEED_FIXED_MS: f64 = 13.0;

/// The alignment a follower is expected to need before it is measured (ms;
/// negative: none, by that much): its queue and a wakeup
/// (`buffer_periods` + 1 periods of `period_ms`) and [`NEED_FIXED_MS`],
/// less the least source the master holds ahead of its DAC
/// (`master_lead_ms`, [`master_lead_ms`]). 2 to 15 ms above what the sim
/// measures at 128- to 1024-frame periods.
pub fn expected_need_ms(period_ms: f64, buffer_periods: u32, master_lead_ms: f64) -> f64 {
    f64::from(buffer_periods + 1) * period_ms + NEED_FIXED_MS - master_lead_ms
}

/// A follower not placed yet: neither heard nor locked (its lateness can
/// move without a step heard).
pub fn unplaced(s: &FollowerSnapshot) -> bool {
    !s.audible && s.state != FollowerState::Locked
}

/// The lateness a follower expected to need `expected_ms` of the alignment
/// starts at (ms; `None`: none): what the alignment at its cap leaves of it
/// and [`SHRINK_MARGIN_MS`], whole ms, within [`MAX_LAG_MS`].
pub fn floor_lag_ms(expected_ms: f64) -> Option<f64> {
    let cap = crate::engine::tee::MAX_ALIGN_MS;
    let lag = ((expected_ms + SHRINK_MARGIN_MS).ceil() - cap).min(MAX_LAG_MS);
    (lag > 0.0).then_some(lag)
}

/// The least source the master holds ahead of its DAC, ms, for a queue of
/// `periods` periods of `quantum_ms`: one period fewer just before it
/// wakes, less half a quantum for a late graph cycle.
pub fn master_lead_ms(quantum_ms: f64, periods: u32) -> f64 {
    (f64::from(periods) - 1.5).max(0.0) * quantum_ms
}

/// The master's command lead before any follower has measured its own,
/// ms, and the margin over the largest measured one.
pub const DEFAULT_LEAD_MS: f64 = 30.0;
pub const LEAD_MARGIN_MS: f64 = 5.0;

/// How long the followers' need for the master's compensation holds still
/// before it applies, seconds.
pub const COMP_SETTLE_S: f64 = 0.25;

/// Paces [`next_alignment_ms`]: once a second (the slack's window), and
/// not for 3 s after a change (the change reaches both DACs and the
/// window refills). It also keeps what the followers need
/// ([`Self::note_need`]) and, when that is less than the alignment, the
/// shrink that waits for silence ([`Self::shrink`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlignControl {
    /// The alignment applied, ms.
    pub ms: f64,
    next_s: f64,
    /// When it last changed.
    changed_s: f64,
    /// What the followers need, ms (`NaN`: not known): the most the
    /// alignment less their least worst slack
    /// ([`FollowerSnapshot::slack_low_ms`]) has been since their paths last
    /// changed ([`Self::forget_need`]): a high-water mark, kept through
    /// pauses, xruns, speed and chain swaps (each restarts a follower's
    /// worst slack, and the next window alone would undercut a stall seen
    /// once before it).
    pub need_ms: f64,
    /// Seconds of play the need has been measured over (a shrink waits for
    /// [`SHRINK_MEASURED_S`]), and the last measurement.
    pub measured_s: f64,
    last_need_s: f64,
    /// The shrink sent, waiting for silence, ms.
    pub pending: Option<f64>,
    /// A new master or the first follower can start from a saved alignment.
    restore_pending: bool,
}

/// The play a need is measured over before a shrink goes to it, seconds.
pub const SHRINK_MEASURED_S: f64 = 30.0;

impl Default for AlignControl {
    fn default() -> Self {
        Self {
            ms: 0.0,
            next_s: 0.0,
            changed_s: 0.0,
            need_ms: f64::NAN,
            measured_s: 0.0,
            last_need_s: f64::NAN,
            pending: None,
            restore_pending: true,
        }
    }
}

impl AlignControl {
    /// At `now_s` (any clock in seconds), with the followers' least slack:
    /// the new alignment, when it changes.
    pub fn tick(&mut self, now_s: f64, least_slack_ms: f64) -> Option<f64> {
        // (Nothing measured yet: the first window's slack is looked at as
        // soon as it is out.)
        if now_s < self.next_s || !least_slack_ms.is_finite() {
            return None;
        }
        self.next_s = now_s + 1.0;
        let want = next_alignment_ms(self.ms, least_slack_ms)?;
        self.next_s = now_s + 3.0;
        self.changed_s = now_s;
        self.ms = want;
        // (Applied at once, it drops a shrink waiting.)
        self.pending = None;
        Some(want)
    }

    /// What the followers need now (ms, the most of them; `None`: not known
    /// now, a follower is not measured, the master does not play): kept
    /// once the last change has had time to reach their slack, and through
    /// a pause, until a shrink lands or [`Self::forget_need`].
    pub fn note_need(&mut self, now_s: f64, need_ms: Option<f64>) {
        let measured = now_s >= self.changed_s + 3.0;
        match need_ms.filter(|n| n.is_finite() && measured) {
            Some(n) => {
                self.need_ms = if self.need_ms.is_nan() {
                    n
                } else {
                    self.need_ms.max(n)
                };
                // (Ticks a second apart; a gap is a pause, not play.)
                if self.last_need_s.is_finite() {
                    self.measured_s += (now_s - self.last_need_s).clamp(0.0, 2.0);
                }
                self.last_need_s = now_s;
            }
            None => self.last_need_s = f64::NAN,
        }
    }

    /// While the need is not measured (a fresh pair, new paths): the
    /// alignment the followers are expected to need (`expected_ms`,
    /// [`expected_need_ms`]) plus [`SHRINK_MARGIN_MS`], when that is more
    /// than it has, so a follower is placed with the source it needs and
    /// never grows into it while heard. Only up: the shrink takes it down
    /// to the measured need in silence. A positive estimate takes priority
    /// over the saved alignment at startup.
    pub fn floor(&mut self, now_s: f64, expected_ms: Option<f64>) -> Option<f64> {
        if !self.need_ms.is_nan() {
            return None;
        }
        let want = shrunk_alignment_ms(expected_ms?)?;
        if want > 0.0 {
            self.restore_pending = false;
        }
        if want <= self.ms {
            return None;
        }
        self.ms = want;
        self.changed_s = now_s;
        self.next_s = now_s + 3.0;
        self.pending = None;
        Some(want)
    }

    /// The followers' paths changed (one added or removed, a chain, a
    /// period, the quantum): what they needed is not known any more.
    pub fn forget_need(&mut self) {
        self.need_ms = f64::NAN;
        self.measured_s = 0.0;
        self.last_need_s = f64::NAN;
    }

    /// The shrink to send when it changes (`Some((ms, quiet))`): to what the
    /// followers need plus [`SHRINK_MARGIN_MS`], at the next silence
    /// (`quiet`), when that is at least a millisecond under the alignment;
    /// or the alignment itself, at once (not `quiet`), to drop a shrink
    /// waiting that the need no longer allows. `allowed`: no follower plays
    /// late (the alignment is at its cap then).
    pub fn shrink(&mut self, now_s: f64, allowed: bool) -> Option<(f64, bool)> {
        let target = shrunk_alignment_ms(self.need_ms).filter(|t| {
            allowed
                && self.measured_s >= SHRINK_MEASURED_S
                && now_s >= self.changed_s + 3.0
                && *t + 1.0 <= self.ms
        });
        match (target, self.pending) {
            (Some(t), p) if p != Some(t) => {
                self.pending = Some(t);
                Some((t, true))
            }
            (None, Some(_)) => {
                self.pending = None;
                Some((self.ms, false))
            }
            _ => None,
        }
    }

    /// The alignment the RT side applies is `applied_ms`: a shrink that
    /// waited has landed (true). The followers re-measure from there.
    pub fn landed(&mut self, now_s: f64, applied_ms: f64) -> bool {
        if self.pending != Some(applied_ms) {
            return false;
        }
        self.pending = None;
        self.ms = applied_ms;
        self.changed_s = now_s;
        self.next_s = now_s + 3.0;
        // (The need is the alignment less the slack: the step moves both,
        // so the high-water mark holds.)
        true
    }

    /// At its cap, and the last change has had time to reach the
    /// followers' slack (what a follower still lacks is real).
    pub fn settled_at_cap(&self, now_s: f64) -> bool {
        self.ms >= crate::engine::tee::MAX_ALIGN_MS && now_s >= self.changed_s + 3.0
    }

    /// No follower: no alignment.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Reconsider the saved alignment when a device starts a new path.
    pub fn restart_restore(&mut self) {
        self.forget_need();
        self.restore_pending = true;
    }

    /// Use the saved alignment once per start if the estimate did not set
    /// a floor. Any decrease from the current delay still waits for silence.
    pub fn restore(&mut self, now_s: f64, remembered: impl FnOnce() -> Option<f64>) -> Option<f64> {
        if !std::mem::take(&mut self.restore_pending) {
            return None;
        }
        let ms = remembered().filter(|ms| ms.is_finite())?;
        let ms = ms.min(crate::engine::tee::MAX_ALIGN_MS);
        if ms <= self.ms {
            return None;
        }
        self.ms = ms;
        self.changed_s = now_s;
        self.next_s = now_s + 3.0;
        Some(self.ms)
    }

    /// Why the alignment may still move at `now_s` with the followers'
    /// least slack (`None`: it holds): it changed less than 3 s ago (the
    /// followers re-acquire and the slack window refills), or a follower
    /// is short of source and the next tick grows it.
    pub fn settling(&self, now_s: f64, least_slack_ms: f64) -> Option<String> {
        if self.ms > 0.0 && now_s < self.changed_s + 3.0 {
            return Some(format!(
                "the master's alignment changed {:.1} s ago",
                (now_s - self.changed_s).max(0.0)
            ));
        }
        next_alignment_ms(self.ms, least_slack_ms)
            .map(|ms| format!("a follower is short of source: the alignment grows to {ms} ms"))
    }
}

/// Paces [`next_lag_ms`] and [`shrunk_lag_ms`] for one follower as
/// [`AlignControl`] paces the alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LagControl {
    next_s: f64,
}

impl LagControl {
    /// At `now_s`: the follower's new lateness (set on `c`), when it
    /// changes. It grows only with the master's alignment at its cap
    /// (`at_cap`), and steps back whenever the follower has the source to.
    pub fn tick(
        &mut self,
        now_s: f64,
        s: &FollowerSnapshot,
        c: &FollowerControls,
        at_cap: bool,
    ) -> Option<f64> {
        if now_s < self.next_s {
            return None;
        }
        self.next_s = now_s + 1.0;
        if !matches!(s.state, FollowerState::Acquiring | FollowerState::Locked) {
            return None;
        }
        let grown = if at_cap {
            next_lag_ms(c.lag_ms(), s.slack_ms)
        } else {
            None
        };
        let lag = grown.or_else(|| shrunk_lag_ms(c.lag_ms(), s.slack_ms))?;
        c.set_lag_ms(lag);
        self.next_s = now_s + 3.0;
        Some(lag)
    }
}

/// The master's command lead one follower needs (ms), when it plays: its
/// measured lead plus [`LEAD_MARGIN_MS`], or [`DEFAULT_LEAD_MS`] before it
/// has measured one.
pub fn lead_needed_ms(s: &FollowerSnapshot) -> Option<f64> {
    if !matches!(s.state, FollowerState::Acquiring | FollowerState::Locked) {
        return None;
    }
    let ms = if s.lead_ms.is_finite() {
        (s.lead_ms.max(0.0) + LEAD_MARGIN_MS).ceil()
    } else {
        DEFAULT_LEAD_MS
    };
    Some(ms.min(crate::engine::tee::MAX_LEAD_MS))
}

/// The compensation the master needs for `followers` (state, chain
/// latency in graph frames): how much longer the longest playing one's
/// chain is than the master's (`master_chain_graph`), never below 0.
/// `None` (hold what applies) while the master is not mapped or a follower
/// is opening (it may play a longer chain in a moment); a lost or stopped
/// one needs nothing, so with none playing the master settles to 0.
pub fn comp_need_of(
    followers: impl IntoIterator<Item = (FollowerState, f64)>,
    master_chain_graph: f64,
) -> Option<f64> {
    if !master_chain_graph.is_finite() {
        return None;
    }
    let mut need = 0.0f64;
    for (state, chain) in followers {
        match state {
            FollowerState::Opening => return None,
            FollowerState::Acquiring | FollowerState::Locked if chain.is_finite() => {
                need = need.max(chain - master_chain_graph);
            }
            _ => {}
        }
    }
    Some(need)
}

/// What followers in `snaps` need of the master's alignment `align_ms`
/// (ms of source at the graph rate, as the alignment): the most of
/// [`need_ms_of`] over those that play. `None` while one that plays has not
/// measured it at 1× or faster, or one is opening.
pub fn need_of(snaps: impl IntoIterator<Item = FollowerSnapshot>, align_ms: f64) -> Option<f64> {
    let mut need: Option<f64> = None;
    for s in snaps {
        match s.state {
            FollowerState::Opening => return None,
            FollowerState::Acquiring | FollowerState::Locked => {
                let n = need_ms_of(&s, align_ms)?;
                need = Some(need.map_or(n, |m: f64| m.max(n)));
            }
            _ => {}
        }
    }
    need
}

/// What one follower needs of the alignment `align_ms`, in the
/// alignment's unit (ms of source at the graph rate): the alignment less
/// its worst slack in source (its playback ms times the speed it was
/// measured at). `None` before it is measured, or when it was measured
/// slower than 1×: a playback queue holds fewer source frames then, so the
/// need comes out short of what 1× needs (a shrink to it would starve on a
/// resume at 1×). Faster speeds count (they need more).
pub fn need_ms_of(s: &FollowerSnapshot, align_ms: f64) -> Option<f64> {
    let v = s.slack_speed;
    (s.slack_low_ms.is_finite() && v.is_finite() && v >= 1.0 - 1e-9)
        .then_some(align_ms - s.slack_low_ms * v)
}

/// Paces the master's chain compensation ([`TeeHost::set_comp_frames`](crate::engine::tee::TeeHost::set_comp_frames)):
/// what the followers that play need (the longest chain's lead over the
/// master's, graph frames) applies once it has held still for
/// [`COMP_SETTLE_S`] (a chain edit swaps the devices a little apart).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CompControl {
    /// The compensation applied, graph frames.
    pub frames: usize,
    want: usize,
    since_s: f64,
}

impl CompControl {
    /// At `now_s`, with `need` (graph frames, `None`: nothing known): the
    /// new compensation when it changes, within `cap`.
    pub fn tick(&mut self, now_s: f64, need: Option<f64>, cap: usize) -> Option<usize> {
        let want = need.map_or(self.frames, |n| (n.max(0.0).ceil() as usize).min(cap));
        if want != self.want {
            self.want = want;
            self.since_s = now_s;
        }
        if want == self.frames || now_s - self.since_s < COMP_SETTLE_S {
            return None;
        }
        self.frames = want;
        Some(want)
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the compensation moves for `need` (as [`Self::tick`] would
    /// take it, within `cap`).
    pub fn settling(&self, need: Option<f64>, cap: usize) -> bool {
        let want = need.map_or(self.frames, |n| (n.max(0.0).ceil() as usize).min(cap));
        want != self.frames || self.want != self.frames
    }
}

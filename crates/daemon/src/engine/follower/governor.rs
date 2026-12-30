//! The follower's same-DAC solver fallback. Each follower has its own
//! device period and its own window of stage timing.

use super::status::{FollowerStatus, PeriodTiming};
use super::swaps::PlaybackIdentity;
use crate::control::overload::MIN_STAGE_LOAD;
use crate::control::overload::class_ab::{self, CapGovernor, CapLanding};
use audivane_protocol::ipc::ClassAbWorkCap;
use std::collections::VecDeque;
use std::time::Instant;

const WINDOW: usize = 10;
const LOADED: usize = 8;

#[derive(Clone, Copy, Debug)]
struct Pressure {
    late: bool,
    class_ab_hot: Option<bool>,
}

impl Pressure {
    fn class_ab(timing: Option<PeriodTiming>, missed: bool) -> Option<Self> {
        let late = missed || timing.is_some_and(|t| t.load >= 1.0);
        (timing.is_some() || missed).then(|| Self {
            late,
            class_ab_hot: timing.filter(|_| late).map(|t| class_ab::hot(t.stages)),
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct SolverGovernor {
    window: VecDeque<Pressure>,
    identity: PlaybackIdentity,
    circuit_hot: bool,
    empty_polls: usize,
    state: State,
    cap: CapGovernor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum State {
    #[default]
    Requested,
    Pending(u32),
    Applied,
    Refused,
}

impl SolverGovernor {
    pub(super) fn state(&mut self, identity: PlaybackIdentity) -> &mut State {
        if self.identity != identity {
            *self = Self {
                identity,
                ..Self::default()
            };
        }
        &mut self.state
    }

    pub(super) fn class_ab_step(
        &mut self,
        identity: PlaybackIdentity,
        status: &FollowerStatus,
        timing: Option<PeriodTiming>,
        missed: bool,
    ) -> bool {
        let landing = CapLanding::follower(identity.bits());
        let feedback = status.class_ab_cap.feedback(landing);
        let pressure = Pressure::class_ab(timing, missed);
        // A re-prime poll cannot advance recovery. Misses with no render
        // timing are pressure evidence, but identify no hot stage.
        let clean = timing.is_some() && pressure.is_some_and(|p| p.class_ab_hot != Some(true));
        let now = Instant::now();
        let recover = self.cap.observe(feedback, clean, now);
        let Some(mode) = self.cap.current(landing) else {
            return false;
        };
        let next = if recover {
            Some(ClassAbWorkCap::Extended)
        } else if !self.cap.waiting(landing)
            && mode == ClassAbWorkCap::Extended
            && self.class_ab_pressured(pressure)
        {
            Some(ClassAbWorkCap::Reduced)
        } else {
            None
        };
        if let Some(mode) = next {
            self.cap.requested(landing, mode, now);
            self.window.clear();
            self.circuit_hot = false;
            self.empty_polls = 0;
            status.class_ab_cap.request(landing, mode);
        }
        true
    }

    fn class_ab_pressured(&mut self, pressure: Option<Pressure>) -> bool {
        let Some(pressure) = pressure else {
            self.note_empty_poll();
            return false;
        };
        self.empty_polls = 0;
        if !self.record_pressure(pressure) {
            return false;
        }
        // Transport misses count toward pressure but cannot identify its
        // cause. Use only timed, late polls still in the current window.
        let evidence = self.window.iter().filter_map(|poll| poll.class_ab_hot);
        let hot = evidence.clone().filter(|&hot| hot).count();
        2 * hot > evidence.count()
    }

    pub(super) fn pressured(&mut self, timing: Option<PeriodTiming>, missed: bool) -> bool {
        if let Some(timing) = timing {
            self.circuit_hot = !timing.reduced
                && timing.stages.circuit >= MIN_STAGE_LOAD
                && timing.stages.circuit >= timing.stages.upsampler;
        } else if !missed {
            self.note_empty_poll();
            return false;
        }
        self.empty_polls = 0;
        let late = self.circuit_hot && (missed || timing.is_some_and(|t| t.load >= 1.0));
        self.record_pressure(Pressure {
            late,
            class_ab_hot: None,
        })
    }

    fn note_empty_poll(&mut self) {
        self.empty_polls += 1;
        if self.empty_polls >= WINDOW {
            self.window.clear();
            self.circuit_hot = false;
            self.empty_polls = 0;
        }
    }

    fn record_pressure(&mut self, pressure: Pressure) -> bool {
        if self.window.len() == WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(pressure);
        self.window.iter().filter(|poll| poll.late).count() >= LOADED
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::StageLoad;

    #[test]
    fn missed_pcm_accumulates_pressure_through_restart_gaps() {
        let mut governor = SolverGovernor::default();
        let before_restart = PeriodTiming {
            load: 0.92,
            stages: StageLoad {
                upsampler: 0.05,
                circuit: 0.78,
                class_ab: 0.0,
            },
            reduced: false,
        };
        // The rendered block fits nominally, but PCM misses its write.
        assert!(!governor.pressured(Some(before_restart), true));
        for count in 2..=LOADED {
            // A period consumed while re-priming supplies no render sample.
            // Those polls leave the evidence from successive restarts intact.
            assert!(!governor.pressured(None, false));
            assert_eq!(governor.pressured(None, true), count == LOADED);
        }

        // Loss of PCM alone is insufficient after a new open or config.
        governor.state(PlaybackIdentity { open: 2, config: 1 });
        for _ in 0..WINDOW {
            assert!(!governor.pressured(None, true));
        }
    }

    #[test]
    fn hot_follower_caps_its_own_open_and_recovers_after_quiet_periods() {
        let mut governor = SolverGovernor::default();
        let status = FollowerStatus::default();
        let other_output = FollowerStatus::default();
        let identity = PlaybackIdentity { open: 1, config: 2 };
        let landing = CapLanding::follower(identity.bits());
        governor.state(identity);
        let hot = PeriodTiming {
            load: 1.05,
            stages: StageLoad {
                circuit: 0.9,
                class_ab: 0.82,
                upsampler: 0.05,
            },
            reduced: false,
        };
        let quiet = PeriodTiming { load: 0.6, ..hot };
        for poll in 1..=LOADED {
            status
                .class_ab_cap
                .rendered(landing, ClassAbWorkCap::Extended, true);
            assert!(governor.class_ab_step(identity, &status, Some(hot), false));
            let expected = if poll == LOADED {
                ClassAbWorkCap::Reduced
            } else {
                ClassAbWorkCap::Extended
            };
            assert_eq!(status.class_ab_cap.desired(landing), expected);
        }
        assert_eq!(
            other_output.class_ab_cap.desired(landing),
            ClassAbWorkCap::Extended
        );
        let reopened = CapLanding::follower(PlaybackIdentity { open: 2, config: 2 }.bits());
        assert_eq!(
            status.class_ab_cap.desired(reopened),
            ClassAbWorkCap::Extended
        );
        for _ in 0..60 {
            status
                .class_ab_cap
                .rendered(landing, ClassAbWorkCap::Reduced, false);
            governor.class_ab_step(identity, &status, Some(quiet), true);
            assert_eq!(
                status.class_ab_cap.desired(landing),
                ClassAbWorkCap::Reduced
            );
        }
        for _ in 0..29 {
            status
                .class_ab_cap
                .rendered(landing, ClassAbWorkCap::Reduced, false);
            governor.class_ab_step(identity, &status, Some(quiet), false);
            assert_eq!(
                status.class_ab_cap.desired(landing),
                ClassAbWorkCap::Reduced
            );
        }
        status
            .class_ab_cap
            .rendered(landing, ClassAbWorkCap::Reduced, false);
        governor.class_ab_step(identity, &status, Some(quiet), false);
        assert_eq!(
            status.class_ab_cap.desired(landing),
            ClassAbWorkCap::Extended
        );
    }

    #[test]
    fn class_ab_regression_transport_misses_need_fresh_attribution() {
        let mut governor = SolverGovernor::default();
        let status = FollowerStatus::default();
        let identity = PlaybackIdentity { open: 1, config: 3 };
        let landing = CapLanding::follower(identity.bits());
        governor.state(identity);
        status
            .class_ab_cap
            .rendered(landing, ClassAbWorkCap::Extended, false);
        governor.class_ab_step(
            identity,
            &status,
            Some(PeriodTiming {
                load: 0.5,
                stages: StageLoad {
                    upsampler: 0.02,
                    circuit: 0.2,
                    class_ab: 0.2,
                },
                reduced: false,
            }),
            false,
        );
        for _ in 0..LOADED {
            governor.class_ab_step(identity, &status, None, true);
        }
        assert_eq!(
            status.class_ab_cap.desired(landing),
            ClassAbWorkCap::Extended
        );

        // Measured render pressure can still combine with PCM restart gaps.
        status
            .class_ab_cap
            .rendered(landing, ClassAbWorkCap::Extended, true);
        governor.class_ab_step(
            identity,
            &status,
            Some(PeriodTiming {
                load: 0.92,
                stages: StageLoad {
                    upsampler: 0.05,
                    circuit: 0.8,
                    class_ab: 0.75,
                },
                reduced: false,
            }),
            true,
        );
        assert_eq!(
            status.class_ab_cap.desired(landing),
            ClassAbWorkCap::Reduced
        );
    }

    #[test]
    fn class_ab_reprime_polls_do_not_displace_late_evidence() {
        let mut governor = SolverGovernor::default();
        let status = FollowerStatus::default();
        let identity = PlaybackIdentity { open: 1, config: 3 };
        let landing = CapLanding::follower(identity.bits());
        governor.state(identity);
        let hot = PeriodTiming {
            load: 1.1,
            stages: StageLoad {
                upsampler: 0.02,
                circuit: 0.85,
                class_ab: 0.8,
            },
            reduced: false,
        };
        for poll in 1..=LOADED {
            status
                .class_ab_cap
                .rendered(landing, ClassAbWorkCap::Extended, false);
            governor.class_ab_step(identity, &status, Some(hot), true);
            if poll < LOADED {
                assert_eq!(
                    status.class_ab_cap.desired(landing),
                    ClassAbWorkCap::Extended
                );
                if poll % 2 == 0 {
                    governor.class_ab_step(identity, &status, None, false);
                    assert_eq!(
                        status.class_ab_cap.desired(landing),
                        ClassAbWorkCap::Extended
                    );
                }
            }
        }
        assert_eq!(
            status.class_ab_cap.desired(landing),
            ClassAbWorkCap::Reduced
        );
    }
}

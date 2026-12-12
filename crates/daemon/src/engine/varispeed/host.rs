//! The control side: builds a stage for the running graph rate (off the RT
//! thread) and sends it, or retires it.

use super::rt::VarispeedRtCmd;
use audivane_dsp_core::time::tempo::{TempoSpec, TempoStretch};
use audivane_dsp_core::time::varispeed::{self as vsp, Varispeed, VarispeedSpec};

pub struct VarispeedHost {
    tx: Option<rtrb::Producer<VarispeedRtCmd>>,
    channels: usize,
    enabled: bool,
    /// The rate the last stage sent was built for (cleared only once its
    /// retirement is queued).
    built_rate: Option<u32>,
    /// A retirement the full queue refused: sent again at the next call
    /// or [`Self::reconcile`].
    pending_disable: bool,
    /// An install the full queue refused: built again at the next call or
    /// [`Self::reconcile`].
    pending_install: bool,
    /// The overload fallback holds the stage off (the request is kept).
    held_off: bool,
    /// Keep pitch: the stage built is the stretch.
    keep_pitch: bool,
    /// The kind of the last stage sent (the stretch: true).
    built_stretch: bool,
    /// Why the last build was refused (budget, design).
    pub last_error: Option<String>,
}

impl VarispeedHost {
    /// Error string returned when the RT command ring is temporarily full and
    /// the install or retirement is queued for the reaper to retry.
    pub const QUEUE_FULL_ERR: &'static str = "varispeed: the RT queue is full";

    /// A host with no RT slot (tests and tools that run no stage).
    pub fn detached() -> Self {
        Self {
            tx: None,
            channels: 0,
            enabled: false,
            built_rate: None,
            pending_disable: false,
            pending_install: false,
            held_off: false,
            keep_pitch: false,
            built_stretch: false,
            last_error: None,
        }
    }

    pub fn new(tx: rtrb::Producer<VarispeedRtCmd>, channels: usize) -> Self {
        Self {
            tx: Some(tx),
            channels,
            enabled: false,
            built_rate: None,
            pending_disable: false,
            pending_install: false,
            held_off: false,
            keep_pitch: false,
            built_stretch: false,
            last_error: None,
        }
    }

    /// Whether an install or a retirement still waits for room in the
    /// queue.
    pub fn pending(&self) -> bool {
        self.pending_disable || self.pending_install
    }

    /// Send what the queue refused again (the reaper's tick, until the
    /// queue takes it): the retirement, or the install for `graph_rate`
    /// within `budget`.
    pub fn reconcile(&mut self, graph_rate: u32, budget: Result<(), String>) -> Result<(), String> {
        if !self.pending() {
            return Ok(());
        }
        if !self.enabled() {
            self.pending_install = false;
            return self.retire_stage();
        }
        self.on_rate(graph_rate, budget)
    }

    /// Queue the stage's retirement; on a full queue keep it pending (the
    /// next call sends it again) and keep `built_rate`.
    fn retire_stage(&mut self) -> Result<(), String> {
        if self.built_rate.is_none() && !self.pending_disable {
            return Ok(());
        }
        match self.send(VarispeedRtCmd::Disable) {
            Ok(()) => {
                self.built_rate = None;
                self.pending_disable = false;
                Ok(())
            }
            Err(e) => {
                self.pending_disable = true;
                Err(e)
            }
        }
    }

    /// Keep pitch: the stage is the key-locked stretch.
    pub fn keep_pitch(&self) -> bool {
        self.keep_pitch
    }

    /// Keep pitch on or off (an internal API until the protocol step):
    /// while a stage runs, one of the other kind is built for its rate and
    /// sent; the slot fades the playing one out and starts it (fade,
    /// prime, fade). `budget`: the static check for the new kind. A
    /// refusal leaves the setting as it was.
    pub fn set_keep_pitch(
        &mut self,
        on: bool,
        graph_rate: u32,
        budget: Result<(), String>,
    ) -> Result<(), String> {
        if on == self.keep_pitch {
            return Ok(());
        }
        if let Err(e) = budget {
            self.last_error = Some(e.clone());
            return Err(e);
        }
        self.keep_pitch = on;
        if !self.enabled() {
            return Ok(());
        }
        let res = self.on_rate(graph_rate, Ok(()));
        if let Err(ref e) = res
            && e != Self::QUEUE_FULL_ERR
        {
            self.keep_pitch = !on;
        }
        res
    }

    /// Whether a stage may run: requested and not held off.
    pub fn enabled(&self) -> bool {
        self.enabled && !self.held_off
    }

    /// Whether varispeed is requested (also while the overload fallback
    /// holds it off).
    pub fn requested(&self) -> bool {
        self.enabled
    }

    /// The overload fallback holds the stage off (`off`), retiring it, or
    /// lets it run again: built at `graph_rate` when requested, within
    /// `budget`.
    pub fn set_held_off(
        &mut self,
        off: bool,
        graph_rate: u32,
        budget: Result<(), String>,
    ) -> Result<(), String> {
        self.held_off = off;
        if off {
            return self.retire_stage();
        }
        self.on_rate(graph_rate, budget)
    }

    /// The rate the installed (or sent) stage runs at.
    pub fn built_rate(&self) -> Option<u32> {
        self.built_rate
    }

    /// Enable at `graph_rate` (a stage is built when none is there for it),
    /// or disable. `budget` is the static check's verdict for the running
    /// configuration: a refused enable leaves varispeed off.
    pub fn set_enabled(
        &mut self,
        enabled: bool,
        graph_rate: u32,
        budget: Result<(), String>,
    ) -> Result<(), String> {
        if !enabled {
            self.enabled = false;
            return self.retire_stage();
        }
        if let Err(e) = budget {
            self.last_error = Some(e.clone());
            // A retirement still pending goes out anyway.
            let _ = self.retire_stage();
            return Err(e);
        }
        let was_enabled = self.enabled;
        self.enabled = true;
        if self.held_off {
            // Requested; it runs once the overload fallback lets it.
            return Ok(());
        }
        // Enabled again before a pending retirement went out: the stage on
        // the RT side stays (it was never told to go).
        let was_pending_disable = self.pending_disable;
        self.pending_disable = false;
        let res = self.on_rate(graph_rate, Ok(()));
        if let Err(ref e) = res
            && e != Self::QUEUE_FULL_ERR
        {
            self.enabled = was_enabled;
            self.pending_disable = was_pending_disable;
        }
        res
    }

    /// The graph runs at `graph_rate` (a negotiation): while enabled, a
    /// stage for it replaces one built for another rate. A budget the new
    /// configuration breaks retires the stage (varispeed stays enabled and
    /// comes back where it fits).
    pub fn on_rate(&mut self, graph_rate: u32, budget: Result<(), String>) -> Result<(), String> {
        if !self.enabled() {
            self.pending_install = false;
            return self.retire_stage();
        }
        if let Err(e) = budget {
            self.pending_install = false;
            self.last_error = Some(e.clone());
            self.retire_stage()?;
            return Err(e);
        }
        // The stage that was to retire fits again: it stays.
        self.pending_disable = false;
        if self.built_rate == Some(graph_rate) && self.built_stretch == self.keep_pitch {
            return Ok(());
        }
        let cmd = self
            .build(graph_rate)
            .inspect_err(|e| self.last_error = Some(e.clone()))?;
        // A full queue: built and sent again later (the stage is dropped
        // here, off the RT thread).
        self.pending_install = true;
        self.send(cmd)?;
        self.pending_install = false;
        self.built_rate = Some(graph_rate);
        self.built_stretch = self.keep_pitch;
        self.last_error = None;
        Ok(())
    }

    /// A stage of the kind Keep pitch asks for, at `graph_rate`.
    fn build(&self, graph_rate: u32) -> Result<VarispeedRtCmd, String> {
        let channels = self.channels.max(1);
        if self.keep_pitch {
            let st = TempoStretch::new(TempoSpec {
                sample_rate: graph_rate,
                channels,
                max_frames: vsp::MAX_FRAMES,
                speed: 1.0,
            })
            .map_err(|e| format!("tempo: {e}"))?;
            return Ok(VarispeedRtCmd::InstallStretch(Box::new(st)));
        }
        let st = Varispeed::new(VarispeedSpec {
            sample_rate: graph_rate,
            channels,
            max_frames: vsp::MAX_FRAMES,
            speed: 1.0,
        })
        .map_err(|e| e.to_string())?;
        Ok(VarispeedRtCmd::Install(Box::new(st)))
    }

    fn send(&mut self, cmd: VarispeedRtCmd) -> Result<(), String> {
        let Some(tx) = self.tx.as_mut() else {
            return Ok(());
        };
        tx.push(cmd).map_err(|_| Self::QUEUE_FULL_ERR.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overload_hold_retires_the_stage_and_keeps_the_request() {
        let (tx, mut rx) = rtrb::RingBuffer::<VarispeedRtCmd>::new(8);
        let mut host = VarispeedHost::new(tx, 2);
        host.set_enabled(true, 48_000, Ok(())).unwrap();
        assert!(matches!(rx.pop(), Ok(VarispeedRtCmd::Install(_))));
        host.set_held_off(true, 48_000, Ok(())).unwrap();
        assert!(matches!(rx.pop(), Ok(VarispeedRtCmd::Disable)));
        assert!(host.requested() && !host.enabled());
        // Held off, a negotiation builds nothing, and a new enable waits.
        host.on_rate(96_000, Ok(())).unwrap();
        host.set_enabled(true, 96_000, Ok(())).unwrap();
        assert!(rx.pop().is_err());
        // Released: built for the rate that runs.
        host.set_held_off(false, 96_000, Ok(())).unwrap();
        assert!(host.enabled());
        assert!(matches!(rx.pop(), Ok(VarispeedRtCmd::Install(_))));
        assert_eq!(host.built_rate(), Some(96_000));
        // A request turned off meanwhile stays off when released.
        host.set_held_off(true, 96_000, Ok(())).unwrap();
        host.set_enabled(false, 96_000, Ok(())).unwrap();
        host.set_held_off(false, 96_000, Ok(())).unwrap();
        assert!(!host.enabled());
        assert!(matches!(rx.pop(), Ok(VarispeedRtCmd::Disable)));
        assert!(rx.pop().is_err());
    }
}

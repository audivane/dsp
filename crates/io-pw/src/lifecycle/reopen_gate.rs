//! The reopen coordination gate between control and the RT thread.

use audivane_protocol::ipc::EngineState;

/// Pure reopen coordination gate preventing duplicate `SuspendForReopen` /
/// `NeedReopen` cycles while still permitting recovery from `EngineState::Error`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReopenGate {
    pub awaiting_reopen_ack: bool,
    pub rt_reopen_in_flight: bool,
}

impl ReopenGate {
    pub const fn new() -> Self {
        Self {
            awaiting_reopen_ack: false,
            rt_reopen_in_flight: false,
        }
    }

    /// Control thread: returns `true` when `SuspendForReopen` should be sent.
    pub fn ctrl_request_reopen(
        &mut self,
        force_reopen: bool,
        released_or_teardown: bool,
        state: EngineState,
    ) -> bool {
        if force_reopen
            && !released_or_teardown
            && state != EngineState::Idle
            && !self.awaiting_reopen_ack
        {
            self.awaiting_reopen_ack = true;
            true
        } else {
            false
        }
    }

    /// Control thread: consumes `awaiting_reopen_ack` when handling `NeedReopen`.
    pub fn ctrl_take_awaiting_cfg(&mut self) -> bool {
        std::mem::take(&mut self.awaiting_reopen_ack)
    }

    /// Control thread: clears pending reopen state when entering release teardown.
    pub fn ctrl_clear_for_release(&mut self) {
        self.awaiting_reopen_ack = false;
    }

    /// RT thread: returns `true` if a `NeedReopen` event should be emitted.
    pub fn rt_try_begin_reopen(&mut self) -> bool {
        if self.rt_reopen_in_flight {
            false
        } else {
            self.rt_reopen_in_flight = true;
            true
        }
    }

    /// RT thread: clears `rt_reopen_in_flight` on `Resume`, `ReopenAborted`, or
    /// `SuspendForRelease`.
    pub fn rt_finish_reopen(&mut self) {
        self.rt_reopen_in_flight = false;
    }
}

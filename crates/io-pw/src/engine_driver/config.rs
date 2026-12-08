//! Driver ports to the engine (bypass notes, release hand-over, waker,
//! sink volume). The configuration itself lives in `audivane_io_core`.

use super::*;
use crate::clock::EventFd;
use crate::sink_volume::{SinkVolumeShared, SinkVolumeView};
use pipewire as pw;
use std::sync::{Arc, mpsc};

/// Tells the driver about the engine bypass resampler's designs
/// ([`EngineDriverHandle::bypass_notifier`]): a pair that fell back to
/// PipeWire while its design ran comes back (or stays out, when it
/// failed), and holds from a superseded design epoch are released
/// ([`crate::lifecycle::BypassNote`]).
#[derive(Clone)]
pub struct BypassNotifier {
    pub(crate) tx: mpsc::Sender<CtrlReq>,
    pub(crate) ctrl_efd: Arc<EventFd>,
}

impl BypassNotifier {
    pub fn send(&self, note: crate::lifecycle::BypassNote) {
        let _ = self.tx.send(CtrlReq::Bypass(note));
        self.ctrl_efd.signal();
    }

    pub fn designed(&self, input: u32, output: u32, ok: bool) {
        self.send(crate::lifecycle::BypassNote::Designed { input, output, ok });
    }
}

/// From the first negotiation of [`EngineDriverHandle::spawn`] on, the
/// engine holds the card (and may have written its mixer): a start-up that
/// fails after it (PipeWire registration, a thread spawn) hands the card
/// over through the release hook before ALSA and the reservation go. Runs
/// at most once: explicitly, or when dropped while still armed.
pub(crate) struct InitHandOver {
    pub(crate) shared: Arc<SharedEngineState>,
    pub(crate) device: String,
    pub(crate) armed: bool,
}

impl InitHandOver {
    pub(crate) fn new(shared: Arc<SharedEngineState>, device: String) -> Self {
        Self {
            shared,
            device,
            armed: true,
        }
    }

    pub(crate) fn run(&mut self) {
        if std::mem::take(&mut self.armed) {
            run_release_hook(&self.shared, ReleaseKind::HandOver, &self.device);
        }
    }

    /// The driver runs: from now on its own paths hand the card over.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InitHandOver {
    fn drop(&mut self) {
        self.run();
    }
}

/// `release_device`'s error when the teardown is slower than its wait.
pub(crate) const RELEASE_TIMEOUT_MSG: &str =
    "release_device timed out waiting for control teardown";

pub(crate) fn run_release_hook(shared: &SharedEngineState, kind: ReleaseKind, device: &str) {
    let hook = shared
        .before_release
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(hook) = hook {
        hook(kind, device);
    }
}

/// Lightweight handle to wake the ALSA RT thread from background helper threads
/// (e.g. the chain reaper flushing deferred publications) without holding a
/// full [`EngineDriverHandle`].
#[derive(Clone)]
pub struct DriverWaker {
    pub(crate) cmd_efd: Arc<EventFd>,
}

impl DriverWaker {
    /// Wake the ALSA RT thread immediately so it polls lock-free queues.
    pub fn wake_rt(&self) {
        self.cmd_efd.signal();
    }
}

/// Shows the engine's volume on our sinks and switches sink volume
/// ownership on or off ([`crate::sink_volume`]).
pub struct SinkVolumePort {
    pub(crate) shared: Arc<SinkVolumeShared>,
    pub(crate) pw_tx: Option<pw::channel::Sender<PwMsg>>,
}

impl SinkVolumePort {
    /// `follow`: own the sink volume and show `view` on `audivane_dsp`
    /// (`audivane_direct` shows unity with `view.muted`). Turning `follow`
    /// off puts both sinks back to plain unity once.
    pub fn set(&self, follow: bool, view: SinkVolumeView) {
        let follow_changed = self.shared.set(follow, view);
        if (follow || follow_changed)
            && let Some(tx) = &self.pw_tx
        {
            let _ = tx.send(PwMsg::SinkVolume { follow_changed });
        }
    }
}

impl audivane_io_core::driver::DriverWake for DriverWaker {
    fn wake_rt(&self) {
        DriverWaker::wake_rt(self)
    }
}

impl audivane_io_core::driver::DriverBypassNotify for BypassNotifier {
    fn send(&self, note: crate::lifecycle::BypassNote) {
        BypassNotifier::send(self, note)
    }
}

impl audivane_io_core::driver::DriverSinkVolume for SinkVolumePort {
    fn set(&self, follow: bool, view: SinkVolumeView) {
        SinkVolumePort::set(self, follow, view)
    }
}

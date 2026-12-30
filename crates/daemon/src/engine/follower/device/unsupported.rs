//! No follower devices on this platform yet: every open fails, so a
//! follower stays `Lost` with the reason and the master plays alone.

use super::*;

/// Never constructed: [`UnsupportedFollowerPcm::open`] always fails.
pub enum UnsupportedFollowerPcm {}

impl UnsupportedFollowerPcm {
    pub(in crate::engine::follower) fn probe(
        _device: &str,
        _pair: Option<OutputChannels>,
        _controls: &Arc<FollowerControls>,
    ) -> Option<Arc<DeviceCapabilities>> {
        None
    }

    /// Same signature as the ALSA follower's open.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        device: &str,
        _graph_rate: u32,
        _ladder_for: &dyn Fn(Option<&DeviceCapabilities>) -> Vec<RateRatio>,
        _period_graph: u32,
        _buffer_periods: u32,
        _output_channels: Option<audivane_protocol::ipc::OutputChannels>,
        _caps: &mut Option<Arc<DeviceCapabilities>>,
        _controls: &Arc<FollowerControls>,
    ) -> Result<FollowerPcmOpen, String> {
        Err(format!(
            "{device}: follower outputs are not available on this platform yet"
        ))
    }
}

impl FollowerPcm for UnsupportedFollowerPcm {
    fn status(&mut self) -> Result<(i64, i64), PcmFault> {
        match *self {}
    }

    fn avail(&mut self) -> Result<usize, PcmFault> {
        match *self {}
    }

    fn write(&mut self, _samples: &[i32]) -> Result<usize, PcmFault> {
        match *self {}
    }

    fn start(&mut self) -> Result<(), PcmFault> {
        match *self {}
    }

    fn wait(&mut self, _timeout_ms: u32) -> Result<bool, PcmFault> {
        match *self {}
    }

    fn needs_restart(&self) -> bool {
        match *self {}
    }
}

/// The ALSA follower closes its device on drop; callers drop it the same
/// way here.
impl Drop for UnsupportedFollowerPcm {
    fn drop(&mut self) {
        match *self {}
    }
}

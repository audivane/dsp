//! The carrier on Windows: a hold on the DSP endpoint, so the engine's
//! output loop plays the DSP path (silence in, the measurement out) at the
//! file's rate while the run lasts.

use audivane_io_win::DspHold;
use audivane_io_win::set_endpoint_idle_rate;

pub(in crate::control::measure) struct Carrier {
    _hold: DspHold,
}

impl Carrier {
    pub(in crate::control::measure) fn start(rate: u32, _channels: u32) -> Result<Self, String> {
        set_endpoint_idle_rate(rate);
        Ok(Self {
            _hold: DspHold::new(),
        })
    }
}

//! [`AlsaOutput`] as the driver's output ([`PcmSink`]).

use audivane_io_core::driver::PcmSink;

use super::output::AlsaOutput;

impl PcmSink for AlsaOutput {
    fn room(&mut self) -> Option<usize> {
        self.avail().ok().map(|a| a as usize)
    }

    fn write_all(&mut self, samples: &[i32], stop: &dyn Fn() -> bool) -> Option<usize> {
        self.write_i32_all_until(samples, stop).ok()
    }

    fn write_silence(&mut self, frames: usize) -> Option<usize> {
        AlsaOutput::write_silence(self, frames as u32).ok()
    }

    fn needs_restart(&self) -> bool {
        AlsaOutput::needs_restart(self)
    }
}

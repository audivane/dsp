//! No carrier where there is no output driver: starting one does
//! nothing.

pub(in crate::control::measure) struct Carrier;

impl Carrier {
    pub(in crate::control::measure) fn start(_rate: u32, _channels: u32) -> Result<Self, String> {
        Ok(Self)
    }
}

/// Ends the carrier (here: nothing to end), as the Linux one does when
/// the run drops it.
impl Drop for Carrier {
    fn drop(&mut self) {}
}

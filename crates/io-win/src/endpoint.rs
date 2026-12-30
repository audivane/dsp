//! The input side of the Windows driver: what the audio thread needs from
//! the two virtual endpoints ("Audivane DSP" and "Audivane Direct").
//!
//! The shape follows the kernel driver's contract: one non-blocking
//! exchange per DAC period serves both endpoints. It hands over the
//! frames the period consumes and publishes the consumed position with
//! the QPC time of the DAC reading, so the driver's position and packet
//! notifications follow the DAC. [`crate::soft::SoftEndpoints`] is the
//! in-process implementation (tests, and playback before the driver).
//!
//! Every endpoint has its own format: an exclusive client opens it at its
//! own rate, and the shared format is set separately. The audio thread
//! consumes both endpoints on every wakeup: the one the DAC plays into the
//! chain, the other discarded at its own nominal rate, so clients on the
//! idle endpoint keep real time.

use audivane_protocol::ipc::SinkChoice;
use std::sync::Arc;

/// The rates each endpoint plays now ([`PublishedRates`]).
pub type RateSource = Arc<dyn Fn() -> PublishedRates + Send + Sync>;

/// The source rates an open plays per endpoint (DSP, Direct) on the probed
/// device (`None` until a device was probed), and the probe's generation:
/// it moves whenever the probe is dropped (another device, route or
/// format), so a player forgets what the DAC refused before. `lists` is
/// what the player outputs offer, `windows` what the Windows endpoints
/// play. Both come from the open ladder `try_open` lands with
/// ([`crate::control`]), so status, player negotiation and opens agree.
#[derive(Clone, Debug, Default)]
pub struct PublishedRates {
    pub generation: u32,
    pub lists: Option<[Vec<u32>; 2]>,
    pub windows: Option<[Vec<u32>; 2]>,
}

impl PublishedRates {
    /// The four routes for status, `None` while unknown.
    pub fn status(&self) -> Option<audivane_protocol::ipc::WindowsRates> {
        let [player_dsp, player_direct] = self.lists.clone()?;
        let [windows_dsp, windows_direct] = self.windows.clone()?;
        Some(audivane_protocol::ipc::WindowsRates {
            windows_dsp,
            windows_direct,
            player_dsp,
            player_direct,
        })
    }
}

/// The highest rate the Windows virtual endpoints list
/// (`windows/driver/src/render.cpp`, `kRates`). Player outputs take every
/// engine rate through 768 kHz.
pub const WINDOWS_ENDPOINT_MAX_RATE: u32 = 384_000;
use std::sync::atomic::{AtomicU32, AtomicUsize};

/// The rate an idle endpoint reports (the Windows shared format).
pub(crate) static IDLE_RATE: AtomicU32 = AtomicU32::new(48_000);

/// Index of the DSP endpoint in the per-endpoint arrays.
pub const EP_DSP: usize = 0;
/// Index of the Direct endpoint.
pub const EP_DIRECT: usize = 1;

/// The endpoint index of a sink (`Default` counts as DSP).
pub fn ep_of(sink: SinkChoice) -> usize {
    match sink {
        SinkChoice::Direct => EP_DIRECT,
        _ => EP_DSP,
    }
}

/// The sink of an endpoint index.
pub fn sink_of(ep: usize) -> SinkChoice {
    if ep == EP_DIRECT {
        SinkChoice::Direct
    } else {
        SinkChoice::Dsp
    }
}

/// An endpoint's format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpFormat {
    /// Sample rate, Hz.
    pub rate: u32,
    /// Channels per frame as the backend delivers them (the engine's
    /// channel count; the driver is stereo in v1).
    pub channels: u32,
    /// Moves on every format change, so a change back to an earlier rate
    /// is still seen.
    pub seq: u64,
}

/// What an endpoint looks like now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpState {
    pub format: EpFormat,
    /// A client stream runs on the endpoint.
    pub running: bool,
    /// Frames written by the client and not consumed yet.
    pub readable: usize,
}

impl EpState {
    /// Whether the endpoint has something to play: a running client, or
    /// frames it left behind when it stopped (they play out first).
    pub fn active(&self) -> bool {
        self.running || self.readable > 0
    }
}

/// One period's exchange with the endpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exchange {
    /// Frames to consume from each endpoint (at most what is readable).
    pub want: [usize; 2],
    /// Per endpoint: keep the frames for [`EndpointBackend::take`]
    /// (`true`) or discard them (`false`).
    pub keep: [bool; 2],
    /// The format `seq` each endpoint was planned for: an endpoint whose
    /// format changed since gives nothing (the driver's generation rule).
    pub seq: [u64; 2],
    /// QPC time of the DAC reading this period follows, ns (0: no DAC,
    /// the free-run clock).
    pub qpc_ns: u64,
    /// Latest time to wait for a pending operation on this DAC wake.
    pub io_deadline: Option<std::time::Instant>,
    /// Frames consumed by earlier exchanges and not heard yet (the
    /// DAC's queue and the chain's delay, and what the audio thread holds
    /// back, in endpoint frames), for the driver's presentation position.
    /// The backend adds the frames this exchange keeps: the position it
    /// publishes, stamped with `qpc_ns`, is
    /// `consumed_after_exchange - in_flight - newly_kept`, on every path
    /// (through a varispeed stage, or raw at unity).
    pub in_flight: [i64; 2],
}

/// The two virtual endpoints as the audio thread sees them. The playback
/// path uses preallocated storage. The Windows transport may wait briefly
/// for EXCHANGE to complete.
pub trait EndpointBackend: Send + 'static {
    /// Both endpoints' state, without consuming anything.
    fn state(&self) -> [EpState; 2];

    /// Configure pacing off the render path. Called before an open or start.
    fn clock(&mut self, _period: Option<crate::system::DacParams>) {}

    /// Take any snapshot the control worker has published.
    fn refresh_state(&mut self) {}

    /// Record a planned reopen before closing the old DAC.
    fn prepare_reopen(&mut self, _reopen: u64, _inhibit: &Arc<AtomicUsize>) {}

    /// Lend the exchange slot to the endpoint worker during the DAC open.
    fn begin_open(&mut self, _reopen: u64) {}

    /// Revoke the loan before changing the clock or taking new frames.
    fn end_open(&mut self) {}

    /// Refresh metadata and send a heartbeat when allowed.
    fn maintain(&mut self, _heartbeat: bool) {}

    /// DAC startup is still waiting for the exchange slot after a planned open.
    fn reopen_slot_pending(&self) -> bool {
        false
    }

    /// The backend is ready for the first kept frames of this stream.
    fn ready(&self, _ep: usize) -> bool {
        true
    }

    /// The pull was deferred while the backend changes streams or primes.
    fn input_pending(&self, _ep: usize) -> bool {
        false
    }

    /// Changes on a gap that invalidates audio already held by the engine.
    fn transport_epoch(&self, _ep: usize) -> u64 {
        0
    }

    /// Whether this exchange should count a short pull as underfeed.
    fn underfed(&self, _ep: usize) -> bool {
        true
    }

    /// Whether a stream has delivered its terminal packet.
    fn ending(&self, _ep: usize) -> bool {
        false
    }

    /// Direct would lose precision converting this stream to float32.
    fn direct_pcm32(&self) -> bool {
        false
    }

    /// The DAC was lost (unplugged, invalidated). Audio thread; must not
    /// block.
    fn dac_lost(&mut self) {}

    /// The DAC cannot play `ep`'s stream `seq` at its rate (the device
    /// refused the open). Audio thread; must not block.
    fn stream_refused(&mut self, _ep: usize, _seq: u64) {}

    /// The DAC plays `ep`'s stream `seq` at its rate (started for it, or
    /// already running when it took over). Called every written period;
    /// audio thread, must not block.
    fn stream_started(&mut self, _ep: usize, _seq: u64) {}

    /// Direct plays only rates the DAC takes natively (no conversion):
    /// its players pick another rate themselves.
    fn direct_native_only(&self) -> bool {
        false
    }

    /// Where to read the rates each endpoint plays. Called before
    /// [`Self::set_volume_port`].
    fn set_rate_source(&mut self, _rates: RateSource) {}

    /// Start endpoint control before passing this backend to the audio thread.
    fn set_volume_port(&mut self, _port: crate::driver::SinkVolumePort) {}

    /// The period's exchange (one call per DAC wakeup, or per free-run
    /// tick): consume up to `x.want` frames from each endpoint, keeping
    /// or discarding them, and publish the consumed position. Returns the
    /// frames consumed per endpoint.
    fn exchange(&mut self, x: &Exchange) -> [usize; 2];

    /// Copy the frames the last exchange kept for `ep` into `dst`
    /// (interleaved `f32`, `channels` per frame), at most `dst`'s frames.
    /// Returns the frames copied.
    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize;
}

#[cfg(windows)]
impl EndpointBackend for Box<dyn EndpointBackend> {
    fn state(&self) -> [EpState; 2] {
        (**self).state()
    }
    fn clock(&mut self, period: Option<crate::system::DacParams>) {
        (**self).clock(period);
    }
    fn refresh_state(&mut self) {
        (**self).refresh_state();
    }
    fn prepare_reopen(&mut self, reopen: u64, inhibit: &Arc<AtomicUsize>) {
        (**self).prepare_reopen(reopen, inhibit);
    }
    fn begin_open(&mut self, reopen: u64) {
        (**self).begin_open(reopen);
    }
    fn end_open(&mut self) {
        (**self).end_open();
    }
    fn maintain(&mut self, heartbeat: bool) {
        (**self).maintain(heartbeat);
    }
    fn reopen_slot_pending(&self) -> bool {
        (**self).reopen_slot_pending()
    }
    fn ready(&self, ep: usize) -> bool {
        (**self).ready(ep)
    }
    fn input_pending(&self, ep: usize) -> bool {
        (**self).input_pending(ep)
    }
    fn transport_epoch(&self, ep: usize) -> u64 {
        (**self).transport_epoch(ep)
    }
    fn underfed(&self, ep: usize) -> bool {
        (**self).underfed(ep)
    }
    fn ending(&self, ep: usize) -> bool {
        (**self).ending(ep)
    }
    fn direct_pcm32(&self) -> bool {
        (**self).direct_pcm32()
    }
    fn dac_lost(&mut self) {
        (**self).dac_lost();
    }
    fn stream_refused(&mut self, ep: usize, seq: u64) {
        (**self).stream_refused(ep, seq);
    }
    fn stream_started(&mut self, ep: usize, seq: u64) {
        (**self).stream_started(ep, seq);
    }
    fn direct_native_only(&self) -> bool {
        (**self).direct_native_only()
    }
    fn set_rate_source(&mut self, rates: RateSource) {
        (**self).set_rate_source(rates);
    }
    fn set_volume_port(&mut self, port: crate::driver::SinkVolumePort) {
        (**self).set_volume_port(port);
    }
    fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
        (**self).exchange(x)
    }
    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
        (**self).take(ep, dst)
    }
}

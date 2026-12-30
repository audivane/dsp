//! The follower's device: the PCM trait the loop drives, its ALSA (Linux)
//! and WASAPI exclusive (Windows) implementations, and the loop itself.

use super::controls::FollowerControls;
use super::rt::FollowerRt;
use super::status::FollowerStatus;
use audivane_dsp_core::time::drift::Reading;
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig, OutputChannels};
use audivane_protocol::{ALLOWED_RATES, RateRatio, SampleFormat};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[cfg(target_os = "linux")]
mod alsa;
#[cfg(target_os = "linux")]
pub use alsa::AlsaFollowerPcm;
/// The follower device of this OS ([`FollowerPcm`]).
#[cfg(target_os = "linux")]
pub type PlatformFollowerPcm = AlsaFollowerPcm;

#[cfg(windows)]
mod wasapi;
/// The follower device of this OS ([`FollowerPcm`]).
#[cfg(windows)]
pub type PlatformFollowerPcm = wasapi::WasapiFollowerPcm;

#[cfg(not(any(target_os = "linux", windows)))]
mod unsupported;
#[cfg(not(any(target_os = "linux", windows)))]
pub type PlatformFollowerPcm = unsupported::UnsupportedFollowerPcm;

/// A device fault the follower cannot play through, as the errno the
/// device gave (carried out of the audio loop as is: nothing is formatted
/// or recovered on it, [`fault_text`] after it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmFault {
    /// The device is gone (unplugged), suspended or failed: close it,
    /// reopen later.
    Lost(i32),
}

/// What a fault's errno means (off the audio path). On Windows the code
/// is the device call's HRESULT, or one of the WASAPI follower's own.
pub fn fault_text(errno: i32) -> String {
    #[cfg(target_os = "linux")]
    if errno == libc::ESTRPIPE {
        return "suspended".into();
    }
    #[cfg(windows)]
    if let Some(text) = wasapi::fault_text(errno) {
        return text;
    }
    match errno {
        e if e > 0 => std::io::Error::from_raw_os_error(e).to_string(),
        _ => "device error".into(),
    }
}

/// Why a follower's device did not open (off the audio path).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenError {
    pub text: String,
    /// Another application holds the device (or exclusive use is off for
    /// it): retry later with a growing pause, keeping the probe.
    pub busy: bool,
}

impl From<String> for OpenError {
    fn from(text: String) -> Self {
        Self { text, busy: false }
    }
}

/// The follower's device, as [`run_device`] drives it.
pub trait FollowerPcm {
    /// Device frames queued ahead of the DAC (the whole playback delay, not
    /// only what [`Self::avail`] offers), and when that was read (the
    /// master's readings' clock: `CLOCK_MONOTONIC_RAW` ns on Linux, QPC ns
    /// on Windows).
    fn status(&mut self) -> Result<(i64, i64), PcmFault>;
    /// Whether the reading [`Self::status`] just gave may steer the clock
    /// loop. A device whose clock is still settling (after a start or an
    /// underrun) says no: the period is written all the same, the loop
    /// waits for a reading that tells the truth.
    fn reading_usable(&mut self) -> bool {
        true
    }
    /// The time the clock loop takes for the usable reading [`Self::status`]
    /// just gave (`time_ns` its own, which measurements keep): the same
    /// reading on a coherent fit of a device clock whose reading times
    /// scatter, or `None` when the reading must not steer the loop (the fit
    /// is too young, or the reading is off it). Called once per usable
    /// reading. Other devices: the reading's own time.
    fn sync_time_ns(&mut self, time_ns: i64) -> Option<i64> {
        Some(time_ns)
    }
    /// Frames that can be written now.
    fn avail(&mut self) -> Result<usize, PcmFault>;
    /// Write interleaved frames (non-blocking): frames written.
    fn write(&mut self, samples: &[i32]) -> Result<usize, PcmFault>;
    /// Start playing what was written (after a prime).
    fn start(&mut self) -> Result<(), PcmFault>;
    /// Wait until a period can be written, or `timeout_ms`; false on a
    /// timeout.
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, PcmFault>;
    /// An xrun was recovered: the device stopped, waiting for a prime and
    /// a start.
    fn needs_restart(&self) -> bool;
    /// Drop whatever the device still holds and make it ready for a prime
    /// (a recovery may leave it prepared with frames written after it).
    fn discard(&mut self) -> Result<(), PcmFault> {
        Ok(())
    }
    /// The run should end (a stop, or the master's rate changed).
    fn interrupted(&self) -> bool {
        false
    }
    /// This PCM owes a close for a granted reservation request.
    fn release_requested(&self) -> bool {
        false
    }
    /// A point where the overload guard runs.
    fn checkpoint(&mut self) {}
}

/// Why [`run_device`] returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunExit {
    /// Asked to stop.
    Stopped,
    /// The reservation was yielded until the user reacquires it.
    Yielded,
    /// The master's graph rate changed: rebuild for it.
    Rebuild,
    /// The device faulted ([`PcmFault`]'s errno).
    Lost(i32),
}

/// Prime the device's buffer with rendered periods and start it.
pub fn prime_device<P: FollowerPcm>(pcm: &mut P, rt: &mut FollowerRt) -> Result<(), PcmFault> {
    let p = rt.params();
    let periods = (p.buffer / p.period).max(1);
    for _ in 0..periods {
        rt.fill_for_prime(p.period);
        let n = pcm.write(rt.pending(p.period))?;
        rt.advance(n);
        if n < p.period {
            break;
        }
    }
    pcm.start()
}

/// One wakeup of the follower's audio loop (allocation-free): the reading,
/// then as many periods as the device takes. `Some` ends the run.
pub fn step_device<P: FollowerPcm>(
    pcm: &mut P,
    rt: &mut FollowerRt,
    stop: &FollowerControls,
) -> Option<RunExit> {
    let p = rt.params();
    let r = (|| -> Result<Option<RunExit>, PcmFault> {
        if stop.stopping() || pcm.interrupted() {
            return Ok(Some(RunExit::Stopped));
        }
        if stop.yielded() || pcm.release_requested() {
            return Ok(Some(RunExit::Yielded));
        }
        if rt.shared.graph_rate.load(Ordering::Relaxed) != p.graph_rate || stop.take_reopen() {
            return Ok(Some(RunExit::Rebuild));
        }
        let timeout = ((p.buffer as f64 / f64::from(p.device_rate) * 1e3) as u32).max(10) + 100;
        if !pcm.wait(timeout)? {
            return Ok(None);
        }
        pcm.checkpoint();
        if stop.yielded() || pcm.release_requested() {
            return Ok(Some(RunExit::Yielded));
        }
        // A recovered xrun (here, or inside the status or room query):
        // shut, the device's queue dropped, primed and started again;
        // nothing rendered before it is written after it.
        let restart = |pcm: &mut P, rt: &mut FollowerRt| -> Result<Option<RunExit>, PcmFault> {
            rt.xrun();
            pcm.discard()?;
            prime_device(pcm, rt)?;
            Ok(None)
        };
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        let (delay, time_ns) = pcm.status()?;
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        if pcm.reading_usable() {
            let sync_ns = pcm.sync_time_ns(time_ns);
            rt.on_reading_synced(
                Reading {
                    written: rt.written(),
                    delay,
                    time_ns,
                },
                sync_ns,
            );
        }
        let mut room = pcm.avail()?;
        if pcm.needs_restart() {
            return restart(pcm, rt);
        }
        while room >= p.period {
            if stop.yielded() || pcm.release_requested() {
                return Ok(Some(RunExit::Yielded));
            }
            let timing = rt.start_period_timing();
            rt.fill(p.period);
            let rendered_reduced = rt.finish_period_timing(timing);
            let n = match pcm.write(rt.pending(p.period)) {
                Ok(n) => n,
                Err(err) => {
                    rt.note_pcm_miss();
                    return Err(err);
                }
            };
            rt.advance(n);
            let full = n == p.period && !pcm.needs_restart();
            rt.note_pcm_write(rendered_reduced, full);
            if !full {
                break;
            }
            room -= n;
        }
        Ok(None)
    })();
    match r {
        Ok(x) => x,
        Err(PcmFault::Lost(e)) => Some(RunExit::Lost(e)),
    }
}

/// The follower's audio loop on `pcm`: prime, then [`step_device`] until
/// it ends.
pub fn run_device<P: FollowerPcm>(
    pcm: &mut P,
    rt: &mut FollowerRt,
    stop: &FollowerControls,
) -> RunExit {
    if stop.yielded() || pcm.release_requested() {
        return RunExit::Yielded;
    }
    if let Err(PcmFault::Lost(e)) = prime_device(pcm, rt) {
        return RunExit::Lost(e);
    }
    loop {
        if let Some(x) = step_device(pcm, rt, stop) {
            return x;
        }
    }
}

/// What one open of a follower's device took (its probe is the caller's,
/// kept in the slot it was passed).
pub struct FollowerPcmOpen {
    pub pcm: PlatformFollowerPcm,
    pub output_pair: OutputChannels,
    pub ratio: RateRatio,
    pub format: SampleFormat,
    pub period: u32,
    pub buffer: u32,
    /// Channels the device was opened with, and the most it has.
    pub device_channels: u32,
    pub device_channels_max: u32,
}

pub type LadderFn =
    Arc<dyn Fn(&EngineConfig, u32, Option<&DeviceCapabilities>) -> Vec<RateRatio> + Send + Sync>;

/// Publish what a follower's probe says it plays with its chain now: the
/// engine rates whose ladder lands on a (rate, format) of its device. A
/// chain edit changes the ladder, so it is called on an open and on every
/// config change, not only on an open. No probe: rates stay unknown. A
/// probe taken for another output pair's width
/// ([`crate::control::follower_chain::probe_fits`]) says nothing of this
/// one: rates become unknown (empty, greying none of the master's).
pub(super) fn publish_playable(
    status: &FollowerStatus,
    caps: Option<&DeviceCapabilities>,
    cfg: &EngineConfig,
    ladder: &LadderFn,
) {
    match caps {
        Some(c) if crate::control::follower_chain::probe_fits(c, cfg.output_channels) => {
            status.set_playable_rates(playable_engine_rates(c, cfg, ladder));
        }
        Some(_) => status.set_playable_rates(Vec::new()),
        None => {}
    }
}

/// Every engine rate (`ALLOWED_RATES`) the device `caps` describes plays for
/// follower chain `cfg`: a rate whose chain ladder (`desired_ratio` at it)
/// lands on a (rate, format) the device takes on its output pair. The rates
/// the master can run while this follower follows.
pub(super) fn playable_engine_rates(
    caps: &DeviceCapabilities,
    cfg: &EngineConfig,
    ladder: &LadderFn,
) -> Vec<u32> {
    let view = crate::control::follower_chain::output_view(caps, cfg.output_channels);
    ALLOWED_RATES
        .iter()
        .copied()
        .filter(|&rate| {
            let ladder = ladder(cfg, rate, Some(&view));
            crate::control::follower_chain::probed_landing(caps, cfg, rate, &ladder)
                .is_some_and(|plan| plan.is_ok())
        })
        .collect()
}

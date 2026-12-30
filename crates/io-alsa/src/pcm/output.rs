//! An open, configured playback handle ([`AlsaOutput`]): transport, status
//! queries, error recovery and the audio-path writes.

use alsa::pcm::{PCM, State};
use alsa::poll::Descriptors;
use audivane_protocol::ipc::{DeviceCapabilities, OutputChannels};
use audivane_protocol::{RateRatio, SampleFormat};

use crate::error::{AlsaError, Result};

use super::channels::output_map;
use super::config::AlsaConfig;
use super::negotiate::NegotiatedParams;
use super::open::{OpenPcm, candidate_formats_from_config};
use audivane_io_core::driver::PcmSink;
use audivane_io_core::pack::{bytes_per_sample, pack_left_justified_i32, pack_mapped_i32};

/// Maximum consecutive zero-progress poll waits before `write_i32_all*` aborts.
const MAX_ZERO_PROGRESS_WAITS: usize = 10;
/// Direct ALSA PCM playback handle with pre-allocated packing scratch buffer.
pub struct AlsaOutput {
    pcm: PCM,
    device: String,
    params: NegotiatedParams,
    scratch: Vec<u8>,
    /// The device channel each written channel lands on; `None` when they
    /// are the device's channels as they are (the plain pack).
    map: Option<Vec<usize>>,
    xruns: u64,
    /// Set whenever `recover()` executes (EPIPE/ESTRPIPE) so the driver knows
    /// the PCM dropped back to `State::Prepared` and must prefill + `start()`
    /// (because `start_threshold` is set to `boundary`).
    needs_restart: bool,
    /// `recover()` resumes a suspended PCM (`ESTRPIPE`); off, it returns
    /// the error instead ([`Self::set_suspend_recovery`]).
    recover_suspend: bool,
}

impl AlsaOutput {
    /// Open and configure an ALSA `hw:` playback device.
    ///
    /// Retries briefly on `EBUSY` in case WirePlumber is still closing its fd
    /// right after `ReserveDevice1.RequestRelease`.
    pub fn open(config: &AlsaConfig) -> Result<Self> {
        let formats = candidate_formats_from_config(config);
        Self::open_with_formats(config, &formats)
    }

    /// Open and configure an ALSA `hw:` playback device trying `formats` in order.
    pub fn open_with_formats(config: &AlsaConfig, formats: &[SampleFormat]) -> Result<Self> {
        OpenPcm::open(&config.device, config.nonblock)?.configure(config, formats)
    }

    /// Open the device and configure it at `source_rate * ratio`, see
    /// [`OpenPcm::configure_with_ratio_fallback`]. Without `caps` the ratio
    /// ladder is tried blind.
    pub fn open_with_ratio_fallback(
        config: &AlsaConfig,
        source_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
        formats: &[SampleFormat],
        caps: Option<&DeviceCapabilities>,
    ) -> Result<(Self, RateRatio)> {
        OpenPcm::open(&config.device, config.nonblock)?.configure_with_ratio_fallback(
            config,
            source_rate,
            ladder,
            quantum,
            formats,
            caps,
        )
    }

    pub(super) fn from_pcm(
        pcm: PCM,
        device: &str,
        params: NegotiatedParams,
        channel_map: &[u32],
    ) -> Result<Self> {
        // Pre-allocate packing buffer once so the audio path never allocates.
        let bytes_per_sample = bytes_per_sample(params.format);
        let max_bytes =
            (params.buffer_frames as usize) * (params.device_channels as usize) * bytes_per_sample;
        let scratch = vec![0u8; max_bytes.max(4096)];
        let map = output_map(params.channels, params.device_channels, channel_map);

        log::info!(
            "Opened ALSA '{}' format={:?} rate={} ch={}{} period={} buffer={}",
            device,
            params.format,
            params.rate,
            params.channels,
            match &map {
                Some(m) => format!(" (device {}, on {m:?})", params.device_channels),
                None => String::new(),
            },
            params.period_frames,
            params.buffer_frames
        );

        Ok(Self {
            pcm,
            device: device.to_owned(),
            params,
            scratch,
            map,
            xruns: 0,
            needs_restart: false,
            recover_suspend: true,
        })
    }

    /// Negotiated hardware parameters.
    pub fn params(&self) -> NegotiatedParams {
        self.params
    }

    /// The device and physical stereo mapping of this open PCM.
    pub fn output_route(&self) -> (&str, OutputChannels) {
        let pair = match self.map.as_deref() {
            Some([left, right, ..]) => OutputChannels([*left as u32, *right as u32]),
            _ => OutputChannels::DEFAULT,
        };
        (&self.device, pair)
    }

    /// Total xrun count recovered on this handle.
    pub fn xruns(&self) -> u64 {
        self.xruns
    }

    /// Returns `true` if `recover()` was invoked since the last `prepare()` / `start()`.
    /// Because `start_threshold` is set to `boundary`, callers must re-prefill
    /// and call `start()` to resume playback.
    pub fn needs_restart(&self) -> bool {
        self.needs_restart
    }

    /// Returns `true` when the underlying PCM is actively `State::Running`.
    pub fn is_running(&self) -> bool {
        self.pcm.state() == State::Running
    }

    /// Current PCM state.
    pub fn state(&self) -> State {
        self.pcm.state()
    }

    /// Prepare the PCM for playback.
    pub fn prepare(&mut self) -> Result<()> {
        self.pcm.prepare()?;
        self.needs_restart = false;
        Ok(())
    }

    /// Start the PCM stream manually (after prefilling).
    /// No-op if the PCM is already in `State::Running`.
    pub fn start(&mut self) -> Result<()> {
        if self.pcm.state() != State::Running {
            self.pcm.start()?;
        }
        self.needs_restart = false;
        Ok(())
    }

    /// Stop and drop queued frames immediately.
    pub fn drop_frames(&mut self) -> Result<()> {
        self.pcm.drop()?;
        self.needs_restart = false;
        Ok(())
    }

    /// Recover from an ALSA error (e.g. `EPIPE` underrun or `ESTRPIPE` suspend).
    /// Increments the xrun counter when `EPIPE` is observed and marks `needs_restart`.
    /// Real-time safe: it runs on the audio thread (every query and write
    /// recovers through it), so it never logs; `alsa-lib` is told to stay
    /// silent too. Callers report [`Self::xruns`] from another thread.
    pub fn recover(&mut self, err: alsa::Error) -> Result<()> {
        if err.errno() == libc::ESTRPIPE && !self.recover_suspend {
            return Err(AlsaError::Alsa(err));
        }
        if err.errno() == libc::EPIPE {
            self.xruns += 1;
        }
        self.pcm.try_recover(err, true)?;
        self.needs_restart = true;
        Ok(())
    }

    /// Whether [`Self::recover`] resumes a suspended PCM (on by default).
    /// `alsa-lib` waits for the resume in 1 s steps, so a caller on a
    /// real-time thread turns it off and gets `ESTRPIPE` as an error to
    /// handle after it has left that thread's loop.
    pub fn set_suspend_recovery(&mut self, on: bool) {
        self.recover_suspend = on;
    }

    /// Available frames that can currently be written without blocking.
    pub fn avail(&mut self) -> Result<u32> {
        match self.pcm.avail() {
            Ok(a) => Ok(a.max(0) as u32),
            Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                self.recover(err)?;
                Ok(self.pcm.avail()?.max(0) as u32)
            }
            Err(err) => Err(AlsaError::Alsa(err)),
        }
    }

    /// Current hardware + software delay in output frames.
    pub fn delay(&mut self) -> Result<i64> {
        match self.pcm.delay() {
            Ok(d) => Ok(d),
            Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                self.recover(err)?;
                Ok(self.pcm.delay()?)
            }
            Err(err) => Err(AlsaError::Alsa(err)),
        }
    }

    /// Query both `avail` and `delay` in output frames in a single ALSA query.
    pub fn avail_and_delay(&mut self) -> Result<(u32, i64)> {
        match self.pcm.avail_delay() {
            Ok((a, d)) => Ok((a.max(0) as u32, d)),
            Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                self.recover(err)?;
                let (a, d) = self.pcm.avail_delay()?;
                Ok((a.max(0) as u32, d))
            }
            Err(err) => Err(AlsaError::Alsa(err)),
        }
    }

    /// A DAC reading from one status call (allocation-free): the
    /// timestamp (`htstamp`, ns), the delay (frames) and whether the stream
    /// was running then. A stopped stream (after an xrun) can report a
    /// timestamp with a delay of 0: not a position at the DAC.
    pub fn status_reading(&self) -> Result<(u64, i64, bool)> {
        let status = self.pcm.status()?;
        let ts = status.get_htstamp();
        let ns = (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64);
        Ok((ns, status.get_delay(), status.get_state() == State::Running))
    }

    /// Read the PCM status monotonic timestamp in nanoseconds (`htstamp`) and
    /// current delay in frames.
    pub fn status_timestamp_ns(&self) -> Result<(u64, i64)> {
        let status = self.pcm.status()?;
        let ts = status.get_htstamp();
        let ns = (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64);
        Ok((ns, status.get_delay()))
    }

    /// Return poll file descriptors for integrating with custom `poll()` loops.
    pub fn poll_descriptors(&self) -> Result<Vec<libc::pollfd>> {
        Ok(Descriptors::get(&self.pcm)?)
    }

    /// Decode `revents` from `poll()` on this PCM's descriptors.
    pub fn poll_revents(&self, fds: &[libc::pollfd]) -> Result<alsa::poll::Flags> {
        Ok(Descriptors::revents(&self.pcm, fds)?)
    }

    /// Block until at least `avail_min` frames are ready or `timeout_ms` elapses.
    /// Returns `true` if ready, `false` on timeout.
    pub fn wait_for_period(&mut self, timeout_ms: u32) -> Result<bool> {
        match self.pcm.wait(Some(timeout_ms)) {
            Ok(ready) => Ok(ready),
            Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                self.recover(err)?;
                Ok(true)
            }
            Err(err) => Err(AlsaError::Alsa(err)),
        }
    }

    /// Write left-justified `i32` interleaved samples, packing into the
    /// negotiated device format inside the pre-allocated scratch buffer.
    ///
    /// Returns the number of frames written in this call (may be fewer than
    /// requested in non-blocking mode if the ring buffer is full or if an xrun
    /// recovery happened and the PCM must be restarted).
    pub fn write_i32_interleaved(&mut self, samples: &[i32]) -> Result<usize> {
        let ch = self.params.channels as usize;
        if ch == 0 || !samples.len().is_multiple_of(ch) {
            return Err(AlsaError::InvalidSampleLength {
                len: samples.len(),
                channels: self.params.channels,
            });
        }
        let total_frames = samples.len() / ch;
        if total_frames == 0 {
            return Ok(0);
        }

        let bps = bytes_per_sample(self.params.format);
        let frame_bytes = self.params.device_channels as usize * bps;
        let max_chunk_frames = self.scratch.len() / frame_bytes;
        let mut written_frames = 0usize;

        while written_frames < total_frames {
            let chunk_frames = (total_frames - written_frames).min(max_chunk_frames);
            let start_sample = written_frames * ch;
            let end_sample = start_sample + chunk_frames * ch;
            let chunk = &samples[start_sample..end_sample];
            let n_bytes = match &self.map {
                None => pack_left_justified_i32(self.params.format, chunk, &mut self.scratch),
                Some(map) => pack_mapped_i32(
                    self.params.format,
                    chunk,
                    map,
                    self.params.device_channels as usize,
                    &mut self.scratch,
                ),
            };

            let res = {
                let io = self.pcm.io_bytes();
                io.writei(&self.scratch[..n_bytes])
            };
            match res {
                Ok(n) => {
                    written_frames += n;
                    if n < chunk_frames {
                        break;
                    }
                }
                Err(err) if err.errno() == libc::EAGAIN => {
                    break;
                }
                Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                    // Recover prepares the PCM (`start_threshold = boundary`), so
                    // stop writing immediately and let the driver prefill + start.
                    self.recover(err)?;
                    break;
                }
                Err(err) => return Err(AlsaError::Alsa(err)),
            }
        }

        Ok(written_frames)
    }

    /// Write all `samples` (left-justified `i32` interleaved) with bounded
    /// zero-progress retries.
    pub fn write_i32_all(&mut self, samples: &[i32]) -> Result<usize> {
        self.write_i32_all_until(samples, || false)
    }

    /// Write all `samples` (left-justified `i32` interleaved), waiting via
    /// `pcm.wait` if non-blocking `writei` encounters `EAGAIN`.
    ///
    /// Bounded against infinite zero-progress spins (`AlsaError::WriteTimeout`),
    /// interruptible via `should_stop` (`AlsaError::Interrupted`), and stops
    /// early if `recover()` sets `needs_restart` so the caller can re-prefill
    /// and restart playback. Before `start` (a prepared PCM, whose buffer
    /// only `start` drains) it returns what fit instead of waiting.
    pub fn write_i32_all_until(
        &mut self,
        samples: &[i32],
        should_stop: impl Fn() -> bool,
    ) -> Result<usize> {
        let ch = self.params.channels as usize;
        if ch == 0 || !samples.len().is_multiple_of(ch) {
            return Err(AlsaError::InvalidSampleLength {
                len: samples.len(),
                channels: self.params.channels,
            });
        }
        let total_frames = samples.len() / ch;
        let mut written = 0usize;
        let mut zero_waits = 0usize;
        while written < total_frames {
            if should_stop() {
                return Err(AlsaError::Interrupted);
            }
            let n = self.write_i32_interleaved(&samples[written * ch..])?;
            written += n;
            if self.needs_restart {
                break;
            }
            if written < total_frames {
                if n == 0 && self.pcm.state() == State::Prepared {
                    // Auto-start is off (`start_threshold = boundary`): a
                    // prepared PCM frees no room before `start`, so waiting
                    // cannot help. Hand back what fit.
                    break;
                }
                if n == 0 {
                    zero_waits += 1;
                    if zero_waits > MAX_ZERO_PROGRESS_WAITS {
                        return Err(AlsaError::WriteTimeout);
                    }
                    let _ = self.wait_for_period(20)?;
                    if self.needs_restart {
                        break;
                    }
                } else {
                    zero_waits = 0;
                }
            }
        }
        Ok(written)
    }

    /// Write `frames` of digital silence (zero bytes) to ALSA using the
    /// pre-allocated scratch buffer.
    pub fn write_silence(&mut self, frames: u32) -> Result<usize> {
        let bps = bytes_per_sample(self.params.format);
        let frame_bytes = self.params.device_channels as usize * bps;
        let max_chunk_frames = self.scratch.len() / frame_bytes;
        let mut written = 0usize;
        let target = frames as usize;

        while written < target {
            let chunk = (target - written).min(max_chunk_frames);
            let n_bytes = chunk * frame_bytes;
            self.scratch[..n_bytes].fill(0);
            let res = {
                let io = self.pcm.io_bytes();
                io.writei(&self.scratch[..n_bytes])
            };
            match res {
                Ok(n) => {
                    written += n;
                    if n < chunk {
                        break;
                    }
                }
                Err(err) if err.errno() == libc::EAGAIN => break,
                Err(err) if err.errno() == libc::EPIPE || err.errno() == libc::ESTRPIPE => {
                    self.recover(err)?;
                    break;
                }
                Err(err) => return Err(AlsaError::Alsa(err)),
            }
        }
        Ok(written)
    }
}

// Research harness only (`classab-research`). At the end of the file so the
// production code's line numbers, and so the default build, do not change.
#[cfg(feature = "classab-research")]
impl AlsaOutput {
    /// The software parameters in force: `avail_min`, start and stop
    /// thresholds, in frames.
    #[doc(hidden)]
    pub fn measurement_thresholds(&self) -> Result<(i64, i64, i64)> {
        let sw = self.pcm.sw_params_current()?;
        Ok((
            sw.get_avail_min()?,
            sw.get_start_threshold()?,
            sw.get_stop_threshold()?,
        ))
    }
}

/// [`AlsaOutput`] as the driver's output ([`PcmSink`]).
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

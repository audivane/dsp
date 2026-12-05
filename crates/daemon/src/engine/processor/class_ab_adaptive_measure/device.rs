//! Direct, nonblocking playback of silence on a spare hardware PCM, with the
//! engine's own ALSA settings (three periods, `avail_min` one period,
//! explicit start after a silence prefill, the default stop threshold).

use super::{Format, csv};
use anyhow::{Context, Result, bail, ensure};
use audivane_io_alsa::{AlsaConfig, AlsaOutput, OpenPcm};
use audivane_io_pw::engine_driver::prefill_periods;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Accepts only an explicit hardware playback name, `hw:CARD=<id>,DEV=0`.
pub(super) fn hardware_name(name: &str) -> Result<String, String> {
    let card = name
        .strip_prefix("hw:CARD=")
        .and_then(|s| s.strip_suffix(",DEV=0"))
        .filter(|s| !s.is_empty() && s.as_bytes()[0].is_ascii_alphabetic())
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    if card.is_none() {
        return Err("use the explicit hardware playback name hw:CARD=<card ID>,DEV=0".into());
    }
    Ok(name.into())
}

/// One callback's transfer record.
#[derive(Default)]
pub(super) struct Transfer {
    pub prewrite_avail: Option<u32>,
    pub prewrite_delay: Option<i64>,
    pub xruns: u64,
    pub restarts_before_render: u32,
    pub restart_after_render: bool,
    pub written: Option<usize>,
}

pub(super) struct Device {
    pcm: AlsaOutput,
    silence: Vec<i32>,
    prefill_periods: u32,
    frames: u32,
}

impl Device {
    /// Opens `name` once (a busy device is an error, never retried or
    /// replaced) at the format's rate and period, stereo, as the engine
    /// configures its DACs.
    pub fn open(name: &str, format: Format) -> Result<Self> {
        let config = AlsaConfig {
            device: name.to_string(),
            rate: format.rate,
            channels: 2,
            period_frames: format.frames as u32,
            ..AlsaConfig::default()
        };
        let mut pcm = OpenPcm::open_measurement(&config).with_context(|| {
            format!(
                "opening playback on {name} at {} Hz, {} frames per period (busy or unsupported; nothing else is tried)",
                config.rate, config.period_frames
            )
        })?;
        let params = pcm.params();
        ensure!(
            params.period_frames == config.period_frames && params.rate == config.rate,
            "{name} negotiated {} Hz and {} period frames, requested {} Hz and {}",
            params.rate,
            params.period_frames,
            config.rate,
            config.period_frames
        );
        pcm.set_suspend_recovery(false);
        Ok(Self {
            pcm,
            silence: vec![0; format.frames * 2],
            prefill_periods: prefill_periods(params.buffer_frames, params.period_frames),
            frames: params.period_frames,
        })
    }

    pub fn record_settings(&self, dir: &Path, name: &str) -> Result<()> {
        let params = self.pcm.params();
        let (avail_min, start, stop) = self.pcm.measurement_thresholds()?;
        let mut out = csv(
            dir,
            "device.csv",
            "device,format,rate,channels,device_channels,period_frames,requested_buffer_frames,buffer_frames,avail_min,start_threshold,stop_threshold,prefill_periods,output",
        )?;
        writeln!(
            out,
            "{name},{:?},{},{},{},{},{},{},{avail_min},{start},{stop},{},silence",
            params.format,
            params.rate,
            params.channels,
            params.device_channels,
            params.period_frames,
            AlsaConfig::default().buffer_periods * self.frames,
            params.buffer_frames,
            self.prefill_periods,
        )?;
        out.flush()?;
        Ok(())
    }

    pub fn start(&mut self) -> Result<()> {
        for _ in 0..self.prefill_periods {
            let n = self.pcm.write_silence(self.frames)?;
            // After an underrun the restart flag stays set until `start`, so
            // only the frame count shows a failed prefill.
            ensure!(
                n == self.frames as usize,
                "playback silence prefill wrote {n}/{} frames",
                self.frames
            );
        }
        self.pcm.start()?;
        Ok(())
    }

    pub fn xruns(&self) -> u64 {
        self.pcm.xruns()
    }

    /// Waits until a whole period is writable; returns the writable frames.
    pub fn wait(&mut self, transfer: &mut Transfer) -> Result<u32> {
        let limit = Instant::now() + IO_TIMEOUT;
        while Instant::now() < limit {
            if !self.pcm.needs_restart() {
                let avail = self.pcm.avail()?;
                if !self.pcm.needs_restart() && avail >= self.frames {
                    return Ok(avail);
                }
            }
            if self.pcm.needs_restart() {
                self.start().context("restarting playback before render")?;
                transfer.restarts_before_render += 1;
            } else {
                self.pcm.wait_for_period(50)?;
            }
        }
        bail!("timed out waiting for a full playback period")
    }

    /// Writes one period of silence.
    pub fn write(&mut self, transfer: &mut Transfer) -> Result<()> {
        let (avail, delay) = self.pcm.avail_and_delay()?;
        // A query that recovered an XRUN reports the newly prepared buffer.
        // The old stream's pre-write position is unavailable for that block.
        if self.pcm.needs_restart() {
            transfer.written = Some(0);
            return Ok(());
        }
        transfer.prewrite_avail = Some(avail);
        transfer.prewrite_delay = Some(delay);
        let limit = Instant::now() + IO_TIMEOUT;
        let n = self
            .pcm
            .write_i32_all_until(&self.silence, || Instant::now() >= limit)?;
        transfer.written = Some(n);
        ensure!(
            n == self.frames as usize || self.pcm.needs_restart(),
            "playback wrote {n}/{} frames without an underrun",
            self.frames
        );
        Ok(())
    }

    pub fn finish_transfer(&mut self, transfer: &mut Transfer, xruns_before: u64) -> Result<()> {
        transfer.xruns = self.xruns() - xruns_before;
        if self.pcm.needs_restart() {
            self.start()
                .context("restarting playback after an incomplete write")?;
            transfer.restart_after_render = true;
        }
        Ok(())
    }
}

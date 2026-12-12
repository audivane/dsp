//! Open the follower PCM, build for its landing and run playback until it closes.

use super::controls::FollowerControls;
use super::device::{
    FollowerPcmOpen, LadderFn, PlatformFollowerPcm, RunExit, fault_text, publish_playable,
    run_device,
};
use super::rt::{FollowerParams, FollowerRt};
use super::status::{FollowerState, FollowerStatus};
use super::swaps::{ChainSwaps, PlaybackIdentity};
use crate::engine::ir::ConvolutionSources;
use crate::engine::processor::ActiveChain;
use crate::engine::tee::{TeeReader, TeeShared};
use crate::engine::workers::FollowerWorker;
use crate::platform::rt as thread_rt;
use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_io_core::lifecycle::Rungs;
use audivane_protocol::ipc::{self, DeviceCapabilities, EngineConfig};
use audivane_protocol::{RateRatio, SampleFormat};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The follower thread's real-time priority: one below the master's (20).
pub const FOLLOWER_RT_PRIORITY: u32 = 19;

/// Builds a follower's chain from its config slot for its device: the
/// graph rate, the ratio it opened at and its sample format (off the audio
/// path).
pub(crate) type ChainBuilder = Arc<
    dyn Fn(
            &EngineConfig,
            u32,
            RateRatio,
            SampleFormat,
            u32,
            Option<&FollowerWorker>,
            Option<&KernelRates>,
        ) -> Result<BuiltFollowerChain, ChainBuildError>
        + Send
        + Sync,
>;

pub(crate) struct BuiltFollowerChain {
    pub chain: ActiveChain,
    pub convolution: ConvolutionSources,
}

#[derive(Debug)]
pub enum ChainBuildError {
    Landing(String),
    Other(String),
}

impl std::fmt::Display for ChainBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Landing(s) | Self::Other(s) => f.write_str(s),
        }
    }
}

/// A follower's period in graph frames for `period_ms` at `graph_rate` and
/// the ratio it asks for: the power of two of device frames nearest
/// `period_ms` at that device rate (5 ms: 4096 frames at 768 kHz, 256 at
/// 48 kHz), in graph frames (the device's open scales it back by the ratio
/// it lands at), within 32..=8192.
pub fn period_graph_for(period_ms: f64, graph_rate: u32, desired: RateRatio) -> u32 {
    let ms = if period_ms.is_finite() && period_ms > 0.0 {
        period_ms
    } else {
        ipc::FOLLOWER_DEFAULT_PERIOD_MS
    };
    let out_rate = f64::from(desired.output_rate(graph_rate).unwrap_or(graph_rate));
    let frames = (ms * 1e-3 * out_rate).max(1.0);
    let pow2 = frames.log2().round().exp2();
    let graph = (pow2 * f64::from(desired.down.max(1)) / f64::from(desired.up.max(1))).round();
    graph.clamp(32.0, 8192.0) as u32
}

pub(super) struct ChainRequest {
    pub(super) config: EngineConfig,
    /// The inputs of the latest accepted chain for this configuration.
    pub(super) convolution: Option<ConvolutionSources>,
    pub(super) worker: Option<Arc<FollowerWorker>>,
}

impl ChainRequest {
    pub(super) fn new(config: EngineConfig) -> Self {
        Self {
            config,
            convolution: None,
            worker: None,
        }
    }
}

/// The landing published while a follower's PCM is open.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct OpenedAt {
    pub(super) graph_rate: u32,
    pub(super) ratio: RateRatio,
    pub(super) format: SampleFormat,
    /// This PCM open, independent of the chain's config generation.
    pub(super) open_generation: u32,
    /// A build refusal displaced this open from its preferred landing.
    pub(super) landing_displaced: bool,
    /// Negotiated period in device frames.
    pub(super) pcm_period_frames: u32,
}

const PCM_REPROBE_DELAY: Duration = Duration::from_secs(2);

struct LandingRefusals {
    key: (u32, u32, Option<Arc<DeviceCapabilities>>),
    measured_price: bool,
    ratios: Rungs,
    last_error: Option<String>,
    next_probe: Option<Instant>,
}

impl Default for LandingRefusals {
    fn default() -> Self {
        Self {
            key: (0, 0, None),
            measured_price: false,
            ratios: Rungs::EMPTY,
            last_error: None,
            next_probe: None,
        }
    }
}

impl LandingRefusals {
    fn refresh(&mut self, rate: u32, generation: u32, caps: Option<Arc<DeviceCapabilities>>) {
        let key = (rate, generation, caps);
        if self.key != key {
            self.key = key;
            self.clear_refusals();
        }
    }

    fn refresh_price(&mut self, measured: bool) {
        if self.pricing_changed(measured) {
            self.measured_price = measured;
            self.clear_refusals();
        }
    }

    fn pricing_changed(&self, measured: bool) -> bool {
        self.measured_price != measured
    }

    fn clear_refusals(&mut self) {
        self.ratios = Rungs::EMPTY;
        self.last_error = None;
    }

    fn schedule_reprobe(&mut self, now: Instant) {
        self.next_probe.get_or_insert(now + PCM_REPROBE_DELAY);
    }

    fn reprobe_if_due(
        &mut self,
        now: Instant,
        requested: bool,
        probe: impl FnOnce() -> Option<Arc<DeviceCapabilities>>,
    ) -> Option<Arc<DeviceCapabilities>> {
        if !requested && self.next_probe.is_none_or(|at| now < at) {
            return None;
        }
        self.next_probe = None;
        let caps = probe()?;
        // A failed probe or a repeat of the old capabilities leaves the
        // old refusals intact. Only a different successful probe clears them.
        self.refresh(self.key.0, self.key.1, Some(caps.clone()));
        Some(caps)
    }

    fn open_chain<T, C>(
        &mut self,
        mut open: impl FnMut(
            &Rungs,
        ) -> Result<
            (T, RateRatio, SampleFormat, Option<Arc<DeviceCapabilities>>),
            OpenFailure,
        >,
        mut build: impl FnMut(&T, RateRatio, SampleFormat) -> Result<C, ChainBuildError>,
    ) -> Result<(T, C), OpenFailure> {
        loop {
            let (pcm, ratio, format, caps) = match open(&self.ratios) {
                Err(e @ (OpenFailure::Device(_) | OpenFailure::Exhausted)) => {
                    // A replug can leave a stale plan or a blind ladder
                    // with no PCM the device will open.
                    self.schedule_reprobe(Instant::now());
                    return Err(e);
                }
                result => result?,
            };
            self.refresh(self.key.0, self.key.1, caps);
            match build(&pcm, ratio, format) {
                Ok(chain) => {
                    self.next_probe = None;
                    return Ok((pcm, chain));
                }
                Err(ChainBuildError::Landing(e))
                    if !self.ratios.contains(ratio)
                        && self.ratios.as_slice().len()
                            < audivane_io_core::lifecycle::MAX_RUNGS =>
                {
                    self.ratios.push(ratio);
                    self.last_error = Some(e);
                    drop(pcm);
                }
                Err(e) => return Err(OpenFailure::Chain(e.to_string())),
            }
        }
    }
}

enum OpenFailure {
    Superseded,
    Exhausted,
    Device(String),
    Chain(String),
}

/// What a follower thread needs.
pub(super) struct ThreadArgs {
    pub(super) device: String,
    pub(super) reader: TeeReader,
    pub(super) shared: TeeShared,
    pub(super) config: Arc<Mutex<ChainRequest>>,
    pub(super) build: ChainBuilder,
    pub(super) period_graph: Option<u32>,
    pub(super) buffer_periods: u32,
    pub(super) status: Arc<FollowerStatus>,
    pub(super) controls: Arc<FollowerControls>,
    pub(super) ladder: LadderFn,
    pub(super) opened: Arc<Mutex<Option<OpenedAt>>>,
    pub(super) swaps: ChainSwaps,
}

/// Register before promoting, and clear the TID even if the playback loop
/// unwinds. Both ends of a pair can be demoted by SIGXCPU.
struct PlaybackPriority<'a> {
    tid: Option<i32>,
    worker: Option<&'a FollowerWorker>,
}

impl<'a> PlaybackPriority<'a> {
    fn enter(device: &str, worker: Option<&'a FollowerWorker>) -> Self {
        let tid = thread_rt::register_helper_thread();
        let guard = Self { tid, worker };
        if let Some(worker) = worker {
            worker.set_owner(tid);
        }
        if tid.is_none() || thread_rt::try_promote_current_thread_rt(FOLLOWER_RT_PRIORITY).is_none()
        {
            log::warn!("follower {device}: no real-time priority");
        }
        guard
    }
}

impl Drop for PlaybackPriority<'_> {
    fn drop(&mut self) {
        let _ = thread_rt::demote_current_thread();
        if let Some(worker) = self.worker {
            worker.set_owner(None);
        }
        if let Some(tid) = self.tid {
            thread_rt::unregister_helper_thread(tid);
        }
    }
}

/// Sleep `total` in short steps, returning early on a stop.
fn nap(controls: &FollowerControls, total: Duration) {
    nap_until(controls, total, || false);
}

fn nap_until(controls: &FollowerControls, total: Duration, ready: impl Fn() -> bool) -> bool {
    let step = Duration::from_millis(20);
    let mut left = total;
    while !controls.stopping() {
        if ready() {
            return true;
        }
        if left.is_zero() {
            break;
        }
        let d = left.min(step);
        std::thread::sleep(d);
        left -= d;
    }
    false
}

/// The follower thread: open, build, play; on a loss or a rate change,
/// close and do it again.
pub(super) fn follower_thread(a: ThreadArgs) {
    #[cfg(target_os = "linux")]
    audivane_io_alsa::silence_alsa_lib_on_this_thread();
    let ThreadArgs {
        device,
        reader,
        shared,
        config,
        build,
        period_graph,
        buffer_periods,
        status,
        controls,
        ladder,
        opened,
        swaps,
    } = a;
    let mut reader = Some(reader);
    let mut swaps = Some(swaps);
    let set_opened = |o: Option<OpenedAt>| {
        if let Ok(mut g) = opened.lock() {
            *g = o;
        }
    };
    let mut first = true;
    // The device's probe, kept across reopens (it holds the same device).
    let mut caps: Option<Arc<DeviceCapabilities>> = None;
    let mut refusals = LandingRefusals::default();
    let mut probe_on_reopen = false;
    let mut device_lost = false;
    while !controls.stopping() {
        if controls.yielded() {
            status.set_state(FollowerState::Off);
            nap(&controls, Duration::from_millis(50));
            continue;
        }
        let graph_rate = shared.graph_rate.load(Ordering::Relaxed);
        if graph_rate == 0 {
            nap(&controls, Duration::from_millis(50));
            continue;
        }
        if !first {
            status.reopens.fetch_add(1, Ordering::Relaxed);
        }
        first = false;
        status.clear_auto_solver_rate();
        status.set_state(FollowerState::Opening);
        let open = (status.reopens.load(Ordering::Relaxed) as u32).wrapping_add(1);
        let (cfg, worker, identity) = match config.lock() {
            Ok(c) => (
                c.config.clone(),
                c.worker.clone(),
                PlaybackIdentity {
                    open,
                    config: status.config_generation.load(Ordering::Acquire),
                },
            ),
            Err(_) => break,
        };
        let worker_open = worker.as_deref().map(FollowerWorker::prepare_for_open);
        let measured = crate::control::cpu_budget::measured();
        refusals.refresh_price(measured.is_some());
        refusals.refresh(graph_rate, identity.config, caps.clone());
        // The run loop already consumes requests it sees while playing.
        // A reopen requested while off can also refresh a closed device.
        let requested = controls.take_reopen() | std::mem::take(&mut probe_on_reopen);
        if let Some(new_caps) = refusals.reprobe_if_due(Instant::now(), requested, || {
            PlatformFollowerPcm::probe(&device, &controls)
        }) {
            caps = Some(new_caps);
        }
        let mut worker_deferred = false;
        let result = refusals.open_chain(
            |refused| {
                if controls.stopping()
                    || controls.yielded()
                    || shared.graph_rate.load(Ordering::Relaxed) != graph_rate
                    || status.config_generation.load(Ordering::Acquire) != identity.config
                {
                    return Err(OpenFailure::Superseded);
                }
                let raw_caps = caps.as_deref();
                let had_caps = raw_caps.is_some();
                let view = raw_caps
                    .map(|c| crate::control::follower_chain::output_view(c, cfg.output_channels));
                let ladder_at = |view: Option<&DeviceCapabilities>| {
                    let mut choices = ladder(&cfg, graph_rate, view);
                    if had_caps || view.is_none() {
                        choices.retain(|&ratio| !refused.contains(ratio));
                    }
                    choices
                };
                let choices = ladder_at(view.as_ref());
                let desired = choices.first().copied().ok_or(OpenFailure::Exhausted)?;
                if raw_caps
                    .and_then(|c| {
                        crate::control::follower_chain::probed_landing(
                            c, &cfg, graph_rate, &choices,
                        )
                    })
                    .is_some_and(|plan| plan.is_err())
                {
                    return Err(OpenFailure::Exhausted);
                }
                // The device period is independent of the master's chain quantum.
                let period_graph = period_graph
                    .unwrap_or_else(|| period_graph_for(controls.period_ms(), graph_rate, desired));
                let open = PlatformFollowerPcm::open(
                    &device,
                    graph_rate,
                    &ladder_at,
                    period_graph,
                    buffer_periods,
                    cfg.output_channels,
                    &mut caps,
                    &controls,
                )
                .map_err(OpenFailure::Device)?;
                let (ratio, format) = (open.ratio, open.format);
                Ok((open, ratio, format, caps.clone()))
            },
            |pcm, ratio, format| {
                // Skip layout preparation while the worker is unavailable.
                // Pickup can reopen after the first audible writes.
                let ready = worker.as_deref().filter(|worker| worker.ready());
                worker_deferred = worker.is_some() && ready.is_none();
                build(&cfg, graph_rate, ratio, format, pcm.period, ready, measured)
            },
        );
        if let Some(c) = caps.as_ref() {
            status.set_caps(Arc::clone(c));
        }
        publish_playable(&status, caps.as_deref(), &cfg, &ladder);
        let (
            FollowerPcmOpen {
                mut pcm,
                output_pair,
                ratio,
                format,
                period,
                buffer,
                device_channels,
                device_channels_max,
            },
            BuiltFollowerChain { chain, convolution },
        ) = match result {
            Ok(result) => result,
            Err(OpenFailure::Superseded) => continue,
            Err(_) if controls.yielded() => continue,
            Err(OpenFailure::Device(e)) => {
                device_lost = true;
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                nap(&controls, PCM_REPROBE_DELAY);
                while !controls.stopping() && !crate::platform::devices::device_present(&device) {
                    probe_on_reopen = true;
                    nap(&controls, Duration::from_secs(1));
                }
                continue;
            }
            Err(OpenFailure::Exhausted) => {
                let reason = refusals.last_error.as_ref().map_or_else(
                    || "no remaining playback ratio".to_string(),
                    |e| format!("chain: {e}"),
                );
                status.set_error(Some(reason));
                status.set_state(FollowerState::Off);
                // A published price can make a floor refusal viable.
                nap_until(&controls, PCM_REPROBE_DELAY, || {
                    refusals.pricing_changed(crate::control::cpu_budget::measured().is_some())
                });
                continue;
            }
            Err(OpenFailure::Chain(e)) => {
                log::warn!("follower {device}: chain not built: {e}");
                status.set_error(Some(format!("chain: {e}")));
                status.set_state(FollowerState::Off);
                if !crate::platform::devices::device_present(&device) {
                    probe_on_reopen = true;
                }
                nap(&controls, Duration::from_secs(2));
                continue;
            }
        };
        status
            .device_channels
            .store(u64::from(device_channels), Ordering::Relaxed);
        status
            .device_channels_max
            .store(u64::from(device_channels_max), Ordering::Relaxed);
        let params = FollowerParams {
            graph_rate,
            channels: 2,
            device_rate: ratio.output_rate(graph_rate).unwrap_or(graph_rate),
            period: period as usize,
            buffer: buffer as usize,
            ratio,
        };
        // A config edit during open could see no live landing to update.
        // Publish the open while holding the request slot or try its newer generation.
        let Ok(mut publish) = config.lock() else {
            break;
        };
        if status.config_generation.load(Ordering::Acquire) != identity.config {
            continue;
        }
        let Some(rd) = reader.take() else { break };
        let mut rt = match FollowerRt::new(
            params,
            rd,
            shared.clone(),
            chain,
            Arc::clone(&status),
            Arc::clone(&controls),
        ) {
            Ok(rt) => rt,
            Err(e) => {
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                // The reader went with the failed build: nothing to play
                // from any more.
                break;
            }
        };
        // Chains built for an earlier open: this one is built from the
        // latest config already.
        if let Some(s) = swaps.as_mut() {
            while let Ok(c) = s.incoming.pop() {
                drop(c);
            }
        }
        rt.set_swaps(swaps.take());
        rt.set_playback_identity(identity);
        rt.set_pcm_bits(format.bits());
        rt.set_measurement_output_pair(output_pair);
        publish.convolution = Some(convolution);
        set_opened(Some(OpenedAt {
            graph_rate,
            ratio,
            format,
            open_generation: open,
            landing_displaced: !refusals.ratios.as_slice().is_empty(),
            pcm_period_frames: period,
        }));
        status.worker_can_reopen.store(false, Ordering::Relaxed);
        let worker_pending = publish.worker.as_ref().is_some_and(|assigned| {
            worker
                .as_ref()
                .is_none_or(|snapshot| !Arc::ptr_eq(assigned, snapshot))
                || worker_deferred
        });
        if worker_pending && let Some(worker) = &publish.worker {
            worker.set_pending_pickup(true);
        }
        status
            .worker_pending
            .store(worker_pending, Ordering::Release);
        drop(publish);
        if !worker_pending {
            rt.set_worker(worker.clone());
        }
        status.set_error(None);
        if std::mem::take(&mut device_lost) {
            status.device_rejoined.store(true, Ordering::Release);
        }
        let priority = PlaybackPriority::enter(&device, worker.as_deref());
        if let Some(open) = &worker_open {
            open.playing();
        }
        let exit = run_device(&mut pcm, &mut rt, &controls);
        drop(priority);
        status.clear_auto_solver_rate();
        // Use the assignment's lock order so a racing assignment cannot
        // reserve a worker for a closed PCM.
        {
            let request = config.lock().unwrap();
            set_opened(None);
            status.worker_can_reopen.store(false, Ordering::Relaxed);
            if status.worker_pending.swap(false, Ordering::AcqRel)
                && let Some(worker) = &request.worker
            {
                worker.set_pending_pickup(false);
            }
        }
        drop(worker_open);
        status.publish_playing(PlaybackIdentity::default());
        rt.measurement_device_closing();
        drop(pcm);
        rt.measurement_device_closed();
        let (rd, sw) = rt.into_parts();
        reader = Some(rd);
        swaps = sw;
        match exit {
            RunExit::Stopped => break,
            RunExit::Rebuild | RunExit::Yielded => {}
            RunExit::Lost(errno) => {
                probe_on_reopen = true;
                device_lost = true;
                // Off the audio loop and demoted: format it, and a
                // suspended device recovers by the reopen.
                let e = fault_text(errno);
                log::warn!("follower {device}: lost ({e})");
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                nap(&controls, Duration::from_millis(500));
                while !controls.stopping() && !crate::platform::devices::device_present(&device) {
                    nap(&controls, Duration::from_secs(1));
                }
            }
        }
    }
    status.audible.store(false, Ordering::Relaxed);
    if controls.stopping() {
        status.set_state(FollowerState::Off);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_follower_landing_steps_down_and_is_kept_until_inputs_change() {
        use std::cell::{Cell, RefCell};

        let high = RateRatio::from_rates(44_100, 3_072_000);
        let low = RateRatio::from_rates(44_100, 1_536_000);
        let caps = Arc::new(DeviceCapabilities {
            device: "hw:CARD=USB,DEV=0".into(),
            ..Default::default()
        });
        let builds = RefCell::new(Vec::new());
        let high_open = Cell::new(false);
        struct Pcm<'a>(&'a Cell<bool>);
        impl Drop for Pcm<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let open = |refused: &Rungs| {
            let ratio = [high, low]
                .into_iter()
                .find(|&r| !refused.contains(r))
                .ok_or(OpenFailure::Exhausted)?;
            assert!(!high_open.replace(true));
            Ok((
                Pcm(&high_open),
                ratio,
                SampleFormat::S32,
                Some(caps.clone()),
            ))
        };
        let build = |_: &Pcm<'_>, ratio, _| {
            builds.borrow_mut().push(ratio);
            if ratio == high {
                return Err(ChainBuildError::Landing("callback too heavy".into()));
            }
            Ok(ratio)
        };
        let mut retry = LandingRefusals::default();
        retry.refresh(44_100, 1, Some(caps.clone()));
        let (pcm, ratio) = retry.open_chain(open, build).ok().unwrap();
        assert_eq!(ratio, low);
        drop(pcm);
        assert_eq!(*builds.borrow(), [high, low]);

        retry.refresh(44_100, 1, Some(caps.clone()));
        drop(retry.open_chain(open, build).ok().unwrap());
        assert_eq!(*builds.borrow(), [high, low, low]);
        retry.refresh(44_100, 2, Some(caps.clone()));
        assert!(!retry.ratios.contains(high));
        retry.ratios.push(high);
        retry.refresh(48_000, 2, Some(caps));
        assert!(!retry.ratios.contains(high));
        retry.ratios.push(high);
        retry.refresh(48_000, 2, Some(Arc::new(DeviceCapabilities::default())));
        assert!(!retry.ratios.contains(high));
    }

    fn mock_follower_caps(rates: &[u32]) -> Arc<DeviceCapabilities> {
        use audivane_protocol::ipc::{FormatCapability, RateCapability};
        Arc::new(DeviceCapabilities {
            device: "hw:CARD=USB,DEV=0".into(),
            channels: 2,
            rates: rates
                .iter()
                .map(|&rate| RateCapability {
                    rate,
                    formats: vec![FormatCapability {
                        format: SampleFormat::S32,
                        sbits: Some(32),
                    }],
                })
                .collect(),
            ..Default::default()
        })
    }

    #[test]
    fn an_exhausted_follower_reprobes_while_present_and_reuses_identical_refusals() {
        use std::cell::{Cell, RefCell};

        let high = RateRatio::from_rates(44_100, 3_072_000);
        let low = RateRatio::from_rates(44_100, 1_536_000);
        let initial = mock_follower_caps(&[3_072_000]);
        let actual_caps = RefCell::new(initial.clone());
        let cached_caps = RefCell::new(initial.clone());
        let opens = RefCell::new(Vec::new());
        let probes = Cell::new(0);
        let cfg = EngineConfig::default();
        let open = |refused: &Rungs| {
            let cached = cached_caps.borrow().clone();
            let ladder: Vec<_> = [high, low]
                .into_iter()
                .filter(|&r| !refused.contains(r))
                .collect();
            let (ratio, format) =
                crate::control::follower_chain::probed_landing(&cached, &cfg, 44_100, &ladder)
                    .ok_or(OpenFailure::Exhausted)?
                    .map_err(|_| OpenFailure::Exhausted)?;
            opens.borrow_mut().push(ratio);
            Ok(((), ratio, format, Some(cached)))
        };
        let build = |_: &(), ratio, _| {
            if ratio == high {
                Err(ChainBuildError::Landing("callback too heavy".into()))
            } else {
                Ok(ratio)
            }
        };
        let probe = || {
            probes.set(probes.get() + 1);
            let fresh = actual_caps.borrow().clone();
            *cached_caps.borrow_mut() = fresh.clone();
            Some(fresh)
        };

        let mut state = LandingRefusals::default();
        state.refresh(44_100, 1, Some(initial.clone()));
        let now = Instant::now();
        assert!(matches!(
            state.open_chain(open, build),
            Err(OpenFailure::Exhausted)
        ));
        assert!(state.reprobe_if_due(now, false, probe).is_none());
        assert_eq!(probes.get(), 0);

        let next = state.next_probe.expect("exhaustion schedules a probe");
        assert_eq!(state.reprobe_if_due(next, false, probe), Some(initial));
        assert!(matches!(
            state.open_chain(open, build),
            Err(OpenFailure::Exhausted)
        ));
        assert_eq!(*opens.borrow(), [high]);

        *actual_caps.borrow_mut() = mock_follower_caps(&[3_072_000, 1_536_000]);
        let next = state
            .next_probe
            .expect("exhaustion schedules another probe");
        assert!(state.reprobe_if_due(next, false, probe).is_some());
        assert_eq!(state.open_chain(open, build).ok(), Some(((), low)));
        assert_eq!(*opens.borrow(), [high, high, low]);
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn failed_follower_pcm_open_reprobes_stale_planned_and_blind_ladders() {
        use std::cell::{Cell, RefCell};

        let high = RateRatio::from_rates(44_100, 3_072_000);
        let stale = RateRatio::from_rates(44_100, 48_000);
        let recovered = RateRatio::from_rates(44_100, 96_000);
        let cfg = EngineConfig::default();

        for blind in [false, true] {
            let initial = if blind {
                mock_follower_caps(&[])
            } else {
                mock_follower_caps(&[3_072_000, 48_000])
            };
            let fresh = mock_follower_caps(&[96_000]);
            let cached = RefCell::new(initial.clone());
            let replugged = Cell::new(false);
            let attempts = RefCell::new(Vec::new());
            let open = |refused: &Rungs| {
                let caps = cached.borrow().clone();
                let ladder = [high, stale, recovered];
                let candidates = if caps.rates.is_empty() {
                    &ladder[..2]
                } else {
                    &ladder[..]
                };
                let candidates: Vec<_> = candidates
                    .iter()
                    .copied()
                    .filter(|&ratio| !refused.contains(ratio))
                    .collect();
                let ratio = match crate::control::follower_chain::probed_landing(
                    &caps,
                    &cfg,
                    44_100,
                    &candidates,
                ) {
                    Some(plan) => plan.map_err(|_| OpenFailure::Exhausted)?.0,
                    None => candidates.first().copied().ok_or(OpenFailure::Exhausted)?,
                };
                attempts.borrow_mut().push(ratio);
                if replugged.get() && ratio != recovered {
                    return Err(OpenFailure::Device("PCM rejected the old rate".into()));
                }
                Ok(((), ratio, SampleFormat::S32, Some(caps)))
            };
            let build = |_: &(), ratio, _| {
                if ratio == high {
                    replugged.set(true);
                    Err(ChainBuildError::Landing("callback too heavy".into()))
                } else {
                    Ok(ratio)
                }
            };
            let mut state = LandingRefusals::default();
            state.refresh(44_100, 1, Some(initial.clone()));

            for probe in [None, Some(initial.clone())] {
                assert!(matches!(
                    state.open_chain(open, build),
                    Err(OpenFailure::Device(_))
                ));
                let due = state
                    .next_probe
                    .expect("a PCM open failure schedules a probe");
                assert!(
                    state
                        .reprobe_if_due(due - Duration::from_millis(1), false, || {
                            panic!("the probe must respect the backoff")
                        })
                        .is_none()
                );
                assert_eq!(state.reprobe_if_due(due, false, || probe.clone()), probe);
                assert!(state.ratios.contains(high));
            }

            assert!(matches!(
                state.open_chain(open, build),
                Err(OpenFailure::Device(_))
            ));
            let due = state.next_probe.unwrap();
            *cached.borrow_mut() = state
                .reprobe_if_due(due, false, || Some(fresh.clone()))
                .unwrap();
            assert!(!state.ratios.contains(high));
            assert_eq!(state.open_chain(open, build).ok(), Some(((), recovered)));
            assert_eq!(*attempts.borrow(), [high, stale, stale, stale, recovered]);
        }
    }

    #[test]
    fn measured_follower_price_retries_an_exhausted_floor_landing() {
        use std::cell::Cell;

        let ratio = RateRatio::integer(64);
        let caps = mock_follower_caps(&[2_822_400]);
        let open = |refused: &Rungs| {
            if refused.contains(ratio) {
                Err(OpenFailure::Exhausted)
            } else {
                Ok(((), ratio, SampleFormat::S32, Some(caps.clone())))
            }
        };
        let mut refusals = LandingRefusals::default();
        refusals.refresh(44_100, 1, Some(caps.clone()));
        let measured = Cell::new(false);
        let build = |_: &(), ratio, _| {
            if measured.get() {
                Ok(ratio)
            } else {
                Err(ChainBuildError::Landing(
                    "floor-priced shared stage exceeds budget".into(),
                ))
            }
        };
        assert!(matches!(
            refusals.open_chain(open, build),
            Err(OpenFailure::Exhausted)
        ));

        // The measurement arrives in the existing off-state retry sleep.
        let polls = Cell::new(0);
        assert!(nap_until(
            &FollowerControls::new(0.0, 0.0),
            PCM_REPROBE_DELAY,
            || {
                polls.set(polls.get() + 1);
                measured.set(polls.get() == 2);
                refusals.pricing_changed(measured.get())
            }
        ));
        assert_eq!(polls.get(), 2);
        refusals.refresh_price(measured.get());
        refusals.refresh(44_100, 1, Some(caps.clone()));
        assert_eq!(refusals.open_chain(open, build).ok(), Some(((), ratio)));
    }
}

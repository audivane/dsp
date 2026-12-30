//! The driver on a fake system: a DAC that keeps time with the clock and
//! records what it is given, and the software endpoints. Real time, short
//! periods (10 ms).

use crate::Driver;
use crate::endpoint::{EP_DIRECT, EP_DSP, EndpointBackend, EpState, Exchange};
use crate::soft::{SoftCore, SoftEndpoints};
use crate::system::{CmdEvent, Dac, DacError, DacParams, DacSystem, OpenRequest, Reading, Wake};
use audivane_io_core::driver::{
    DriverHandle, EngineAudioProcessor, EngineDriverConfig, NegotiatedChain, RatioNegotiator,
};
use audivane_io_core::output_plan::RatioOpen;
use audivane_protocol::ipc::{
    DeviceCapabilities, EngineState, OutputChannels, RatePolicy, SinkChoice,
};
use audivane_protocol::{RateRatio, RateTarget, SampleFormat};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};

const PERIOD_MS: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenEvent {
    Planned(u64),
    Begin(u64),
    Open,
    End,
    SetClock(bool),
}

/// What the master clock told the processor, in order ([`World::clock`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClockEv {
    /// The fake DAC's reading: its open (index into [`World::opens`]),
    /// the frames written to it, the raw delay and whether it reported a
    /// clock gap.
    Reading {
        open: usize,
        written: u64,
        delay: i64,
        gap: bool,
    },
    /// `output_gap(frames)` on a processor that logs it.
    Gap(usize),
    /// `dac_read`: the frames that processor rendered and the delay given.
    Read { rendered: u64, delay: i64 },
}

/// What the fake platform does and saw (one test at a time).
#[derive(Default)]
pub(crate) struct World {
    core: Mutex<Option<Arc<SoftCore>>>,
    present: AtomicBool,
    /// Output rates the device plays.
    rates: Mutex<Vec<u32>>,
    /// Every sample written (silent periods are not recorded).
    pub(crate) written: Mutex<Vec<i32>>,
    silent_periods: AtomicU64,
    /// Output rate of each open.
    opens: Mutex<Vec<u32>>,
    /// Device of each open.
    devices: Mutex<Vec<String>>,
    endpoint_id: Mutex<Option<Arc<str>>>,
    starts: AtomicUsize,
    stops: AtomicUsize,
    /// The next wait fails as a lost device.
    lose: AtomicBool,
    busy: AtomicBool,
    /// Opens fail for good, but not for the format.
    exclusive_off: AtomicBool,
    busy_opens: AtomicUsize,
    probes: AtomicUsize,
    open_events: Mutex<Vec<OpenEvent>>,
    maintenance: Mutex<(usize, usize)>,
    block_open: Mutex<Option<mpsc::Receiver<()>>>,
    reopen_inhibit: Mutex<Option<Arc<AtomicUsize>>>,
    /// Streams the engine said the DAC plays (endpoint, `seq`), first time
    /// each.
    started: Mutex<Vec<(usize, u64)>>,
    /// The clock's readings and what a logging processor heard of them.
    clock: Mutex<Vec<ClockEv>>,
    /// Device period override, frames (0: 10 ms at the open's rate).
    period_frames: AtomicU32,
    /// Readings left that report a clock gap.
    clock_gaps: AtomicUsize,
    /// The device's underrun count.
    underruns: AtomicU64,
}

pub(crate) fn world() -> &'static World {
    static W: OnceLock<World> = OnceLock::new();
    W.get_or_init(World::default)
}

pub(crate) fn serial() -> MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn reset_world(rates: &[u32]) -> Arc<SoftCore> {
    let w = world();
    let core = SoftCore::new(2);
    *w.core.lock().unwrap() = Some(Arc::clone(&core));
    w.present.store(true, Ordering::SeqCst);
    *w.rates.lock().unwrap() = rates.to_vec();
    w.written.lock().unwrap().clear();
    w.started.lock().unwrap().clear();
    w.silent_periods.store(0, Ordering::SeqCst);
    w.opens.lock().unwrap().clear();
    w.devices.lock().unwrap().clear();
    *w.endpoint_id.lock().unwrap() = None;
    w.starts.store(0, Ordering::SeqCst);
    w.stops.store(0, Ordering::SeqCst);
    w.lose.store(false, Ordering::SeqCst);
    w.busy.store(false, Ordering::SeqCst);
    w.exclusive_off.store(false, Ordering::SeqCst);
    w.busy_opens.store(0, Ordering::SeqCst);
    w.probes.store(0, Ordering::SeqCst);
    w.open_events.lock().unwrap().clear();
    *w.maintenance.lock().unwrap() = (0, 0);
    *w.block_open.lock().unwrap() = None;
    *w.reopen_inhibit.lock().unwrap() = None;
    w.clock.lock().unwrap().clear();
    w.period_frames.store(0, Ordering::SeqCst);
    w.clock_gaps.store(0, Ordering::SeqCst);
    w.underruns.store(0, Ordering::SeqCst);
    core
}

pub(crate) struct FakeEvent {
    set: Mutex<bool>,
    cv: Condvar,
}

impl FakeEvent {
    fn wait_until(&self, until: Instant) -> bool {
        let mut g = self.set.lock().unwrap();
        loop {
            if std::mem::take(&mut *g) {
                return true;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            g = self.cv.wait_timeout(g, until - now).unwrap().0;
        }
    }
}

impl CmdEvent for FakeEvent {
    fn set(&self) {
        *self.set.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn wait(&self, timeout_ms: u32) -> bool {
        self.wait_until(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
    }
}

#[derive(Debug)]
pub(crate) struct FakeError(&'static str, bool);

impl std::fmt::Display for FakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl DacError for FakeError {
    fn is_lost(&self) -> bool {
        self.1
    }

    fn retry_open(&self) -> bool {
        self.is_lost() || self.0 == "device busy"
    }

    fn refuses_format(&self) -> bool {
        self.0 == "format refused"
    }
}

pub(crate) struct FakeDac {
    params: DacParams,
    endpoint_id: Arc<str>,
    output_pair: OutputChannels,
    next: Option<Instant>,
    /// Index of this open in [`World::opens`].
    open: usize,
    /// Frames written, silent periods included.
    frames: u64,
}

impl Dac for FakeDac {
    type Error = FakeError;
    type Event = FakeEvent;

    fn params(&self) -> DacParams {
        self.params
    }

    fn output_route(&self) -> (&Arc<str>, OutputChannels) {
        (&self.endpoint_id, self.output_pair)
    }

    fn start(&mut self) -> Result<(), FakeError> {
        world().starts.fetch_add(1, Ordering::SeqCst);
        self.next = Some(Instant::now() + Duration::from_millis(PERIOD_MS));
        Ok(())
    }

    fn stop_reset(&mut self) -> Result<(), FakeError> {
        world().stops.fetch_add(1, Ordering::SeqCst);
        self.next = None;
        Ok(())
    }

    fn wait(&mut self, cmd: &FakeEvent, timeout_ms: u32) -> Result<Wake, FakeError> {
        if world().lose.swap(false, Ordering::SeqCst) {
            return Err(FakeError("device lost", true));
        }
        let Some(next) = self.next else {
            return Ok(if cmd.wait(timeout_ms) {
                Wake::Command
            } else {
                Wake::Timeout
            });
        };
        if cmd.wait_until(next) {
            return Ok(Wake::Command);
        }
        self.next = Some(next + Duration::from_millis(PERIOD_MS));
        Ok(Wake::Buffer)
    }

    fn reading(&mut self) -> Result<Reading, FakeError> {
        let w = world();
        let gap = w
            .clock_gaps
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        let delay = i64::from(self.params.period_frames);
        w.clock.lock().unwrap().push(ClockEv::Reading {
            open: self.open,
            written: self.frames,
            delay,
            gap,
        });
        let qpc_ns = FakeSystem::now_ns();
        Ok(Reading {
            delay_frames: delay,
            qpc_ns,
            sync_qpc_ns: (!gap).then_some(qpc_ns),
            clock_gap: gap,
        })
    }

    fn write(&mut self, samples: &[i32], tap: &mut dyn FnMut(&[u8])) -> Result<(), FakeError> {
        assert_eq!(
            samples.len(),
            (self.params.period_frames * self.params.channels) as usize
        );
        tap(&[]);
        world().written.lock().unwrap().extend_from_slice(samples);
        self.frames += u64::from(self.params.period_frames);
        Ok(())
    }

    fn write_silence(&mut self) -> Result<(), FakeError> {
        world().silent_periods.fetch_add(1, Ordering::SeqCst);
        self.frames += u64::from(self.params.period_frames);
        Ok(())
    }

    fn underruns(&self) -> u64 {
        world().underruns.load(Ordering::SeqCst)
    }

    fn steady(&self) -> bool {
        true
    }

    fn steady_lead(&self) -> i64 {
        2 * i64::from(self.params.period_frames)
    }
}

pub(crate) struct TestEndpoints {
    soft: SoftEndpoints,
    pub(crate) reopen_slot_pending: bool,
}

impl EndpointBackend for TestEndpoints {
    fn state(&self) -> [EpState; 2] {
        self.soft.state()
    }

    fn prepare_reopen(&mut self, reopen: u64, inhibit: &Arc<AtomicUsize>) {
        *world().reopen_inhibit.lock().unwrap() = Some(Arc::clone(inhibit));
        world()
            .open_events
            .lock()
            .unwrap()
            .push(OpenEvent::Planned(reopen));
    }

    fn begin_open(&mut self, reopen: u64) {
        world()
            .open_events
            .lock()
            .unwrap()
            .push(OpenEvent::Begin(reopen));
    }

    fn end_open(&mut self) {
        world().open_events.lock().unwrap().push(OpenEvent::End);
    }

    fn clock(&mut self, period: Option<DacParams>) {
        world()
            .open_events
            .lock()
            .unwrap()
            .push(OpenEvent::SetClock(period.is_some()));
    }

    fn maintain(&mut self, heartbeat: bool) {
        let mut count = world().maintenance.lock().unwrap();
        count.0 += 1;
        count.1 += usize::from(heartbeat);
    }

    fn reopen_slot_pending(&self) -> bool {
        self.reopen_slot_pending
    }

    fn exchange(&mut self, exchange: &Exchange) -> [usize; 2] {
        self.soft.exchange(exchange)
    }

    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
        self.soft.take(ep, dst)
    }

    fn stream_started(&mut self, ep: usize, seq: u64) {
        let mut started = world().started.lock().unwrap();
        if !started.contains(&(ep, seq)) {
            started.push((ep, seq));
        }
    }
}

pub(crate) struct FakeSystem;

impl DacSystem for FakeSystem {
    type Error = FakeError;
    type Event = FakeEvent;
    type Dac = FakeDac;
    type Endpoints = TestEndpoints;
    type ThreadGuard = ();
    type TimerGuard = ();

    fn event() -> Result<FakeEvent, String> {
        Ok(FakeEvent {
            set: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn endpoints(_channels: u32) -> Result<TestEndpoints, String> {
        let core = world().core.lock().unwrap().clone().ok_or("no core")?;
        core.endpoints()
            .map(|soft| TestEndpoints {
                soft,
                reopen_slot_pending: false,
            })
            .ok_or_else(|| "held".into())
    }

    fn set_idle_rate(rate: u32) {
        if let Some(core) = world().core.lock().unwrap().clone() {
            core.set_idle_rate(rate);
        }
    }

    fn audio_thread() {}

    fn fine_timer() -> Option<()> {
        Some(())
    }

    fn open(req: &OpenRequest) -> Result<(FakeDac, RatioOpen), FakeError> {
        let w = world();
        w.open_events.lock().unwrap().push(OpenEvent::Open);
        let unblock = w.block_open.lock().unwrap().take();
        if let Some(unblock) = unblock {
            let _ = unblock.recv_timeout(Duration::from_secs(4));
        }
        if !w.present.load(Ordering::SeqCst) {
            return Err(FakeError("no such device", true));
        }
        if w.busy.load(Ordering::SeqCst) {
            w.busy_opens.fetch_add(1, Ordering::SeqCst);
            return Err(FakeError("device busy", false));
        }
        if w.exclusive_off.load(Ordering::SeqCst) {
            return Err(FakeError("exclusive mode off", false));
        }
        let rates = w.rates.lock().unwrap().clone();
        let mut refused = Vec::new();
        for &q in &req.ladder {
            let Some(out) = q.output_rate(req.graph_rate) else {
                continue;
            };
            if !rates.contains(&out) {
                refused.push(q);
                continue;
            }
            let open = {
                let mut opens = w.opens.lock().unwrap();
                opens.push(out);
                opens.len() - 1
            };
            w.devices.lock().unwrap().push(req.device.clone());
            let period_frames = match w.period_frames.load(Ordering::SeqCst) {
                0 => (u64::from(out) * PERIOD_MS / 1000) as u32,
                n => n,
            };
            let params = DacParams {
                format: SampleFormat::S32,
                rate: out,
                channels: req.channels,
                device_channels: req.channels,
                period_frames,
                latency_frames: 0,
            };
            let endpoint_id = w
                .endpoint_id
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Arc::from(req.device.as_str()));
            let output_pair = match req.channel_map.as_slice() {
                [left, right, ..] => OutputChannels([*left, *right]),
                _ => OutputChannels::DEFAULT,
            };
            return Ok((
                FakeDac {
                    params,
                    endpoint_id,
                    output_pair,
                    next: None,
                    open,
                    frames: 0,
                },
                RatioOpen {
                    ratio: q,
                    refused,
                    transient: Vec::new(),
                },
            ));
        }
        Err(FakeError("rate refused", false))
    }

    fn probe(_: &str, _: u32, _: &[u32]) -> Result<DeviceCapabilities, String> {
        let w = world();
        w.probes.fetch_add(1, Ordering::SeqCst);
        if w.busy.load(Ordering::SeqCst) {
            return Ok(DeviceCapabilities::default());
        }
        Err("no probe in tests".into())
    }

    fn open_timeout() -> FakeError {
        FakeError("open timed out", false)
    }

    fn present(_device: &str) -> bool {
        world().present.load(Ordering::SeqCst)
    }

    fn now_ns() -> u64 {
        static T0: OnceLock<Instant> = OnceLock::new();
        T0.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }
}

/// A processor that converts the active sink's `f32` exactly to
/// left-justified `i32` and repeats frames for integer ratios.
struct TestProcessor {
    tail: usize,
    resets: Arc<AtomicUsize>,
    measurement_route: Option<Arc<AtomicUsize>>,
}

fn to_i32(x: f32) -> i32 {
    (f64::from(x) * 2_147_483_648.0).clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

impl EngineAudioProcessor for TestProcessor {
    fn note_output_route(&mut self, device: &str, pair: OutputChannels) {
        if let Some(route) = &self.measurement_route {
            let id = match (device, pair.0) {
                ("{endpoint-a}", [1, 0]) => 1,
                ("{endpoint-b}", [1, 0]) => 2,
                _ => 0,
            };
            route.store(id, Ordering::Release);
        }
    }

    fn process_block(
        &mut self,
        active_sink: SinkChoice,
        dsp_in: &[f32],
        direct_in: &[f32],
        out: &mut [i32],
        channels: usize,
        ratio: RateRatio,
        _graph_rate: u32,
        _in_pos: u64,
    ) {
        let src = if active_sink == SinkChoice::Direct {
            direct_in
        } else {
            dsp_in
        };
        let r = ratio.up.max(1) as usize;
        let frames_out = out.len() / channels;
        for f in 0..frames_out {
            let i = (f / r).min(src.len() / channels - 1);
            for c in 0..channels {
                out[f * channels + c] = to_i32(src[i * channels + c]);
            }
        }
    }

    fn run_selftest_direct(&mut self, input: &[f32], out: &mut [i32]) {
        for (o, i) in out.iter_mut().zip(input) {
            *o = to_i32(*i);
        }
    }

    fn poll_updates(&mut self, _: SinkChoice, _: u32, _: RateRatio, _: bool) {}

    fn latency_out_frames(&self, _: SinkChoice) -> usize {
        0
    }

    fn reset_dsp_state(&mut self) {
        self.resets.fetch_add(1, Ordering::SeqCst);
    }

    fn chain_tail_frames(&self, sink: SinkChoice) -> usize {
        if sink == SinkChoice::Dsp {
            self.tail
        } else {
            0
        }
    }
}

fn config(target: RateTarget) -> EngineDriverConfig {
    EngineDriverConfig {
        device: "fake".into(),
        dsp_rate_target: target,
        rate_policy: RatePolicy::default(),
        ..EngineDriverConfig::default()
    }
}

type Negotiations = Arc<Mutex<Vec<(u32, RateRatio, SinkChoice)>>>;

fn spawn(
    cfg: EngineDriverConfig,
    tail: usize,
) -> (Driver<FakeSystem>, Negotiations, Arc<AtomicUsize>) {
    spawn_answering(cfg, tail, |_| NegotiatedChain::default())
}

/// [`spawn`] with the engine's answer to each negotiation (by device).
fn spawn_answering(
    cfg: EngineDriverConfig,
    tail: usize,
    answer: impl Fn(&str) -> NegotiatedChain + Send + Sync + 'static,
) -> (Driver<FakeSystem>, Negotiations, Arc<AtomicUsize>) {
    let negs: Negotiations = Arc::default();
    let n = Arc::clone(&negs);
    let neg: RatioNegotiator = Arc::new(move |dev, rate, ratio, sink, _fmt, _key| {
        n.lock().unwrap().push((rate, ratio, sink));
        answer(&dev.device)
    });
    let resets = Arc::new(AtomicUsize::new(0));
    let p = TestProcessor {
        tail,
        resets: Arc::clone(&resets),
        measurement_route: None,
    };
    let eps = FakeSystem::endpoints(2).unwrap();
    let d = Driver::<FakeSystem>::spawn_with(cfg, p, Some(neg), None, eps).unwrap();
    (d, negs, resets)
}

/// A stereo test sequence of 24-bit values (never two zero samples in a
/// row), as `f32`.
fn sequence(frames: usize, seed: u32) -> (Vec<f32>, Vec<i32>) {
    let mut x = seed.max(1);
    let mut f = Vec::with_capacity(frames * 2);
    let mut i = Vec::with_capacity(frames * 2);
    for _ in 0..frames * 2 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        let v = ((x >> 8) as i32 - (1 << 23)) | 1;
        i.push(v << 8);
        f.push((v << 8) as f32 / 2_147_483_648.0);
    }
    (f, i)
}

fn wait_for(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn play(core: &Arc<SoftCore>, ep: usize, rate: u32, samples: &[f32]) {
    let mut w = core.writer(ep).expect("writer");
    assert!(w.begin(rate, Duration::from_secs(5)));
    let target = w.target_frames(rate);
    w.write_paced(samples, target, &|| false);
    w.end();
    assert!(w.drain(Duration::from_secs(10)));
}

/// The written samples from the first non-zero one on.
fn written_from_first_sound() -> Vec<i32> {
    let w = world().written.lock().unwrap();
    let first = w.iter().position(|&s| s != 0).unwrap_or(w.len());
    w[first..].to_vec()
}

#[test]
fn direct_is_bit_exact_from_the_first_frame() {
    let _l = serial();
    let core = reset_world(&[44_100, 48_000, 96_000]);
    let (d, negs, _) = spawn(config(RateTarget::Off), 0);
    let (f, expect) = sequence(48_000 / 2, 7);
    play(&core, EP_DIRECT, 48_000, &f);
    wait_for("the stream to stop", 5, || {
        world().stops.load(Ordering::SeqCst) >= 1
    });
    let got = written_from_first_sound();
    assert!(got.len() >= expect.len());
    assert_eq!(&got[..expect.len()], &expect[..]);
    assert!(got[expect.len()..].iter().all(|&s| s == 0));
    let snap = d.snapshot();
    assert_eq!(snap.gaps.ring_underruns, 0);
    assert_eq!(snap.state, EngineState::Ready);
    assert!(negs.lock().unwrap().iter().all(|n| n.0 == 48_000));
    d.stop();
}

#[test]
fn a_new_rate_reopens_and_plays_there() {
    let _l = serial();
    let core = reset_world(&[44_100, 48_000, 88_200, 96_000]);
    let (d, negs, _) = spawn(config(RateTarget::Off), 0);
    let (f, expect) = sequence(4410, 3);
    play(&core, EP_DIRECT, 44_100, &f);
    wait_for("the stream to stop", 5, || {
        world().stops.load(Ordering::SeqCst) >= 1
    });
    assert_eq!(world().opens.lock().unwrap().last(), Some(&44_100));
    assert!(
        negs.lock()
            .unwrap()
            .contains(&(44_100, RateRatio::ONE, SinkChoice::Direct))
    );
    // Reopened before the first frame: no fade, bit-exact.
    let got = written_from_first_sound();
    assert_eq!(&got[..expect.len()], &expect[..]);
    assert_eq!(d.snapshot().graph_rate, 44_100);
    d.stop();
}

#[test]
fn dsp_upsamples_at_the_resolved_ratio() {
    let _l = serial();
    let core = reset_world(&[48_000, 96_000, 192_000]);
    let (d, negs, _) = spawn(config(RateTarget::Ratio(2)), 0);
    let (f, _) = sequence(4800, 5);
    play(&core, EP_DSP, 48_000, &f);
    wait_for("the stream to stop", 5, || {
        world().stops.load(Ordering::SeqCst) >= 1
    });
    assert_eq!(world().opens.lock().unwrap().last(), Some(&96_000));
    assert!(
        negs.lock()
            .unwrap()
            .contains(&(48_000, RateRatio::integer(2), SinkChoice::Dsp))
    );
    let snap = d.snapshot();
    assert_eq!(snap.output_rate, 96_000);
    assert_eq!(snap.ratio, RateRatio::integer(2));
    d.stop();
}

#[test]
fn the_idle_endpoint_is_consumed_at_its_own_rate() {
    let _l = serial();
    let core = reset_world(&[44_100, 48_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    // A DSP client at 44.1 kHz keeps running while Direct plays 48 kHz.
    let c = Arc::clone(&core);
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let dsp_client = std::thread::spawn(move || {
        let mut w = c.writer(EP_DSP).unwrap();
        assert!(w.begin(44_100, Duration::from_secs(5)));
        let block = vec![0.001f32; 2 * 441];
        let target = w.target_frames(44_100);
        while !s.load(Ordering::SeqCst) {
            w.write_paced(&block, target, &|| s.load(Ordering::SeqCst));
        }
        w.end();
    });
    // The DSP stream is being consumed (a tenth of a second of it).
    wait_for("the DSP client to play", 5, || {
        core.stats(EP_DSP).consumed >= 4_410
    });
    let (f, _) = sequence(48_000, 9);
    let before = (core.stats(EP_DSP).consumed, core.stats(EP_DIRECT).consumed);
    play(&core, EP_DIRECT, 48_000, &f);
    let after = (core.stats(EP_DSP).consumed, core.stats(EP_DIRECT).consumed);
    stop.store(true, Ordering::SeqCst);
    dsp_client.join().unwrap();
    let dsp = (after.0 - before.0) as f64;
    let direct = (after.1 - before.1) as f64;
    assert!(direct >= 48_000.0);
    // 44.1/48 = 0.919, not the device's 1.0 (or 48/44.1). Scheduling under
    // load only delays the paced DSP client, so the lower bound has room.
    let ratio = dsp / direct;
    assert!((0.82..0.97).contains(&ratio), "idle share {ratio}");
    d.stop();
}

#[test]
fn the_stream_end_flushes_the_tail_then_stops() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let (d, _, resets) = spawn(config(RateTarget::Off), 960);
    let (f, _) = sequence(4800, 11);
    play(&core, EP_DSP, 48_000, &f);
    wait_for("the stream to stop", 5, || {
        world().stops.load(Ordering::SeqCst) >= 1
    });
    assert!(world().silent_periods.load(Ordering::SeqCst) >= 3);
    assert!(resets.load(Ordering::SeqCst) >= 1);
    let snap = d.snapshot();
    assert_eq!(snap.state, EngineState::Ready);
    assert_eq!(snap.gaps.idle_stops, 1);
    d.stop();
}

#[test]
fn a_missing_device_runs_on_the_own_clock_and_opens_when_back() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    world().present.store(false, Ordering::SeqCst);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    let snap = d.snapshot();
    assert!(snap.waiting_for_device);
    assert_eq!(snap.state, EngineState::Error);
    // A client still plays in real time (into nothing).
    let (f, _) = sequence(4800, 13);
    let t0 = Instant::now();
    play(&core, EP_DSP, 48_000, &f);
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(60), "took {took:?}");
    assert!(core.stats(EP_DSP).consumed >= 4800);
    assert!(world().opens.lock().unwrap().is_empty());
    world().present.store(true, Ordering::SeqCst);
    wait_for("the device to open", 5, || {
        !world().opens.lock().unwrap().is_empty() && d.snapshot().state == EngineState::Ready
    });
    assert!(!d.snapshot().waiting_for_device);
    d.stop();
}

#[test]
fn a_busy_device_is_probed_again_and_opens_when_free() {
    let _l = serial();
    reset_world(&[48_000]);
    let w = world();
    w.busy.store(true, Ordering::SeqCst);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    assert!(!d.snapshot().waiting_for_device);
    assert_eq!(d.snapshot().error.as_deref(), Some("device busy"));
    assert_eq!(w.busy_opens.load(Ordering::SeqCst), 1);
    wait_for("a retry while the device is held", 5, || {
        w.busy_opens.load(Ordering::SeqCst) >= 2
    });
    w.busy.store(false, Ordering::SeqCst);
    wait_for("the exclusive device to open", 5, || {
        d.snapshot().state == EngineState::Ready
    });
    assert!(w.probes.load(Ordering::SeqCst) >= 3);
    assert_eq!(d.snapshot().error, None);
    d.stop();
}

#[test]
fn a_new_stream_retries_an_open_that_failed_for_another_reason() {
    let _l = serial();
    let core = reset_world(&[44_100, 48_000]);
    let w = world();
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    wait_for("the idle open", 5, || {
        d.snapshot().state == EngineState::Ready
    });
    w.exclusive_off.store(true, Ordering::SeqCst);
    let (a, _) = sequence(4410, 41);
    play(&core, EP_DSP, 44_100, &a);
    assert!(!w.opens.lock().unwrap().contains(&44_100));
    // Exclusive mode on again; the same sink and rate, a new stream.
    w.exclusive_off.store(false, Ordering::SeqCst);
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (b, _) = sequence(44_100, 43);
        play(&c, EP_DSP, 44_100, &b);
    });
    wait_for("an open for the new stream", 5, || {
        w.opens.lock().unwrap().contains(&44_100)
    });
    client.join().unwrap();
    d.stop();
}

#[test]
fn a_lost_device_is_waited_for() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (f, _) = sequence(48_000, 17);
        play(&c, EP_DSP, 48_000, &f);
    });
    wait_for("playback", 5, || d.snapshot().state == EngineState::Playing);
    world().present.store(false, Ordering::SeqCst);
    world().lose.store(true, Ordering::SeqCst);
    wait_for("the wait for the device", 5, || {
        d.snapshot().waiting_for_device
    });
    assert!(
        world()
            .open_events
            .lock()
            .unwrap()
            .iter()
            .all(|event| !matches!(event, OpenEvent::Planned(_)))
    );
    world().present.store(true, Ordering::SeqCst);
    client.join().unwrap();
    wait_for("the reopen", 5, || world().opens.lock().unwrap().len() >= 2);
    d.stop();
}

#[test]
fn a_reopened_friendly_name_reports_the_new_endpoint_to_measurement() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let w = world();
    *w.endpoint_id.lock().unwrap() = Some("{endpoint-a}".into());
    let observed = Arc::new(AtomicUsize::new(0));
    let p = TestProcessor {
        tail: 0,
        resets: Arc::default(),
        measurement_route: Some(Arc::clone(&observed)),
    };
    let mut cfg = config(RateTarget::Off);
    cfg.device = "USB Audio".into();
    cfg.output_channels = Some(OutputChannels([1, 0]));
    let eps = FakeSystem::endpoints(2).unwrap();
    let d = Driver::<FakeSystem>::spawn_with(cfg, p, None, None, eps).unwrap();
    let (samples, _) = sequence(4800, 17);
    assert_eq!(d.open_endpoint_id().as_deref(), Some("{endpoint-a}"));
    play(&core, EP_DSP, 48_000, &samples);
    assert_eq!(observed.load(Ordering::Acquire), 1);
    d.release_device().unwrap();
    assert!(d.open_endpoint_id().is_none());
    *w.endpoint_id.lock().unwrap() = Some("{endpoint-b}".into());
    d.acquire_device().unwrap();
    assert_eq!(d.open_endpoint_id().as_deref(), Some("{endpoint-b}"));
    play(&core, EP_DSP, 48_000, &samples);
    assert_eq!(observed.load(Ordering::Acquire), 2);
    assert_eq!(*w.devices.lock().unwrap(), ["USB Audio", "USB Audio"]);
    d.stop();
}

#[test]
fn release_and_acquire() {
    let _l = serial();
    let _core = reset_world(&[48_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    wait_for("ready", 5, || d.snapshot().state == EngineState::Ready);
    d.release_device().unwrap();
    assert_eq!(d.snapshot().state, EngineState::Idle);
    assert_eq!(d.snapshot().output_rate, 0);
    d.acquire_device().unwrap();
    assert_eq!(d.snapshot().state, EngineState::Ready);
    assert_eq!(world().opens.lock().unwrap().len(), 2);
    d.stop();
}

#[test]
fn a_config_change_reopens_at_the_new_ratio() {
    let _l = serial();
    let _core = reset_world(&[48_000, 96_000, 192_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    wait_for("ready", 5, || d.snapshot().state == EngineState::Ready);
    d.update_config(config(RateTarget::Ratio(4)), false);
    // The audio thread reopens once a stream starts (decide_rt_reopen).
    let core = world().core.lock().unwrap().clone().unwrap();
    let (f, _) = sequence(4800, 19);
    play(&core, EP_DSP, 48_000, &f);
    assert_eq!(world().opens.lock().unwrap().last(), Some(&192_000));
    d.stop();
}

/// Where `seq` starts in `written` (`None` when it is not there whole).
fn find(written: &[i32], seq: &[i32]) -> Option<usize> {
    written.windows(seq.len()).position(|w| w == seq)
}

#[test]
fn back_to_back_direct_files_at_two_rates_are_both_bit_exact() {
    let _l = serial();
    let core = reset_world(&[44_100, 48_000, 96_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    let (a, expect_a) = sequence(4800, 21);
    let (b, expect_b) = sequence(4410, 23);
    // The second starts as soon as the first is consumed, while its
    // stream still drains on the device.
    play(&core, EP_DIRECT, 48_000, &a);
    play(&core, EP_DIRECT, 44_100, &b);
    wait_for("both streams to stop", 5, || {
        world().opens.lock().unwrap().last() == Some(&44_100)
            && d.snapshot().state == EngineState::Ready
    });
    let w = world().written.lock().unwrap().clone();
    assert!(find(&w, &expect_a).is_some(), "the first file is not whole");
    assert!(
        find(&w, &expect_b).is_some(),
        "the second file is not bit-exact from its first frame"
    );
    assert_eq!(d.snapshot().gaps.fade_ins, 0);
    d.stop();
}

#[test]
fn a_live_reopen_fades_out_and_back_in() {
    let _l = serial();
    let core = reset_world(&[48_000, 96_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    // A steady level, so a cut shows as a step.
    let c = Arc::clone(&core);
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let client = std::thread::spawn(move || {
        let mut w = c.writer(EP_DSP).unwrap();
        assert!(w.begin(48_000, Duration::from_secs(5)));
        let block = vec![0.25f32; 2 * 480];
        let target = w.target_frames(48_000);
        while !s.load(Ordering::SeqCst) {
            w.write_paced(&block, target, &|| s.load(Ordering::SeqCst));
        }
        w.end();
    });
    let full = to_i32(0.25);
    let left_written = || -> Vec<i32> {
        world()
            .written
            .lock()
            .unwrap()
            .iter()
            .step_by(2)
            .copied()
            .collect()
    };
    wait_for("playback", 5, || d.snapshot().state == EngineState::Playing);
    // Some full-level output before the reopen, so its fade out shows.
    wait_for("full-level playback", 5, || {
        left_written().iter().filter(|&&x| x == full).count() >= 1_000
    });
    let opens = world().opens.lock().unwrap().len();
    d.update_config(config(RateTarget::Ratio(2)), true);
    wait_for("the reopen", 5, || {
        world().opens.lock().unwrap().len() > opens && d.snapshot().state == EngineState::Playing
    });
    // Back at full level after the gap: the fade in is complete.
    wait_for("the fade back in", 5, || {
        let left = left_written();
        let Some(start) = left.iter().position(|&x| x == full) else {
            return false;
        };
        let Some(gap) = left[start..].iter().position(|&x| x == 0) else {
            return false;
        };
        left[start + gap..].contains(&full)
    });
    stop.store(true, Ordering::SeqCst);
    client.join().unwrap();
    let w = world().written.lock().unwrap().clone();
    let left: Vec<i32> = w.iter().step_by(2).copied().collect();
    // The first stretch of silence after playback started is the reopen.
    let start = left.iter().position(|&x| x == full).unwrap();
    let gap = start + left[start..].iter().position(|&x| x == 0).unwrap();
    // Before it, a ramp down (no step from full scale to zero).
    assert!(left[gap - 1] < full / 50, "cut at {}", left[gap - 1]);
    let ramp = &left[gap - 200..gap];
    assert!(ramp.windows(2).all(|p| p[1] <= p[0]), "not a fade out");
    // After it, the same stream fades back in.
    let back = gap + left[gap..].iter().position(|&x| x != 0).unwrap();
    assert!(left[back] < full / 50, "restart at {}", left[back]);
    assert_eq!(d.snapshot().gaps.fade_ins, 1);
    d.stop();
}

#[test]
fn an_output_change_uses_one_planned_reopen_for_both_open_attempts() {
    use OpenEvent::*;

    let _l = serial();
    let core = reset_world(&[44_100, 48_000]);
    let fallback = AtomicBool::new(false);
    let (d, _, _) = spawn_answering(config(RateTarget::Off), 0, move |dev| {
        if dev == "other" && !fallback.swap(true, Ordering::SeqCst) {
            NegotiatedChain {
                fatal: true,
                ..NegotiatedChain::default()
            }
        } else {
            NegotiatedChain::default()
        }
    });
    let client = std::thread::spawn(move || {
        let (f, _) = sequence(48_000, 31);
        play(&core, EP_DSP, 48_000, &f);
    });
    wait_for("playback", 5, || d.snapshot().state == EngineState::Playing);
    {
        let mut startup = world().open_events.lock().unwrap();
        assert!(matches!(
            startup.as_slice(),
            [Begin(_), Open, End, SetClock(true)]
        ));
        startup.clear();
    }

    let mut cfg = config(RateTarget::Rate(44_100));
    cfg.device = "other".into();
    d.update_config(cfg, false);
    wait_for("playback after reopen", 5, || {
        world().starts.load(Ordering::SeqCst) == 2 && d.snapshot().state == EngineState::Playing
    });
    assert_eq!(*world().opens.lock().unwrap(), [48_000, 44_100, 48_000]);
    assert_eq!(d.open_endpoint_id().as_deref(), Some("other"));
    let events = world().open_events.lock().unwrap().clone();
    assert!(
        matches!(
            events.as_slice(),
            [Planned(id), Begin(first), Open, End, SetClock(true), Begin(second), Open, End, SetClock(true)]
                if id == first && id == second
        ),
        "{events:?}"
    );
    client.join().unwrap();
    d.stop();
}

#[test]
fn release_and_stop_revoke_heartbeats_during_open_and_negotiation() {
    use OpenEvent::*;

    let _l = serial();
    for stop in [false, true] {
        reset_world(&[48_000]);
        let (negotiating, negotiation_arrived) = mpsc::channel();
        let (finish_negotiating, negotiation_wait) = mpsc::channel();
        let negotiation_wait = Mutex::new(negotiation_wait);
        let (d, _, _) = spawn_answering(config(RateTarget::Off), 0, move |device| {
            if device == "other" {
                negotiating.send(()).unwrap();
                let _ = negotiation_wait
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(4));
            }
            NegotiatedChain::default()
        });
        let (unblock, blocked) = mpsc::channel();
        let w = world();
        w.open_events.lock().unwrap().clear();
        *w.block_open.lock().unwrap() = Some(blocked);
        let mut cfg = config(RateTarget::Off);
        cfg.device = "other".into();
        d.update_config(cfg, true);
        wait_for(
            "WASAPI open to block",
            2,
            || matches!(w.open_events.lock().unwrap().as_slice(), [Planned(id), Begin(loan), Open] if id == loan),
        );
        let inhibit = w.reopen_inhibit.lock().unwrap().clone().unwrap();
        assert_eq!(inhibit.load(Ordering::Acquire), 0);
        assert!(d.open_endpoint_id().is_none());

        std::thread::scope(|scope| {
            let lifecycle = scope.spawn(|| {
                if stop {
                    d.stop();
                } else {
                    d.release_device().unwrap();
                }
            });
            wait_for("the worker's heartbeat to be inhibited", 2, || {
                inhibit.load(Ordering::Acquire) != 0
            });
            assert_eq!(w.open_events.lock().unwrap().last(), Some(&Open));
            let (before, heartbeats) = *w.maintenance.lock().unwrap();
            unblock.send(()).unwrap();
            negotiation_arrived
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            wait_for("render to maintain metadata during negotiation", 2, || {
                w.maintenance.lock().unwrap().0 >= before + 3
            });
            assert_eq!(w.maintenance.lock().unwrap().1, heartbeats);
            assert!(d.open_endpoint_id().is_none());
            finish_negotiating.send(()).unwrap();
            lifecycle.join().unwrap();
        });
        if !stop {
            assert!(d.open_endpoint_id().is_none());
            d.acquire_device().unwrap();
            assert_eq!(d.open_endpoint_id().as_deref(), Some("other"));
            assert_eq!(inhibit.load(Ordering::Acquire), 0);
            d.stop();
        }
    }
}

#[test]
fn a_superseded_open_is_closed_without_playing() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    // The engine is already on "b" when the driver opens "a".
    let (d, _, _) = spawn_answering(config(RateTarget::Off), 0, |dev| NegotiatedChain {
        superseded: dev != "b",
        ..NegotiatedChain::default()
    });
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(world().devices.lock().unwrap().as_slice(), ["fake"]);
    assert_ne!(d.snapshot().state, EngineState::Ready);
    // A client plays into nothing meanwhile: no device writes.
    let (f, _) = sequence(960, 25);
    play(&core, EP_DIRECT, 48_000, &f);
    assert_eq!(world().starts.load(Ordering::SeqCst), 0);
    // The queued change opens "b".
    let mut cfg = config(RateTarget::Off);
    cfg.device = "b".into();
    d.update_config(cfg, false);
    wait_for("b to open", 5, || d.snapshot().state == EngineState::Ready);
    assert_eq!(world().devices.lock().unwrap().last().unwrap(), "b");
    d.stop();
}

#[test]
fn a_forced_reopen_recovers_from_a_failed_chain() {
    let _l = serial();
    let _core = reset_world(&[48_000]);
    let fail = Arc::new(AtomicBool::new(true));
    let f = Arc::clone(&fail);
    let (d, _, _) = spawn_answering(config(RateTarget::Off), 0, move |_| {
        if f.load(Ordering::SeqCst) {
            NegotiatedChain {
                error: Some("no chain".into()),
                fatal: true,
                ..NegotiatedChain::default()
            }
        } else {
            NegotiatedChain::default()
        }
    });
    wait_for("the error", 5, || d.snapshot().state == EngineState::Error);
    // An acquire of a held device that cannot play says why.
    let err = d.acquire_device().unwrap_err();
    assert!(err.contains("no chain"), "{err}");
    // A release and acquire with the chain still failing: the rebuild's
    // error, not a success.
    d.release_device().unwrap();
    let err = d.acquire_device().unwrap_err();
    assert!(err.contains("no chain"), "{err}");
    // A config edit that fixes the chain forces a reopen: playable again.
    fail.store(false, Ordering::SeqCst);
    d.update_config(config(RateTarget::Off), true);
    wait_for("ready", 5, || d.snapshot().state == EngineState::Ready);
    d.acquire_device().unwrap();
    d.stop();
}

#[test]
fn a_stream_back_during_the_flush_shows_its_sink() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    // A long tail: the flush lasts 200 ms.
    let (d, _, _) = spawn(config(RateTarget::Off), 9600);
    let (a, _) = sequence(2400, 27);
    play(&core, EP_DSP, 48_000, &a);
    wait_for("the flush", 5, || d.snapshot().active_sink.is_none());
    assert_eq!(d.snapshot().state, EngineState::Playing);
    let c = Arc::clone(&core);
    let client = std::thread::spawn(move || {
        let (b, _) = sequence(48_000, 29);
        play(&c, EP_DSP, 48_000, &b);
    });
    wait_for("the sink again", 5, || {
        d.snapshot().active_sink == Some(SinkChoice::Dsp)
    });
    assert_eq!(world().starts.load(Ordering::SeqCst), 1);
    // The stream that took over without a reopen or a start is
    // acknowledged too (a player's rate change waits for it).
    wait_for("both streams acknowledged", 5, || {
        world().started.lock().unwrap().len() == 2
    });
    assert!(
        world()
            .started
            .lock()
            .unwrap()
            .iter()
            .all(|s| s.0 == EP_DSP)
    );
    client.join().unwrap();
    d.stop();
}

/// The control thread takes only the answer to its own request.
#[test]
fn answers_to_expired_requests_are_dropped() {
    use crate::control::{Control, CtrlMsg};
    use crate::rt::{OpenedOutput, RtCmd, RtEvent};
    use crate::shared::Shared;

    let _l = serial();
    let _core = reset_world(&[48_000, 96_000]);
    let shared = Arc::new(Shared::new(480, 48_000));
    let ctrl_event = Arc::new(FakeSystem::event().unwrap());
    let cmd_event = Arc::new(FakeSystem::event().unwrap());
    let (_tx, rx) = std::sync::mpsc::sync_channel::<CtrlMsg<FakeError>>(4);
    let (cmd_tx, mut cmd_rx) = rtrb::RingBuffer::<RtCmd>::new(8);
    let (mut ev_tx, ev_rx) = rtrb::RingBuffer::<RtEvent<FakeError>>::new(8);
    let (started, _) = std::sync::mpsc::sync_channel(1);
    let cfg = config(RateTarget::Off);
    let desired = cfg.desired_dsp(0);
    let mut ctl = Control::<FakeSystem>::new(
        cfg,
        shared,
        rx,
        ev_rx,
        Arc::clone(&ctrl_event),
        cmd_tx,
        cmd_event,
        None,
        desired,
        started,
    );
    let params = |rate| DacParams {
        format: SampleFormat::S32,
        rate,
        channels: 2,
        device_channels: 2,
        period_frames: rate / 100,
        latency_frames: 0,
    };
    // A late answer to an open that expired is already queued.
    ev_tx
        .push(RtEvent::Opened {
            id: 0,
            result: Ok(OpenedOutput {
                params: params(48_000),
                negotiation: RatioOpen::default(),
                endpoint_id: "old".into(),
            }),
        })
        .ok()
        .unwrap();
    // The "audio thread" answers the real request after a moment.
    let ev = Arc::clone(&ctrl_event);
    let rt = std::thread::spawn(move || {
        let mut answered = 0;
        let until = Instant::now() + Duration::from_secs(5);
        while answered < 2 && Instant::now() < until {
            match cmd_rx.pop() {
                Ok(RtCmd::Open { id, .. }) => {
                    std::thread::sleep(Duration::from_millis(30));
                    ev_tx
                        .push(RtEvent::Opened {
                            id,
                            result: Ok(OpenedOutput {
                                params: params(96_000),
                                negotiation: RatioOpen::default(),
                                endpoint_id: "current".into(),
                            }),
                        })
                        .ok()
                        .unwrap();
                    ev.set();
                    answered += 1;
                }
                Ok(RtCmd::Close { id, .. }) => {
                    // A stale close answer first, then the real one.
                    let _ = ev_tx.push(RtEvent::Closed { id: id - 1 });
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = ev_tx.push(RtEvent::Closed { id });
                    ev.set();
                    answered += 1;
                }
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    });
    let req = OpenRequest {
        device: "fake".into(),
        graph_rate: 96_000,
        ladder: vec![RateRatio::ONE],
        quantum: 960,
        formats: vec![SampleFormat::S32],
        caps: None,
        channels: 2,
        channel_map: Vec::new(),
    };
    let open = ctl.open_remote(0, req).unwrap();
    assert_eq!(open.params.rate, 96_000, "took the expired open's answer");
    assert_eq!(open.endpoint_id.as_ref(), "current");
    let t0 = Instant::now();
    ctl.close_remote(false);
    assert!(
        t0.elapsed() >= Duration::from_millis(40),
        "took the expired close's answer"
    );
    rt.join().unwrap();
}

/// A live reopen from `from` to `to` (input 48 kHz): the fade-out plays
/// exactly its frames, and the stream resumes at the next input frame.
fn reopen_keeps_every_frame(from: RateTarget, up_from: usize, to: RateTarget, up_to: usize) {
    let _l = serial();
    let core = reset_world(&[48_000, 96_000]);
    let (d, _, _) = spawn(config(from), 0);
    // Left: the input frame's number; right: a full-scale marker that only
    // an unfaded frame carries.
    let c = Arc::clone(&core);
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let client = std::thread::spawn(move || {
        let mut w = c.writer(EP_DSP).unwrap();
        assert!(w.begin(48_000, Duration::from_secs(5)));
        let target = w.target_frames(48_000);
        let mut k = 0u32;
        let mut block = vec![0f32; 2 * 480];
        while !s.load(Ordering::SeqCst) {
            for f in block.as_chunks_mut::<2>().0 {
                k += 1;
                f[0] = k as f32 / (1 << 20) as f32;
                f[1] = 0.5;
            }
            w.write_paced(&block, target, &|| s.load(Ordering::SeqCst));
        }
        w.end();
    });
    wait_for("playback", 5, || d.snapshot().state == EngineState::Playing);
    std::thread::sleep(Duration::from_millis(100));
    let opens = world().opens.lock().unwrap().len();
    d.update_config(config(to), true);
    wait_for("the reopen", 5, || {
        world().opens.lock().unwrap().len() > opens && d.snapshot().state == EngineState::Playing
    });
    std::thread::sleep(Duration::from_millis(150));
    stop.store(true, Ordering::SeqCst);
    client.join().unwrap();
    d.stop();

    let w = world().written.lock().unwrap().clone();
    let full = 1 << 30;
    let marker: Vec<i32> = w.iter().skip(1).step_by(2).copied().collect();
    let index = |i: usize| (w[2 * i] >> 11) as usize - 1;
    let start = marker.iter().position(|&m| m == full).unwrap();
    let gap = start + marker[start..].iter().position(|&m| m == 0).unwrap();
    let last = gap - 1 - marker[..gap].iter().rev().position(|&m| m == full).unwrap();
    let first = gap + marker[gap..].iter().position(|&m| m == full).unwrap();
    // The fade-out is exactly its 25 ms at the old rate (its last frame at
    // gain 0), the fade-in its 25 ms at the new rate (its first at 0).
    let fade_out = 48_000 * up_from * 25 / 1000;
    let fade_in = 48_000 * up_to * 25 / 1000;
    assert_eq!(gap - last, fade_out, "the fade-out length");
    assert!(marker[last + 1..gap].iter().all(|&m| m > 0 && m < full));
    assert_eq!(marker[first - fade_in], 0, "the fade-in length");
    assert!(
        marker[first - fade_in + 1..first]
            .iter()
            .all(|&m| m > 0 && m < full)
    );
    // No input frame skipped or played twice across the reopen.
    assert_eq!(
        index(first) - index(last) - 1,
        fade_out / up_from + fade_in / up_to,
        "input frames between the last full frame before the reopen and the first after it"
    );
}

#[test]
fn a_live_reopen_resumes_at_the_next_input_frame() {
    reopen_keeps_every_frame(RateTarget::Off, 1, RateTarget::Ratio(2), 2);
}

#[test]
fn a_live_reopen_from_an_upsampled_stream_resumes_at_the_next_input_frame() {
    reopen_keeps_every_frame(RateTarget::Ratio(2), 2, RateTarget::Off, 1);
}

#[test]
fn a_direct_file_after_a_stream_that_ended_fading_in_is_bit_exact() {
    let _l = serial();
    let core = reset_world(&[48_000]);
    let (d, _, _) = spawn(config(RateTarget::Off), 0);
    // A stream with little queued, cut by a forced reopen: it fades back in
    // and ends before the fade-in does.
    let c = Arc::clone(&core);
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::clone(&stop);
    let client = std::thread::spawn(move || {
        let mut w = c.writer(EP_DIRECT).unwrap();
        assert!(w.begin(48_000, Duration::from_secs(5)));
        let block = vec![0.25f32; 2 * 240];
        while !s.load(Ordering::SeqCst) {
            w.write_paced(&block, 720, &|| s.load(Ordering::SeqCst));
        }
        w.end();
    });
    wait_for("playback", 5, || d.snapshot().state == EngineState::Playing);
    std::thread::sleep(Duration::from_millis(100));
    let opens = world().opens.lock().unwrap().len();
    d.update_config(config(RateTarget::Off), true);
    wait_for("the reopen", 5, || {
        world().opens.lock().unwrap().len() > opens
    });
    stop.store(true, Ordering::SeqCst);
    client.join().unwrap();
    // The next file at the same rate, on the running device.
    let (b, expect_b) = sequence(4800, 31);
    play(&core, EP_DIRECT, 48_000, &b);
    wait_for("the stop", 5, || d.snapshot().state == EngineState::Ready);
    assert_eq!(d.snapshot().gaps.fade_ins, 1);
    let w = world().written.lock().unwrap().clone();
    assert!(
        find(&w, &expect_b).is_some(),
        "the new file is not bit-exact from its first frame"
    );
    d.stop();
}

/// The fake system with both endpoint families behind the composite: the
/// world's core as the Windows endpoints, a second core as the player
/// outputs.
mod composite_rt {
    use super::*;
    use crate::composite::Composite;
    use audivane_protocol::ipc::WindowsInputSource;

    struct Both;

    type Eps = Composite<TestEndpoints, SoftEndpoints>;

    impl DacSystem for Both {
        type Error = FakeError;
        type Event = FakeEvent;
        type Dac = FakeDac;
        type Endpoints = Eps;
        type ThreadGuard = ();
        type TimerGuard = ();

        fn event() -> Result<FakeEvent, String> {
            FakeSystem::event()
        }
        fn endpoints(_: u32) -> Result<Eps, String> {
            unreachable!("built by the test")
        }
        fn set_idle_rate(rate: u32) {
            FakeSystem::set_idle_rate(rate);
        }
        fn audio_thread() {}
        fn fine_timer() -> Option<()> {
            Some(())
        }
        fn open(req: &OpenRequest) -> Result<(FakeDac, RatioOpen), FakeError> {
            FakeSystem::open(req)
        }
        fn probe(_: &str, _: u32, _: &[u32]) -> Result<DeviceCapabilities, String> {
            use audivane_protocol::ipc::{FormatCapability, RateCapability};
            Ok(DeviceCapabilities {
                channels: 2,
                formats: vec![SampleFormat::S32],
                rates: world()
                    .rates
                    .lock()
                    .unwrap()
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
        fn open_timeout() -> FakeError {
            FakeSystem::open_timeout()
        }
        fn present(d: &str) -> bool {
            FakeSystem::present(d)
        }
        fn now_ns() -> u64 {
            FakeSystem::now_ns()
        }
    }

    fn spawn_both() -> (Driver<Both>, Arc<SoftCore>, Arc<SoftCore>) {
        spawn_with_rates(&[44_100, 48_000, 96_000])
    }

    fn spawn_with_rates(rates: &[u32]) -> (Driver<Both>, Arc<SoftCore>, Arc<SoftCore>) {
        let win = reset_world(rates);
        let player = SoftCore::new(2);
        let eps = Composite::new(Some(FakeSystem::endpoints(2).unwrap()), player.endpoints());
        let p = TestProcessor {
            tail: 0,
            resets: Arc::default(),
            measurement_route: None,
        };
        let neg: RatioNegotiator = Arc::new(|_, _, _, _, _, _| NegotiatedChain::default());
        let mut cfg = config(RateTarget::Off);
        cfg.rate_policy.default_rate = 48_000;
        cfg.bypass_buildable = audivane_io_core::lifecycle::RatePairMask::ALL;
        let d = Driver::<Both>::spawn_with(cfg, p, Some(neg), None, eps).unwrap();
        (d, win, player)
    }

    /// A client writing quiet frames at `rate` until `stop`.
    fn client(
        core: &Arc<SoftCore>,
        ep: usize,
        rate: u32,
        stop: &Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        let (c, s) = (Arc::clone(core), Arc::clone(stop));
        std::thread::spawn(move || {
            let mut w = c.writer(ep).unwrap();
            assert!(w.begin(rate, Duration::from_secs(5)));
            let block = vec![0.001f32; 2 * (rate as usize / 100)];
            let target = w.target_frames(rate);
            while !s.load(Ordering::SeqCst) {
                w.write_paced(&block, target, &|| s.load(Ordering::SeqCst));
            }
            w.end();
        })
    }

    #[test]
    fn the_first_source_keeps_the_dac_and_a_muted_player_keeps_real_time() {
        let _l = serial();
        let (d, win, player) = spawn_both();
        let stop = Arc::new(AtomicBool::new(false));
        let windows = client(&win, EP_DSP, 48_000, &stop);
        wait_for("Windows DSP to play", 5, || {
            d.snapshot().state == EngineState::Playing
        });
        // The player's file drains in real time while it is muted.
        let (f, expect) = sequence(96_000 / 4, 21);
        let t0 = Instant::now();
        play(&player, EP_DIRECT, 96_000, &f);
        assert!(t0.elapsed() >= Duration::from_millis(200));
        assert!(!world().opens.lock().unwrap().contains(&96_000));
        assert!(find(&world().written.lock().unwrap(), &expect[..64]).is_none());
        let inputs = d.windows_endpoint_status();
        // No Windows status without the kernel worker's connection report.
        assert!(inputs.is_none());
        // The Windows client went on meanwhile.
        let before = win.stats(EP_DSP).consumed;
        std::thread::sleep(Duration::from_millis(100));
        assert!(win.stats(EP_DSP).consumed >= before + 2_400);
        stop.store(true, Ordering::SeqCst);
        windows.join().unwrap();
        d.stop();
    }

    #[test]
    fn the_user_plays_the_muted_player_until_it_stops() {
        let _l = serial();
        let (d, win, player) = spawn_both();
        let stop = Arc::new(AtomicBool::new(false));
        let windows = client(&win, EP_DSP, 48_000, &stop);
        wait_for("Windows DSP to play", 5, || {
            d.snapshot().state == EngineState::Playing
        });
        let stop_player = Arc::new(AtomicBool::new(false));
        let p = client(&player, EP_DIRECT, 96_000, &stop_player);
        std::thread::sleep(Duration::from_millis(100));
        d.play_windows_input(SinkChoice::Direct, WindowsInputSource::Player);
        wait_for("the player to own the DAC", 5, || {
            world().opens.lock().unwrap().last() == Some(&96_000)
                && d.snapshot().state == EngineState::Playing
        });
        stop_player.store(true, Ordering::SeqCst);
        p.join().unwrap();
        // After the linger, the waiting Windows stream plays again.
        let t0 = Instant::now();
        wait_for("Windows DSP back", 5, || {
            world().opens.lock().unwrap().last() == Some(&48_000)
                && d.snapshot().state == EngineState::Playing
        });
        assert!(t0.elapsed() >= Duration::from_millis(1_400));
        stop.store(true, Ordering::SeqCst);
        windows.join().unwrap();
        d.stop();
    }

    #[test]
    fn direct_rates_are_native_and_a_refusal_does_not_silence_windows() {
        let _l = serial();
        let (d, win, player) = spawn_with_rates(&[48_000]);
        assert_eq!(d.player_rates().lists.unwrap()[EP_DIRECT], [48_000]);

        let stop = Arc::new(AtomicBool::new(false));
        let windows = client(&win, EP_DIRECT, 44_100, &stop);
        wait_for("Windows Direct converting", 5, || {
            d.snapshot().state == EngineState::Playing
        });
        // A player may have seen an earlier device's rates.
        let stop_player = Arc::new(AtomicBool::new(false));
        let p = client(&player, EP_DIRECT, 44_100, &stop_player);
        wait_for("muted player", 5, || player.stats(EP_DIRECT).consumed > 0);
        d.play_windows_input(SinkChoice::Direct, WindowsInputSource::Player);
        wait_for("native rate refused", 5, || {
            d.snapshot().state == EngineState::Error
        });
        stop_player.store(true, Ordering::SeqCst);
        p.join().unwrap();
        wait_for("Windows Direct converting again", 5, || {
            d.snapshot().state == EngineState::Playing
        });
        assert!(d.snapshot().error.is_none());
        stop.store(true, Ordering::SeqCst);
        windows.join().unwrap();
        d.stop();
    }
}

mod master_clock;

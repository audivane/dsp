//! Daemon and IPC client for overload integration tests.

use audivane_dsp_daemon::api::{Engine, EngineError, EngineSnapshot, RatePlan, StagedChainEdit};
use audivane_dsp_daemon::control::config::ConfigStore;
use audivane_dsp_daemon::control::daemon::{Daemon, DaemonOptions};
use audivane_protocol::ipc::{
    AbSide, AbStatus, EngineConfig, EngineState, Meters, RpcError, SelfTestResult,
};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique directory under `/tmp`, removed on drop.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("avdsp-it-{}-{name}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub type BuildHook = Arc<dyn Fn(&EngineConfig) -> Result<(), EngineError> + Send + Sync>;

pub struct MockEngine {
    pub config: Mutex<EngineConfig>,
    pub snapshot: Mutex<EngineSnapshot>,
    pub meters: Mutex<Meters>,
    pub on_build: Mutex<Option<BuildHook>>,
    /// Reported by [`Engine::cpu_rates`] (CPU admission off when `None`).
    pub cpu_rates: Mutex<Option<&'static audivane_dsp_core::upsampling::cpu_bench::KernelRates>>,
}

impl MockEngine {
    pub fn new(config: EngineConfig) -> Arc<Self> {
        let snapshot = EngineSnapshot {
            state: EngineState::Ready,
            device: config.device.clone(),
            error: None,
            format: None,
            graph_rate: 48_000,
            output_rate: 48_000,
            ratio: audivane_protocol::RateRatio::ONE,
            quantum: config.quantum,
            latency_ms: 7.5,
            filter_latency_ms: 0.0,
            alsa_buffer: None,
            fractional_bridges: [None; 2],
            conv_latency_ms: 0.0,
            xruns: 0,
            dsp_load: 0.0,
            dsp_active: false,
            active_sink: None,
            ab: None,
            load_calibration: [None, None],
            load_calibration_held_generation: None,
            volume: None,
            dsp_node: Some(101),
            direct_node: Some(102),
            frames_out: 0,
            chain_generation: 0,
            chain_swap_seq: 0,
            gaps: Default::default(),
            device_caps: None,
            effective_rates: Vec::new(),
            direct_rates: Vec::new(),
            playable_rates: Vec::new(),
            effective_default_rate: None,
            dither_bits: None,
            dither_bits_b: None,
            bypass_resampler: None,
            rt_load_max: 0.0,
            varispeed: None,
            waiting_for_device: false,
        };
        Arc::new(Self {
            config: Mutex::new(config),
            snapshot: Mutex::new(snapshot),
            meters: Mutex::new(Meters {
                limiter: None,
                peak_db: vec![-23.0, -24.0],
                rms_db: vec![-30.0, -31.0],
                clipped: 0,
                clipped_ch: vec![0, 0],
                circuit: None,
                input_peak_db: vec![-15.0, -16.0],
                chain_peak_db: Vec::new(),
                xruns: 0,
                dsp_load: 0.25,
            }),
            on_build: Mutex::new(None),
            cpu_rates: Mutex::new(None),
        })
    }

    pub fn config_now(&self) -> EngineConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn set_snapshot(&self, update: impl FnOnce(&mut EngineSnapshot)) {
        update(&mut self.snapshot.lock().unwrap());
    }
}

struct MockChainEdit<'a> {
    engine: &'a MockEngine,
    cfg: EngineConfig,
    hook: BuildHook,
}

impl StagedChainEdit for MockChainEdit<'_> {
    fn build(&mut self, _plan: &RatePlan) -> Result<bool, EngineError> {
        (self.hook)(&self.cfg)?;
        Ok(true)
    }

    fn commit(&mut self, cfg: &EngineConfig, _plan: &RatePlan) -> Result<(), EngineError> {
        self.engine.apply(cfg)
    }
}

impl Engine for MockEngine {
    fn stage_chain_edit(
        &self,
        cfg: &EngineConfig,
    ) -> Result<Option<Box<dyn StagedChainEdit + '_>>, EngineError> {
        Ok(self.on_build.lock().unwrap().clone().map(|hook| {
            Box::new(MockChainEdit {
                engine: self,
                cfg: cfg.clone(),
                hook,
            }) as Box<dyn StagedChainEdit>
        }))
    }

    fn cpu_rates(&self) -> Option<&'static audivane_dsp_core::upsampling::cpu_bench::KernelRates> {
        *self.cpu_rates.lock().unwrap()
    }
    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        *self.config.lock().unwrap() = cfg.clone();
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.device = cfg.device.clone();
            snapshot.quantum = cfg.quantum;
        }
        Ok(())
    }

    fn ab_select(&self, side: AbSide, _crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        let status = AbStatus {
            enabled: true,
            current: Some(side),
            offset_db: -2.5,
            error: None,
            ..Default::default()
        };
        self.snapshot.lock().unwrap().ab = Some(status.clone());
        Ok(status)
    }

    fn snapshot(&self) -> EngineSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    fn meters(&self) -> Meters {
        let meters = self.meters.lock().unwrap().clone();
        // Simulate a peak window reset on read.
        self.meters.lock().unwrap().peak_db = vec![-120.0; meters.peak_db.len()];
        self.meters.lock().unwrap().input_peak_db = vec![-120.0; meters.peak_db.len()];
        meters
    }

    fn selftest(&self) -> Result<SelfTestResult, EngineError> {
        Ok(SelfTestResult {
            passed: true,
            frames: 4096,
            rate: 48_000,
            format: Some(audivane_protocol::SampleFormat::S32),
            expected_hash: "deadbeef".into(),
            actual_hash: "deadbeef".into(),
            detail: "mock loopback".into(),
        })
    }

    fn release_device(&self) -> Result<(), EngineError> {
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.state = EngineState::Idle;
            snapshot.dsp_node = None;
            snapshot.direct_node = None;
        }
        Ok(())
    }

    fn acquire_device(&self) -> Result<(), EngineError> {
        {
            let mut snapshot = self.snapshot.lock().unwrap();
            snapshot.state = EngineState::Ready;
            snapshot.dsp_node = Some(101);
            snapshot.direct_node = Some(102);
        }
        Ok(())
    }

    fn shutdown(&self) {}
}

/// A daemon with a [`MockEngine`], no PipeWire/MPRIS watchers, a temp socket
/// and a temp config file.
pub struct Harness {
    pub daemon: Daemon,
    pub engine: Arc<MockEngine>,
    pub socket: PathBuf,
    _dir: TempDir,
}

impl Harness {
    pub fn start_with(name: &str, tweak: impl FnOnce(&mut EngineConfig)) -> Self {
        let dir = TempDir::new(name);
        let socket = dir.join("control.sock");
        let config_path = dir.join("config.json");
        let mut config = EngineConfig {
            device: "hw:0,0".into(),
            ..EngineConfig::default()
        };
        // These runs must never touch a real device or the session bus.
        config.routing = audivane_protocol::ipc::RoutingMode::Apps { rules: Vec::new() };
        tweak(&mut config);
        let engine = MockEngine::new(config.clone());
        let store = Arc::new(ConfigStore::new(config_path));
        let opts = DaemonOptions {
            store: Some(store),
            socket: socket.clone(),
            graph: false,
            mpris: false,
            mpris_interval: Duration::from_millis(100),
            device_identity: false,
            uploads_root: Some(dir.join("files")),
        };
        let daemon = Daemon::start(Arc::clone(&engine) as Arc<dyn Engine>, config, opts)
            .expect("start daemon");
        Self {
            daemon,
            engine,
            socket,
            _dir: dir,
        }
    }

    pub fn client(&self) -> TestClient {
        TestClient::connect(&self.socket)
    }
}

/// Minimal line-oriented client speaking the raw protocol.
pub struct TestClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
}

impl TestClient {
    pub fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).expect("connect to daemon");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Self {
            stream,
            reader,
            next_id: 1,
        }
    }

    pub fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write request");
        self.stream.flush().expect("flush request");
    }

    /// Read the raw reply (or `None` on EOF).
    pub fn read_line(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(line),
            Err(err) => panic!("read failed: {err}"),
        }
    }

    /// Send one call and return the id used.
    pub fn send(&mut self, call: audivane_protocol::ipc::Call) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let request = audivane_protocol::ipc::Request { id, call };
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        self.send_raw(&line);
        id
    }

    /// Send a call and return the parsed reply, skipping event lines.
    pub fn call(&mut self, call: audivane_protocol::ipc::Call) -> Reply {
        let id = self.send(call);
        loop {
            let line = self.read_line().expect("daemon closed the connection");
            let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if value.get("event").is_some() {
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return Reply::from_value(value);
        }
    }

    /// Call and require success.
    pub fn ok(&mut self, call: audivane_protocol::ipc::Call) -> Value {
        match self.call(call) {
            Reply::Ok(value) => value,
            Reply::Error(error) => panic!("unexpected error reply: {error:?}"),
        }
    }

    pub fn subscribe(&mut self, topics: Vec<audivane_protocol::ipc::Topic>) {
        self.ok(audivane_protocol::ipc::Call::Subscribe { topics });
    }

    /// Next event line with `event == expected`, within `timeout`.
    pub fn next_event(
        &mut self,
        expected: &str,
        timeout: Duration,
    ) -> Option<audivane_protocol::ipc::Event> {
        self.stream.set_read_timeout(Some(timeout)).unwrap();
        loop {
            let line = self.read_line()?;
            let value: Value = serde_json::from_str(line.trim()).ok()?;
            if value.get("event").and_then(Value::as_str) == Some(expected) {
                return serde_json::from_value(value).ok();
            }
        }
    }
}

#[derive(Debug)]
pub enum Reply {
    Ok(Value),
    Error(RpcError),
}

impl Reply {
    pub fn from_value(value: Value) -> Self {
        if let Some(error) = value.get("error") {
            Reply::Error(serde_json::from_value(error.clone()).expect("error reply"))
        } else {
            Reply::Ok(value.get("ok").cloned().unwrap_or(Value::Null))
        }
    }
}

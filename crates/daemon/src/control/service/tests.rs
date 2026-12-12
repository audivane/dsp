//! Tests for the control service and its modules.

mod calibration;
mod edits;
#[cfg(target_os = "linux")]
mod follower_limit;
mod harmonics_fit;
#[cfg(target_os = "linux")]
mod output_eq;
mod staged_presets;

use super::*;
use crate::api::EngineSnapshot;
use audivane_protocol::ipc::{AbSide, EngineState, Meters};
use std::sync::atomic::{AtomicU64, Ordering};

struct MockEngine {
    build_gate: Mutex<Option<staged_presets::Gate>>,
    config: Mutex<EngineConfig>,
    applies: AtomicU64,
    refreshes: AtomicU64,
    /// The volume as applied (`None`: not reported) and its generation.
    applied: Mutex<(Option<VolumeStatus>, u64)>,
    /// The A/B measurement epoch asked for, and hops waiting to be taken.
    measure: Mutex<(u32, Vec<(u64, audivane_dsp_core::level::ab_measure::AbHop)>)>,
    ab_pair: Mutex<(Option<u64>, Option<u64>)>,
    /// The graph rate `snapshot` reports instead of the config's.
    graph_rate: Mutex<Option<u32>>,
    /// `harmonics_live_suspend` calls.
    live_suspends: AtomicU64,
    /// The probe `snapshot` reports.
    caps: Mutex<Option<audivane_protocol::ipc::DeviceCapabilities>>,
}

impl Engine for MockEngine {
    fn stage_chain_edit(
        &self,
        _cfg: &EngineConfig,
    ) -> Result<Option<Box<dyn crate::api::StagedChainEdit + '_>>, EngineError> {
        Ok(self
            .build_gate
            .lock()
            .unwrap()
            .take()
            .map(|gate| gate.stage(self)))
    }
    fn harmonics_live_suspend(&self) {
        self.live_suspends.fetch_add(1, Ordering::Relaxed);
    }
    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        *self.config.lock().unwrap() = cfg.clone();
        self.applies.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn ab_select(&self, side: AbSide, _crossfade_ms: f64) -> Result<AbStatus, EngineError> {
        Ok(AbStatus {
            enabled: true,
            current: Some(side),
            offset_db: -3.0,
            error: None,
            ..Default::default()
        })
    }
    fn snapshot(&self) -> EngineSnapshot {
        let cfg = self.config.lock().unwrap().clone();
        EngineSnapshot {
            state: EngineState::Ready,
            device: cfg.device.clone(),
            error: None,
            format: None,
            graph_rate: self
                .graph_rate
                .lock()
                .unwrap()
                .unwrap_or(cfg.rate.default_rate),
            output_rate: 48_000,
            ratio: RateRatio::ONE,
            quantum: cfg.quantum,
            latency_ms: 0.0,
            filter_latency_ms: 0.0,
            fractional_bridges: [None; 2],
            conv_latency_ms: 0.0,
            xruns: 0,
            dsp_load: 0.0,
            dsp_active: false,
            active_sink: None,
            ab: None,
            load_calibration: [None, None],
            load_calibration_held_generation: None,
            volume: self.applied.lock().unwrap().0.clone(),
            dsp_node: None,
            direct_node: None,
            frames_out: 0,
            chain_generation: 0,
            chain_swap_seq: 0,
            gaps: Default::default(),
            device_caps: self.caps.lock().unwrap().clone(),
            effective_rates: Vec::new(),
            direct_rates: Vec::new(),
            playable_rates: Vec::new(),
            effective_default_rate: None,
            dither_bits: None,
            bypass_resampler: None,
            rt_load_max: 0.0,
            varispeed: None,
            waiting_for_device: false,
        }
    }
    fn meters(&self) -> Meters {
        Meters {
            peak_db: vec![-12.0, -12.0],
            rms_db: vec![-18.0, -18.0],
            clipped: 0,
            clipped_ch: vec![0, 0],
            circuit: None,
            input_peak_db: vec![-6.0, -6.0],
            chain_peak_db: Vec::new(),
            limiter: None,
            xruns: 0,
            dsp_load: 0.0,
        }
    }
    fn selftest(&self) -> Result<audivane_protocol::ipc::SelfTestResult, EngineError> {
        Ok(audivane_protocol::ipc::SelfTestResult {
            passed: true,
            frames: 1024,
            rate: 48_000,
            format: None,
            expected_hash: "0".into(),
            actual_hash: "0".into(),
            detail: "mock".into(),
        })
    }
    fn release_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn acquire_device(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn shutdown(&self) {}
    fn refresh_sink_volume(&self) {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
    }
    fn volume_state(&self) -> (Option<VolumeStatus>, u64) {
        self.applied.lock().unwrap().clone()
    }
    fn ab_measure_pair(&self) -> (Option<u64>, Option<u64>) {
        *self.ab_pair.lock().unwrap()
    }

    fn set_ab_measure(&self, epoch: u32) {
        self.measure.lock().unwrap().0 = epoch;
    }
    fn take_ab_hops(&self, out: &mut Vec<(u64, audivane_dsp_core::level::ab_measure::AbHop)>) {
        out.append(&mut self.measure.lock().unwrap().1);
    }
}

fn service() -> (Arc<Service>, Arc<MockEngine>) {
    service_with_store(None)
}

fn service_with_store(store: Option<Arc<ConfigStore>>) -> (Arc<Service>, Arc<MockEngine>) {
    let engine = Arc::new(MockEngine {
        config: Mutex::new(EngineConfig {
            device: "hw:0,0".into(),
            ..EngineConfig::default()
        }),
        applies: AtomicU64::new(0),
        refreshes: AtomicU64::new(0),
        applied: Mutex::new((None, 0)),
        measure: Mutex::new((0, Vec::new())),
        ab_pair: Mutex::new((Some(0), Some(0))),
        graph_rate: Mutex::new(None),
        live_suspends: AtomicU64::new(0),
        caps: Mutex::new(None),
        build_gate: Mutex::new(None),
    });
    let svc = Service::new(
        Arc::clone(&engine) as Arc<dyn Engine>,
        engine.config.lock().unwrap().clone(),
        store,
        None,
        None,
        ShutdownFlag::new(),
    );
    (svc, engine)
}

#[test]
fn shared_mock_request_acceptance() {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        call: Call,
        error: Option<String>,
    }

    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../../tests/fixtures/mock-contract.json")).unwrap();
    for Case { name, call, error } in cases {
        let (service, _) = service();
        match (service.dispatch(call), error) {
            (Ok(_), None) => {}
            (Err(err), Some(expected)) => {
                assert_eq!(err.code, RpcError::INVALID_PARAMS, "{name}: {err:?}");
                assert!(
                    err.message.contains(&expected),
                    "{name}: expected {expected:?}, got {err:?}"
                );
            }
            (Ok(_), Some(expected)) => panic!("{name}: expected rejection for {expected:?}"),
            (Err(err), None) => panic!("{name}: expected acceptance, got {err:?}"),
        }
    }
}

use super::*;
use crate::control::{ShutdownFlag, service::Service};
use audivane_protocol::ipc::{EngineConfig, Event, Outcome, Response};
use serde_json::Value;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn slow_clients_are_dropped_instead_of_blocking() {
    let connections = Connections::new();
    let (slow_socket, _peer) = UnixStream::pair().unwrap();
    // Zero capacity: every send is "full", like a client that never reads.
    let (tx, _rx) = mpsc::sync_channel(0);
    connections.conns.lock().unwrap().insert(
        1,
        Conn {
            tx,
            stream: Arc::new(slow_socket),
            topics: HashSet::from([Topic::Meters]),
        },
    );
    assert_eq!(connections.subscribers(), HashSet::from([Topic::Meters]));
    connections.broadcast(Topic::Meters, b"{\"event\":\"meters\"}\n".to_vec());
    assert!(
        connections.conns.lock().unwrap().is_empty(),
        "the slow client should have been dropped"
    );
    assert!(connections.subscribers().is_empty());
}

#[test]
fn events_reach_subscribed_connections_only() {
    let connections = Connections::new();
    let (socket, _peer) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::sync_channel(4);
    connections.conns.lock().unwrap().insert(
        1,
        Conn {
            tx,
            stream: Arc::new(socket),
            topics: HashSet::from([Topic::Meters]),
        },
    );
    connections.broadcast(Topic::Meters, b"meters\n".to_vec());
    connections.broadcast(Topic::Status, b"status\n".to_vec());
    assert_eq!(rx.try_recv().unwrap(), b"meters\n");
    assert!(rx.try_recv().is_err(), "only subscribed topics are queued");
}

#[test]
fn subscribe_reply_precedes_the_initial_snapshot_on_the_stream() {
    // Start just the connection to isolate the initial snapshot from pump events.
    let (inner, mut client) = connected(NoopEngine::default());
    writeln!(
        client.get_mut(),
        r#"{{"id":1,"method":"subscribe","params":{{"topics":["streams"]}}}}"#
    )
    .unwrap();

    let reply: Response = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert_eq!(reply.id, 1);
    assert!(matches!(reply.result, Outcome::Ok(Value::Null)));
    let snapshot: Event = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert!(matches!(snapshot, Event::Streams(streams) if streams.is_empty()));

    inner.connections.shutdown();
}

#[test]
fn slow_lane_finishes_running_call_and_keeps_only_the_latest_queued_call() {
    let (started_tx, started) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel();
    let (inner, mut client) = connected(NoopEngine {
        conv_gate: Some(ConvGate {
            started: started_tx,
            resume: Mutex::new(resume_rx),
        }),
    });
    send_conv_response(&mut client, 1);
    started.recv_timeout(TEST_TIMEOUT).unwrap();

    // Keep 1 in flight while 2 queues. A quick request still gets a reply.
    send_conv_response(&mut client, 2);
    writeln!(client.get_mut(), r#"{{"id":4,"method":"get_config"}}"#).unwrap();
    let quick: Response = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert_eq!(quick.id, 4);
    assert!(matches!(quick.result, Outcome::Ok(_)));

    // Request 3 replaces the waiting request before 1 finishes.
    send_conv_response(&mut client, 3);
    let superseded: Response = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert_eq!(superseded.id, 2);
    assert!(matches!(
        superseded.result,
        Outcome::Error(error) if error.code == RpcError::SUPERSEDED
    ));
    assert_eq!(started.try_recv(), Err(mpsc::TryRecvError::Empty));

    resume.send(()).unwrap();
    let running: Response = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert_eq!(running.id, 1);
    assert!(matches!(running.result, Outcome::Ok(_)));

    started.recv_timeout(TEST_TIMEOUT).unwrap();
    resume.send(()).unwrap();
    let queued: Response = serde_json::from_str(&read_line(&mut client)).unwrap();
    assert_eq!(queued.id, 3);
    assert!(matches!(queued.result, Outcome::Ok(_)));

    inner.connections.shutdown();
    assert_eq!(started.try_recv(), Err(mpsc::TryRecvError::Empty));
}

#[test]
fn status_throttles_only_live_readings_and_sends_the_latest_values() {
    use crate::control::ipc::events::status_event;
    use std::time::Instant;

    let mut status = service(NoopEngine::default()).status();
    let mut last = None;
    let start = Instant::now();
    let mut poll = |ms, value| status_event(&mut last, value, start + Duration::from_millis(ms));
    assert!(poll(0, status.clone()).is_some());
    status.dsp_load = 0.1;
    assert!(poll(100, status.clone()).is_none());
    status.latency_ms += 1.0;
    status.rt_load_max = 0.4;
    assert!(poll(999, status.clone()).is_none());
    status.dsp_load = 0.2;
    assert!(matches!(poll(1000, status.clone()), Some(Event::Status(s)) if s == status));

    status.rt_load_max = 0.5;
    assert!(poll(1100, status.clone()).is_none());
    status.xruns += 1;
    assert!(matches!(poll(1200, status.clone()), Some(Event::Status(s)) if s == status));
    assert!(poll(2200, status).is_none());
}

fn service(engine: NoopEngine) -> Arc<Service> {
    Service::new(
        Arc::new(engine),
        EngineConfig {
            device: "hw:CARD=USB,DEV=0".into(),
            dsp_enabled: false,
            ..EngineConfig::default()
        },
        None,
        None,
        None,
        ShutdownFlag::new(),
    )
}

fn connected(engine: NoopEngine) -> (Arc<ServerInner>, BufReader<UnixStream>) {
    let inner = Arc::new(ServerInner::new(service(engine)));
    let (server, client) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
    client.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
    spawn_connection(&inner, server).unwrap();
    (inner, BufReader::new(client))
}

fn read_line(client: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    assert_ne!(client.read_line(&mut line).unwrap(), 0, "connection closed");
    line
}

fn send_conv_response(client: &mut BufReader<UnixStream>, id: u64) {
    writeln!(
        client.get_mut(),
        r#"{{"id":{id},"method":"conv_response","params":{{}}}}"#
    )
    .unwrap();
}

#[derive(Default)]
struct NoopEngine {
    conv_gate: Option<ConvGate>,
}

struct ConvGate {
    started: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl crate::api::Engine for NoopEngine {
    fn apply(&self, _cfg: &EngineConfig) -> Result<(), crate::api::EngineError> {
        Ok(())
    }
    fn ab_select(
        &self,
        side: audivane_protocol::ipc::AbSide,
        _crossfade_ms: f64,
    ) -> Result<audivane_protocol::ipc::AbStatus, crate::api::EngineError> {
        Ok(audivane_protocol::ipc::AbStatus {
            enabled: true,
            current: Some(side),
            offset_db: 0.0,
            error: None,
            ..Default::default()
        })
    }
    fn snapshot(&self) -> crate::api::EngineSnapshot {
        crate::api::EngineSnapshot {
            state: audivane_protocol::ipc::EngineState::Idle,
            device: "hw:CARD=USB,DEV=0".into(),
            error: None,
            format: None,
            graph_rate: 48_000,
            output_rate: 48_000,
            ratio: audivane_protocol::RateRatio::ONE,
            quantum: 1024,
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
            volume: None,
            dsp_node: None,
            direct_node: None,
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
            bypass_resampler: None,
            rt_load_max: 0.0,
            varispeed: None,
            waiting_for_device: false,
        }
    }
    fn load_conv(
        &self,
        _convs: &[audivane_protocol::ConvolutionConfig],
        _rate: u32,
    ) -> Result<Vec<audivane_dsp_core::convolution::matrix::LoadedConv>, crate::api::EngineError>
    {
        if let Some(gate) = &self.conv_gate {
            gate.started.send(()).unwrap();
            gate.resume
                .lock()
                .unwrap()
                .recv_timeout(TEST_TIMEOUT)
                .unwrap();
        }
        Ok(Vec::new())
    }
    fn meters(&self) -> audivane_protocol::ipc::Meters {
        audivane_protocol::ipc::Meters {
            peak_db: vec![-120.0],
            rms_db: vec![-120.0],
            clipped: 0,
            clipped_ch: vec![0],
            circuit: None,
            input_peak_db: vec![-120.0],
            chain_peak_db: Vec::new(),
            limiter: None,
            xruns: 0,
            dsp_load: 0.0,
        }
    }
    fn selftest(&self) -> Result<audivane_protocol::ipc::SelfTestResult, crate::api::EngineError> {
        todo!()
    }
    fn release_device(&self) -> Result<(), crate::api::EngineError> {
        Ok(())
    }
    fn acquire_device(&self) -> Result<(), crate::api::EngineError> {
        Ok(())
    }
    fn shutdown(&self) {}
}

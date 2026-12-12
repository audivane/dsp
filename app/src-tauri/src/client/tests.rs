use super::{CallError, DaemonClient, PathFn, SubMsg, Subscription, outcome};
use audivane_platform::transport::{Listener, Stream};
use audivane_protocol::ipc::RpcError;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const SUBSCRIBE_ALL: &str = r#"{"id":1,"method":"subscribe","params":{"topics":["meters","status","streams","now_playing","config","presets","devices"]}}"#;
const SUBSCRIBE_WITHOUT_METERS: &str = r#"{"id":1,"method":"subscribe","params":{"topics":["status","streams","now_playing","config","presets","devices"]}}"#;
const SUBSCRIBE_BASE: &str = r#"{"id":2,"method":"subscribe","params":{"topics":["meters","status","streams","now_playing"]}}"#;
const SUBSCRIBE_SPECTRUM: &str =
    r#"{"id":3,"method":"subscribe","params":{"topics":["spectrum"]}}"#;
const SUBSCRIBE_METERS: &str = r#"{"id":4,"method":"subscribe","params":{"topics":["meters"]}}"#;

fn test_socket() -> (tempfile::TempDir, Listener, PathFn) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let listener = Listener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    (dir, listener, Arc::new(move || socket.clone()))
}

struct Peer(BufReader<Stream>);

impl Peer {
    fn accept(listener: &Listener) -> Self {
        let deadline = Instant::now() + TEST_TIMEOUT;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept client connection: {e}"),
            }
        };
        stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
        Self(BufReader::new(stream))
    }

    fn read_line(&mut self) -> String {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        line
    }

    fn read(&mut self) -> Value {
        serde_json::from_str(&self.read_line()).expect("client sent a JSON line")
    }

    fn send(&mut self, message: Value) {
        writeln!(self.0.get_mut(), "{message}").unwrap();
    }

    fn expect_line(&mut self, expected: &str) {
        assert_eq!(self.read_line(), format!("{expected}\n"));
    }
}

fn call_in_background(
    client: &Arc<DaemonClient>,
    method: &'static str,
) -> mpsc::Receiver<super::Reply> {
    let (tx, rx) = mpsc::channel();
    let client = client.clone();
    std::thread::spawn(move || {
        let _ = tx.send(client.call(method, None));
    });
    rx
}

#[test]
fn live_controls_use_a_separate_connection_from_a_pending_chain_edit() {
    let (_dir, listener, path) = test_socket();
    let client = Arc::new(DaemonClient::new(path));
    let eq = call_in_background(&client, "set_eq");
    let mut build_peer = Peer::accept(&listener);
    let build = build_peer.read();
    assert_eq!(build["method"], "set_eq");

    let volume = call_in_background(&client, "set_volume_guarded");
    let mut control_peer = Peer::accept(&listener);
    let control = control_peer.read();
    assert_eq!(control["method"], "set_volume_guarded");
    control_peer.send(json!({"id": control["id"], "ok": "volume"}));
    assert_eq!(
        volume.recv_timeout(TEST_TIMEOUT).unwrap(),
        Ok(json!("volume"))
    );
    assert!(eq.try_recv().is_err());

    build_peer.send(json!({"id": build["id"], "ok": "filter"}));
    assert_eq!(eq.recv_timeout(TEST_TIMEOUT).unwrap(), Ok(json!("filter")));
}

#[test]
fn chain_writes_share_a_connection_and_surface_stale_replies_without_retry() {
    let (_dir, listener, path) = test_socket();
    let client = Arc::new(DaemonClient::new(path));
    let eq = call_in_background(&client, "set_eq");
    let mut peer = Peer::accept(&listener);
    let edit = peer.read();
    peer.send(json!({"id": edit["id"], "ok": null}));
    assert_eq!(eq.recv_timeout(TEST_TIMEOUT).unwrap(), Ok(Value::Null));

    assert_eq!(super::BuildLane::of("get_output_eq"), None);
    assert_eq!(super::timeout_for("get_output_eq"), super::CALL_TIMEOUT);
    for method in [
        "load_preset",
        "blank_preset",
        "set_ab",
        "set_config",
        "set_output_eq",
    ] {
        assert_eq!(super::timeout_for(method), super::BUILD_CALL_TIMEOUT);
        let reply = call_in_background(&client, method);
        let request = peer.read();
        assert_eq!(request["method"], method);
        peer.send(json!({"id": request["id"], "error": {
            "code": RpcError::STALE_REVISION, "message": "configuration changed"
        }}));
        let error = reply.recv_timeout(TEST_TIMEOUT).unwrap().unwrap_err();
        assert_eq!(error.code, RpcError::STALE_REVISION);
        assert_eq!(error.message, "configuration changed");
    }
}

/// A real daemon (hardware-free waiting engine, no PipeWire/MPRIS) on `socket`.
fn real_daemon(socket: &Path, volume_db: f64) -> audivane_dsp_daemon::control::daemon::Daemon {
    use audivane_dsp_daemon::control::daemon::{Daemon, DaemonOptions};
    use audivane_dsp_daemon::engine::waiting::WaitingEngine;
    use audivane_protocol::ipc::{EngineConfig, RoutingMode};
    let mut config = EngineConfig {
        device: "hw:0,0".into(),
        ..EngineConfig::default()
    };
    config.routing = RoutingMode::Apps { rules: Vec::new() };
    config.volume.volume_db = volume_db;
    let engine = Arc::new(WaitingEngine::new(config.clone(), "test".into()));
    let mut opts = DaemonOptions::new(socket.to_path_buf());
    opts.graph = false;
    opts.mpris = false;
    Daemon::start(engine, config, opts).expect("start daemon")
}

/// The native client keeps one request socket and reconnects it on its
/// own: a `set_volume_guarded` the webview made against one daemon may be written
/// to the daemon that replaced it (here through the client's retry after
/// the old connection died). Bound to the old instance, it is refused and
/// changes nothing.
#[test]
fn a_guarded_set_volume_for_a_restarted_daemon_is_refused_through_the_native_client() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let first = real_daemon(&socket, -12.0);
    let p = socket.clone();
    let client = DaemonClient::new(Arc::new(move || p.clone()));
    let old = client.call("status", None).unwrap();
    let old_instance = old["volume"]["instance"].as_str().unwrap().to_string();
    assert!(!old_instance.is_empty());
    assert_eq!(old["volume"]["volume_db"], json!(-12.0));
    first.shutdown();

    let second = real_daemon(&socket, -30.0);
    // The request made from the first daemon's level, delivered now.
    let request = json!({
        "method": "set_volume_guarded",
        "params": {"volume_db": 0.0, "balance_db": -2.0, "muted": false,
                   "if_instance": old_instance, "if_revision": old["volume"]["revision"]},
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let err = loop {
        match client.call_request(request.clone()) {
            Err(e) if e.code == CallError::DISCONNECTED && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => break e,
            Ok(v) => panic!("the old daemon's volume change was applied: {v}"),
        }
    };
    assert_eq!(
        err.code,
        audivane_protocol::ipc::RpcError::STALE_INSTANCE,
        "{err}"
    );
    let now = client.call("status", None).unwrap();
    assert_ne!(now["volume"]["instance"].as_str().unwrap(), old_instance);
    assert_eq!(now["volume"]["volume_db"], json!(-30.0));
    assert_eq!(now["volume"]["balance_db"], json!(0.0));

    // Bound to the daemon that answers: applied.
    let ok = client
        .call(
            "set_volume_guarded",
            Some(json!({"volume_db": -30.5, "balance_db": 0.0, "muted": false,
                        "if_instance": now["volume"]["instance"], "if_revision": now["volume"]["revision"]})),
        )
        .unwrap();
    assert_eq!(ok["volume_db"], json!(-30.5));
    second.shutdown();
}

#[test]
fn a_stale_reply_cannot_complete_a_call_after_reset() {
    let (_dir, listener, path) = test_socket();
    let client = Arc::new(DaemonClient::new(path));
    let first = call_in_background(&client, "status");
    let mut old_peer = Peer::accept(&listener);
    let old_request = old_peer.read();
    client.reset();
    let error = first.recv_timeout(TEST_TIMEOUT).unwrap().unwrap_err();
    assert_eq!(error.code, CallError::DISCONNECTED);

    let second = call_in_background(&client, "status");
    let mut new_peer = Peer::accept(&listener);
    let new_request = new_peer.read();
    assert_ne!(old_request["id"], new_request["id"]);
    new_peer.send(json!({"id": old_request["id"], "ok": "stale"}));
    new_peer.send(json!({"id": new_request["id"], "ok": "current"}));
    assert_eq!(
        second.recv_timeout(TEST_TIMEOUT).unwrap(),
        Ok(json!("current"))
    );
}

#[test]
fn a_new_analysis_supersedes_the_in_flight_call() {
    let (_dir, listener, path) = test_socket();
    let client = Arc::new(DaemonClient::new(path));
    let first = call_in_background(&client, "upsampler_response");
    let mut first_peer = Peer::accept(&listener);
    assert_eq!(first_peer.read()["method"], "upsampler_response");

    let second = call_in_background(&client, "upsampler_response");
    let mut second_peer = Peer::accept(&listener);
    let request = second_peer.read();
    assert_eq!(request["method"], "upsampler_response");
    let error = first.recv_timeout(TEST_TIMEOUT).unwrap().unwrap_err();
    assert_eq!(error.code, CallError::SUPERSEDED);

    second_peer.send(json!({"id": request["id"], "ok": "measured"}));
    assert_eq!(
        second.recv_timeout(TEST_TIMEOUT).unwrap(),
        Ok(json!("measured"))
    );
}

#[test]
fn outcome_accepts_legacy_and_unfamiliar_reply_fields() {
    assert_eq!(outcome(&json!({"id": 1, "legacy": true})), Ok(Value::Null));
    assert_eq!(
        outcome(&json!({"id": 1, "ok": {"future": 42}, "error": {}})),
        Ok(json!({"future": 42}))
    );

    for (error, code, message) in [
        (json!({}), -32603, "error"),
        (
            json!({"code": 2_147_483_648_i64, "message": "large"}),
            -32603,
            "large",
        ),
        (
            json!({"code": 71, "message": null, "extra": true}),
            71,
            "error",
        ),
        (json!({"code": 5}), -3, "Superseded by a newer measurement."),
    ] {
        assert_eq!(
            outcome(&json!({"id": 1, "error": error})),
            Err(CallError {
                code,
                message: message.into()
            }),
        );
    }
}

#[test]
fn subscription_falls_back_to_base_topics_and_forwards_raw_events() {
    let (_dir, listener, path) = test_socket();
    let (tx, rx) = mpsc::channel();
    let _subscription = Subscription::spawn(
        path,
        Arc::new(move |msg| {
            let _ = tx.send(msg);
        }),
    );
    let mut peer = Peer::accept(&listener);
    peer.expect_line(SUBSCRIBE_ALL);
    peer.send(json!({"id": 1, "error": {"message": "unknown topic"}}));
    peer.expect_line(SUBSCRIBE_BASE);
    peer.send(json!({"id": 2}));

    let event = json!({"event": "status", "data": {"state": "idle"}, "extra": 42});
    peer.send(event.clone());
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Connecting);
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Up);
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Event(event));
}

#[test]
fn topics_enabled_during_reconnect_are_subscribed_after_negotiation() {
    let (_dir, listener, path) = test_socket();
    let (tx, rx) = mpsc::channel();
    let subscription = Subscription::spawn_with(
        path,
        Arc::new(move |msg| {
            let _ = tx.send(msg);
        }),
        false,
    );
    let mut first = Peer::accept(&listener);
    first.expect_line(SUBSCRIBE_WITHOUT_METERS);
    first.send(json!({"id": 1, "ok": null}));
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Connecting);
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Up);
    drop(first);
    assert_eq!(
        rx.recv_timeout(TEST_TIMEOUT).unwrap(),
        SubMsg::Down("The engine stopped.".into())
    );

    // The base request is already on the wire while we change the desired topics.
    let mut reconnect = Peer::accept(&listener);
    reconnect.expect_line(SUBSCRIBE_WITHOUT_METERS);
    subscription.set_spectrum(true);
    subscription.set_meters(true);
    reconnect.send(json!({"id": 1, "ok": null}));
    reconnect.expect_line(SUBSCRIBE_SPECTRUM);
    reconnect.expect_line(SUBSCRIBE_METERS);
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Up);

    subscription.set_spectrum(false);
    let mut silent_reconnect = Peer::accept(&listener);
    silent_reconnect.expect_line(SUBSCRIBE_ALL);
    silent_reconnect.send(json!({"id": 1, "ok": null}));
    let event = json!({"event": "meters", "data": []});
    silent_reconnect.send(event.clone());
    assert_eq!(rx.recv_timeout(TEST_TIMEOUT).unwrap(), SubMsg::Event(event));
}

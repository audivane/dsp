//! Loopback tests: request checks, pairing, cookies, uploads and one
//! WebSocket round trip against a fake engine socket.

use crate::files::Limits;
use crate::gateway::{Gateway, Parts};
use crate::net::{Iface, NetCache};
use crate::settings::Settings;
use crate::ui::Ui;
use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, Response, StatusCode, header};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

const PAGE: &str =
    "<!doctype html><html><head><script>var t = 1;</script></head><body></body></html>";
const HOST: &str = "192.168.1.20:7380";
const ORIGIN: &str = "http://192.168.1.20:7380";

fn ifaces() -> Vec<Iface> {
    vec![
        Iface {
            ip: "127.0.0.1".parse().unwrap(),
            prefix: 8,
            virtual_if: false,
        },
        Iface {
            ip: "192.168.1.20".parse().unwrap(),
            prefix: 24,
            virtual_if: false,
        },
    ]
}

fn gateway(dir: &Path, port: u16, engine: PathBuf, limits: Limits) -> Arc<Gateway> {
    let gw = Gateway::new(Parts {
        port,
        settings: Settings::default(),
        hostname: "minipc".into(),
        files_root: dir.join("files"),
        devices_file: dir.join("web-devices.json"),
        ui: Ui::from_index(PAGE, None),
        net: NetCache::fixed(ifaces()),
        engine_path: Arc::new(move || engine.clone()),
        limits,
    });
    gw.files.ensure_dirs().unwrap();
    gw
}

fn app(gw: &Arc<Gateway>, peer: &str) -> Router {
    let addr: SocketAddr = format!("{peer}:50000").parse().unwrap();
    crate::http::router(gw.clone()).layer(MockConnectInfo(addr))
}

async fn send(app: &Router, req: Request<Body>) -> Response<Body> {
    app.clone().oneshot(req).await.unwrap()
}

async fn body_json(r: Response<Body>) -> Value {
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice(&b).unwrap_or(Value::Null)
}

fn get(path: &str) -> axum::http::request::Builder {
    Request::get(path).header(header::HOST, HOST)
}

fn pair_req(code: &str) -> Request<Body> {
    Request::post("/api/pair")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::USER_AGENT,
            "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)",
        )
        .body(Body::from(json!({"code": code}).to_string()))
        .unwrap()
}

/// A short valid mono 16-bit WAV.
fn wav(frames: u32) -> Vec<u8> {
    let data = frames * 2;
    let mut v = Vec::new();
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&48_000u32.to_le_bytes());
    v.extend_from_slice(&96_000u32.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data.to_le_bytes());
    v.resize(v.len() + data as usize, 0);
    v
}

fn no_engine(dir: &Path) -> PathBuf {
    dir.join("no-engine.sock")
}

#[tokio::test]
async fn peer_host_and_origin_checks() {
    let dir = tempfile::tempdir().unwrap();
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), Limits::default());
    let lan = app(&gw, "192.168.1.30");

    let r = send(&lan, get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let h = r.headers().clone();
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["x-frame-options"], "DENY");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert!(
        h["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("'sha256-")
    );
    assert!(h.get("access-control-allow-origin").is_none());
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    // The marker carries the build `hello` reports.
    let marker = format!("<meta name=\"avdsp-gateway\" content=\"{}\">", gw.ui.build);
    assert!(String::from_utf8_lossy(&b).contains(&marker));
    for p in ["/p/483921", "/P/483921", "/devices"] {
        let r = send(&lan, get(p).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status(), StatusCode::OK, "{p}");
    }
    // The page by its file name goes to `/`, never served without the
    // marker.
    for p in ["/index.html", "/Index.HTML", "//index.html"] {
        let r = send(&lan, get(p).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "{p}");
        assert_eq!(r.headers()[header::LOCATION], "/", "{p}");
    }

    // A foreign peer, even with a good Host.
    let far = app(&gw, "8.8.8.8");
    let r = send(&far, get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    // Foreign or missing Host (DNS rebinding).
    for host in ["evil.example:7380", "192.168.1.20:80", "192.168.1.20"] {
        let req = Request::get("/")
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap();
        let r = send(&lan, req).await;
        assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST, "{host}");
        assert_eq!(r.headers()["x-frame-options"], "DENY");
    }
    let r = send(&lan, Request::get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::MISDIRECTED_REQUEST);
    let r = send(
        &lan,
        get("/")
            .header(header::HOST, "localhost:7380")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::MISDIRECTED_REQUEST,
        "two Host headers"
    );

    // POST without or with a wrong Origin.
    for origin in [
        None,
        Some("http://evil.example"),
        Some("https://192.168.1.20:7380"),
    ] {
        let mut req = Request::post("/api/pair")
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        let r = send(&lan, req.body(Body::from("{\"code\":\"1\"}")).unwrap()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{origin:?}");
    }
    // DELETE without or with a wrong Origin, too.
    for origin in [None, Some("http://evil.example")] {
        let mut req = Request::delete("/api/upload-set/abc").header(header::HOST, HOST);
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        let r = send(&lan, req.body(Body::empty()).unwrap()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "DELETE {origin:?}");
    }
    // A WebSocket upgrade from another origin.
    let req = get("/ws")
        .header(header::ORIGIN, "http://evil.example")
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "upgrade")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&lan, req).await.status(), StatusCode::FORBIDDEN);

    // Unpaired.
    let r = send(&lan, get("/api/session").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let v = body_json(r).await;
    assert_eq!(v["paired"], false);
    assert_eq!(v["api"], 1);
    assert_eq!(v["build"], json!(gw.ui.build));
    let r = send(&lan, get("/ws").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = send(&lan, get("/api/anything").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

fn cookie_of(r: &Response<Body>) -> String {
    let c = r.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_string();
    for part in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=315360000"] {
        assert!(c.contains(part), "{c}");
    }
    assert!(!c.contains("Secure"));
    c.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn pairing_cookie_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), Limits::default());
    let lan = app(&gw, "192.168.1.30");

    // No code minted: wrong.
    let r = send(&lan, pair_req("123456")).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(r).await["error"], "invalid");

    // Five wrong tries burn the live code.
    let code = gw.new_code();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..4 {
        let r = send(&lan, pair_req(wrong)).await;
        assert_eq!(body_json(r).await["error"], "invalid");
    }
    let r = send(&lan, pair_req(wrong)).await;
    assert_eq!(body_json(r).await["error"], "locked");
    let r = send(&lan, pair_req(&code)).await;
    assert_eq!(body_json(r).await["error"], "locked");

    // A new code works once and sets the cookie.
    let code = gw.new_code();
    let r = send(&lan, pair_req(&code)).await;
    assert_eq!(r.status(), StatusCode::OK);
    let cookie = cookie_of(&r);
    let v = body_json(r).await;
    assert_eq!(v["device"]["name"], "iPhone");
    let id = v["device"]["id"].as_str().unwrap().to_string();
    let r = send(&lan, pair_req(&code)).await;
    assert_eq!(body_json(r).await["error"], "invalid");

    let r = send(
        &lan,
        get("/api/session")
            .header(header::COOKIE, format!("theme=dark; {cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = body_json(r).await;
    assert_eq!(v["paired"], true);
    assert_eq!(v["device"]["id"], json!(id));
    assert_eq!(v["platform"], json!(Gateway::platform()));

    // A forged cookie, then the real one after revocation.
    let r = send(
        &lan,
        get("/api/session")
            .header(header::COOKIE, "avdsp_device=AAAA")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    gw.revoke(Some(&id), None).unwrap();
    let r = send(
        &lan,
        get("/api/session")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

fn upload_req(cookie: &str, kind: &str, name: &str, body: Vec<u8>) -> Request<Body> {
    let len = body.len();
    Request::post(format!("/api/upload/{kind}/{name}"))
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, len)
        .body(Body::from(body))
        .unwrap()
}

async fn paired_cookie(gw: &Arc<Gateway>, lan: &Router) -> String {
    let code = gw.new_code();
    let r = send(lan, pair_req(&code)).await;
    assert_eq!(r.status(), StatusCode::OK);
    cookie_of(&r)
}

#[tokio::test]
async fn uploads_are_capped_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        ir: 64 << 10,
        binaural: 128 << 10,
        folder: 100 << 10,
        reserve: 0,
    };
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), limits);
    let lan = app(&gw, "192.168.1.30");
    let cookie = paired_cookie(&gw, &lan).await;

    let r = send(&lan, upload_req("", "ir", "a.wav", wav(100))).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let r = send(&lan, upload_req(&cookie, "ir", "Room%201.wav", wav(1000))).await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = body_json(r).await;
    let path = v["path"].as_str().unwrap().to_string();
    assert_eq!(
        PathBuf::from(&path),
        gw.files.kind_dir("ir").join("Room 1.wav")
    );
    assert_eq!(
        v["info"],
        json!({"channels": 1, "frames": 1000, "rate": 48000})
    );
    // The same content again: the same file.
    let r = send(&lan, upload_req(&cookie, "ir", "copy.wav", wav(1000))).await;
    assert_eq!(body_json(r).await["path"], json!(path));

    // Wrong content and wrong content type.
    let r = send(
        &lan,
        upload_req(&cookie, "ir", "x.wav", b"ID3 not a wave file".to_vec()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let hdf5 = [b"\x89HDF\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
    let r = send(&lan, upload_req(&cookie, "ir", "x.sofa", hdf5.clone())).await;
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let r = send(&lan, upload_req(&cookie, "binaural", "hrtf", hdf5)).await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = body_json(r).await;
    assert!(v["path"].as_str().unwrap().ends_with("hrtf.sofa"));
    assert_eq!(v["info"], Value::Null);
    let mut req = upload_req(&cookie, "ir", "x.wav", wav(10));
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
    assert_eq!(
        send(&lan, req).await.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    // Over the cap: by the declared length and by the bytes sent.
    let mut req = upload_req(&cookie, "ir", "big.wav", wav(10));
    req.headers_mut()
        .insert(header::CONTENT_LENGTH, (1u64 << 30).into());
    assert_eq!(
        send(&lan, req).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let mut req = upload_req(&cookie, "ir", "big.wav", wav(40_000));
    req.headers_mut().remove(header::CONTENT_LENGTH);
    assert_eq!(
        send(&lan, req).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // The folder cap.
    let r = send(&lan, upload_req(&cookie, "binaural", "b.wav", wav(60_000))).await;
    assert_eq!(r.status(), StatusCode::INSUFFICIENT_STORAGE);

    // Names that try to leave the folder; unknown kinds.
    for name in ["..%2Fescape.wav", "..", "a%5Cb.wav", "C%3Ax.wav"] {
        let r = send(&lan, upload_req(&cookie, "ir", name, wav(10))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{name}");
    }
    let r = send(&lan, upload_req(&cookie, "model", "a.onnx", wav(10))).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // No partial files are left behind.
    assert_eq!(std::fs::read_dir(gw.files.part_dir()).unwrap().count(), 0);
    for kind in crate::files::KINDS {
        for e in std::fs::read_dir(gw.files.kind_dir(kind)).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".part"), "{name}");
        }
    }
    assert!(!dir.path().join("escape.wav").exists());
}

#[cfg(unix)]
type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The next text message as JSON, or `{"closed": code}`.
#[cfg(unix)]
async fn next_msg(ws: &mut Ws) -> Value {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        let m = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await;
        match m {
            Ok(Some(Ok(Message::Text(t)))) => {
                return serde_json::from_str::<Value>(t.as_str()).unwrap();
            }
            Ok(Some(Ok(Message::Close(c)))) => {
                return json!({"closed": c.map(|c| u16::from(c.code))});
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// The reply to call `id`, skipping events.
#[cfg(unix)]
async fn reply_to(ws: &mut Ws, id: u64) -> Value {
    loop {
        let m = next_msg(ws).await;
        if m["id"] == id || m.get("closed").is_some() {
            return m;
        }
    }
}

/// A gateway served on a loopback port, with the shared subscription
/// started when there is an engine.
#[cfg(unix)]
async fn serve(dir: &Path, engine: Option<PathBuf>) -> (Arc<Gateway>, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let path = engine.clone().unwrap_or_else(|| no_engine(dir));
    let gw = gateway(dir, port, path, Limits::default());
    if let Some(e) = engine {
        gw.hub.start(Arc::new(move || e.clone()));
    }
    let app = crate::http::router(gw.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (gw, port)
}

#[cfg(unix)]
async fn ws_connect(port: u16, token: &str) -> Ws {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .unwrap();
    let h = req.headers_mut();
    h.insert(
        "origin",
        format!("http://127.0.0.1:{port}").parse().unwrap(),
    );
    h.insert("cookie", format!("avdsp_device={token}").parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn there_is_no_deletion_from_the_web() {
    use futures_util::SinkExt;
    let dir = tempfile::tempdir().unwrap();
    let (gw, port) = serve(dir.path(), None).await;
    let (_, token) = gw.devices.lock().unwrap().add("Test", 0).unwrap();
    let file = gw.files.kind_dir("ir").join("a.wav");
    std::fs::write(&file, b"RIFF").unwrap();
    let mut ws = ws_connect(port, &token).await;
    let msg = json!({"id": 1, "cmd": "file_delete", "args": {"path": file.to_string_lossy()}});
    ws.send(msg.to_string().into()).await.unwrap();
    let r = reply_to(&mut ws, 1).await;
    assert_eq!(r["err"]["code"], -32600, "{r}");
    assert!(file.exists());
    // The list works with the engine down and names the folder.
    let msg = json!({"id": 2, "cmd": "files_list"});
    ws.send(msg.to_string().into()).await.unwrap();
    let r = reply_to(&mut ws, 2).await;
    assert_eq!(r["ok"]["folder"], json!(gw.files.root().to_string_lossy()));
    assert_eq!(r["ok"]["files"][0]["name"], "a.wav");

    // A tab that goes away at once frees its place promptly.
    assert_eq!(gw.open_sockets(), 1);
    drop(ws);
    let quick = ws_connect(port, &token).await;
    drop(quick);
    let t = std::time::Instant::now();
    while gw.open_sockets() > 0 {
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "slot kept");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[test]
fn a_device_revoked_during_setup_is_never_registered() {
    let dir = tempfile::tempdir().unwrap();
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), Limits::default());
    let (d, _) = gw.devices.lock().unwrap().add("A", 1).unwrap();
    let hello = axum::extract::ws::Utf8Bytes::from_static("{}");

    // Revoked before registration: refused, not online.
    let (late, _lc) = crate::hub::SockHandle::new(1, d.id.clone());
    gw.revoke(Some(&d.id), None).unwrap();
    assert!(!gw.register_socket(&late, hello.clone()));
    assert!(gw.hub.online_devices().is_empty());

    // Registered first: the revocation closes it.
    let (d, _) = gw.devices.lock().unwrap().add("B", 1).unwrap();
    let (early, _ec) = crate::hub::SockHandle::new(2, d.id.clone());
    assert!(gw.register_socket(&early, hello));
    assert!(gw.hub.online_devices().contains(&d.id));
    gw.revoke(Some(&d.id), None).unwrap();
    assert_eq!(early.closing(), Some(crate::hub::CLOSE_UNPAIRED));
}

/// The last buffered write's error reaches the upload: `/dev/full` takes
/// the write and fails it when flushed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_last_write_is_not_a_finished_upload() {
    use tokio::io::AsyncWriteExt;
    let Ok(mut f) = tokio::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .await
    else {
        return;
    };
    f.write_all(b"RIFF....WAVE").await.unwrap();
    let e = crate::http::settle(&mut f).await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::StorageFull);
}

#[cfg(unix)]
#[test]
fn the_admin_socket_pairs_lists_and_revokes() {
    use audivane_platform::transport::Stream;
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), Limits::default());
    let sock = dir.path().join("run").join("audivane-web.sock");
    let admin = crate::admin::Admin::start(gw.clone(), &sock).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(crate::admin::Admin::start(gw.clone(), &sock).is_err());
    let s = Stream::connect(&sock).unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut w = s;
    let mut ask = |line: Value| -> Value {
        writeln!(w, "{line}").unwrap();
        let mut out = String::new();
        r.read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    };
    let st = ask(json!({"id": 1, "method": "status"}));
    assert_eq!(st["ok"]["port"], 7380);
    assert_eq!(st["ok"]["addresses"], json!(["192.168.1.20"]));
    assert_eq!(st["ok"]["engine"], "down");
    assert_eq!(st["ok"]["api"], 1);
    let p = ask(json!({"id": 2, "method": "pair", "params": {"invert": true}}));
    let code = p["ok"]["code"].as_str().unwrap().to_string();
    assert_eq!(
        p["ok"]["urls"],
        json!([format!("http://192.168.1.20:7380/p/{code}")])
    );
    assert_eq!(p["ok"]["qr_text"].as_str().unwrap().lines().count(), 15);
    assert_eq!(p["ok"]["expires_in_s"], 600);
    let svgs = p["ok"]["qr_svgs"].as_array().unwrap();
    assert_eq!(svgs.len(), 1);
    assert!(svgs[0].as_str().unwrap().starts_with("<svg"));
    // Cancelled, the code is no longer live.
    let c = ask(json!({"id": 20, "method": "pair_cancel", "params": {"code": code}}));
    assert_eq!(c, json!({"id": 20, "ok": null}));
    assert!(
        gw.pairing
            .lock()
            .unwrap()
            .expires_in(&code, std::time::Instant::now())
            .is_none()
    );
    let c = ask(json!({"id": 21, "method": "pair_cancel"}));
    assert_eq!(c["error"]["code"], -32602);
    // The code pairs a device.
    gw.devices.lock().unwrap().add("A", 1).unwrap();
    let d = ask(json!({"id": 3, "method": "devices"}));
    assert_eq!(d["ok"].as_array().unwrap().len(), 1);
    assert!(d["ok"][0].get("current").is_none());
    // Renames follow the browser's rules.
    let dev = d["ok"][0]["id"].as_str().unwrap().to_string();
    let r = ask(json!({"id": 30, "method": "rename", "params": {"id": dev, "name": "Kitchen"}}));
    assert_eq!(r, json!({"id": 30, "ok": null}));
    assert_eq!(gw.devices.lock().unwrap().list()[0].name, "Kitchen");
    let r = ask(json!({"id": 31, "method": "rename", "params": {"id": dev, "name": "  "}}));
    assert_eq!(r["error"]["code"], -32602);
    assert_eq!(r["error"]["message"], "A device needs a name.");
    let r = ask(json!({"id": 32, "method": "rename", "params": {"id": "nope", "name": "X"}}));
    assert_eq!(r["error"]["message"], "No device has that id.");
    let r = ask(json!({"id": 33, "method": "rename", "params": {"id": dev}}));
    assert_eq!(r["error"]["code"], -32602);
    let r = ask(json!({"id": 34, "method": "nope"}));
    assert_eq!(r["error"]["code"], -32600);
    let bad = ask(json!({"id": 4, "method": "revoke", "params": {"id": "nope"}}));
    assert_eq!(bad["error"]["code"], -32602);
    let ok = ask(json!({"id": 5, "method": "revoke", "params": {"id": "all"}}));
    assert_eq!(ok, json!({"id": 5, "ok": null}));
    assert_eq!(
        ask(json!({"id": 6, "method": "status"}))["ok"]["devices"],
        0
    );
    admin.stop();
    assert!(!sock.exists());
}

#[cfg(feature = "stems")]
#[test]
fn native_model_upload_limits_and_memory() {
    use crate::sets::{StartFile, plan_model};
    let file = |path: &str, bytes| StartFile {
        path: path.into(),
        bytes,
    };
    let files = [
        file("model.json", 64 << 10),
        file("weights.bin", 36 << 20),
        file("SHA256SUMS", 4 << 20),
    ];
    let plan = plan_model(&files).unwrap();
    assert_eq!(plan.total, (40 << 20) + (64 << 10));
    assert!(crate::http::model_set_memory_check(&plan, Some(300 << 20)).is_err());
    assert!(crate::http::model_set_memory_check(&plan, Some(512 << 20)).is_ok());
    for i in 0..3 {
        let mut bad = files.clone();
        bad[i].bytes += 1;
        assert!(plan_model(&bad).is_err());
        bad[i].bytes = 0;
        assert!(plan_model(&bad).is_err());
        bad[i] = files[(i + 1) % 3].clone();
        assert!(plan_model(&bad).is_err());
    }
    for (i, name) in [
        (0, "Model.json"),
        (1, "other.bin"),
        (1, "tier/weights.bin"),
        (1, "../weights.bin"),
        (2, "sha256sums"),
    ] {
        let mut bad = files.clone();
        bad[i].path = name.into();
        assert!(plan_model(&bad).is_err());
    }
    assert!(plan_model(&files[..2]).is_err());
    for root in ["stems-model.json", "independent.json"] {
        let mut mixed = files.to_vec();
        mixed.push(file(root, 10));
        assert!(plan_model(&mixed).is_err());
        assert!(plan_model(&[file(root, 10), file("split/model.ONNX", 100)]).is_ok());
    }
}

#[tokio::test]
async fn native_model_upload_requires_stems_and_declared_names() {
    let dir = tempfile::tempdir().unwrap();
    let gw = gateway(dir.path(), 7380, no_engine(dir.path()), Limits::default());
    let lan = app(&gw, "192.168.1.30");
    let cookie = paired_cookie(&gw, &lan).await;
    let post = |path: &str, content: &str, body: String| {
        Request::post(path)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, content)
            .body(Body::from(body))
            .unwrap()
    };
    let names = ["model.json", "weights.bin", "SHA256SUMS"];
    let files = names.map(|path| json!({"path": path, "bytes": 2}));
    let start = post(
        "/api/upload-set",
        "application/json",
        json!({"kind": "model", "files": files}).to_string(),
    );
    let response = send(&lan, start).await;
    if !cfg!(feature = "stems") {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        return;
    }
    assert_eq!(response.status(), StatusCode::OK);
    let reply = body_json(response).await;
    let id = reply["set"].as_str().unwrap();
    let upload = |name: &str| {
        post(
            &format!("/api/upload-set/{id}/{name}"),
            "application/octet-stream",
            "{}".into(),
        )
    };
    assert_eq!(
        send(&lan, upload("Weights.bin")).await.status(),
        StatusCode::BAD_REQUEST
    );
    for name in names {
        assert_eq!(
            send(&lan, upload(name)).await.status(),
            StatusCode::OK,
            "{name}"
        );
    }
}

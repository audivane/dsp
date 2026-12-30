//! `audivane-web`: the web gateway. A paired browser on the home network
//! controls the engine through it: the page, a WebSocket per tab that
//! forwards engine calls and events, uploads, and pairing. See
//! `docs/web-gateway.md`.

pub mod admin;
pub mod devices;
pub mod engine;
pub mod files;
pub mod gateway;
pub mod http;
pub mod hub;
pub mod net;
pub mod pairing;
pub mod qr;
pub mod sets;
pub mod settings;
pub mod ui;
pub mod watchers;
pub mod ws;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use audivane_dsp_ui::client::PathFn;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Default)]
pub struct Args {
    /// The built UI folder.
    pub ui: Option<PathBuf>,
    /// Port, in place of the settings file's.
    pub port: Option<u16>,
    /// The engine socket, in place of the default.
    pub socket: Option<PathBuf>,
}

/// Listen on both IP stacks: IPv6 only on the IPv6 socket, so the two never
/// clash. One that cannot bind (no IPv6) is skipped.
pub fn bind(port: u16) -> Result<Vec<tokio::net::TcpListener>> {
    use socket2::{Domain, Protocol, Socket, Type};
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for v6 in [false, true] {
        let addr: SocketAddr = if v6 {
            (Ipv6Addr::UNSPECIFIED, port).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, port).into()
        };
        let sock = (|| -> std::io::Result<std::net::TcpListener> {
            let domain = if v6 { Domain::IPV6 } else { Domain::IPV4 };
            let s = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
            if v6 {
                s.set_only_v6(true)?;
            }
            #[cfg(unix)]
            s.set_reuse_address(true)?;
            s.bind(&addr.into())?;
            s.listen(256)?;
            s.set_nonblocking(true)?;
            Ok(s.into())
        })();
        match sock.and_then(tokio::net::TcpListener::from_std) {
            Ok(l) => out.push(l),
            Err(e) => errors.push(format!("{addr}: {e}")),
        }
    }
    if out.is_empty() {
        anyhow::bail!("cannot listen on port {port}: {}", errors.join("; "));
    }
    for e in errors {
        log::info!("not listening on {e}");
    }
    Ok(out)
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run(args: Args) -> Result<()> {
    let dirs = settings::Dirs::from_platform()?;
    let settings = settings::Settings::load(&dirs.config);
    let port = args.port.unwrap_or(settings.port);
    let ui_dir = args
        .ui
        .or_else(ui::default_dir)
        .context("no UI folder; pass --ui")?;
    let ui = ui::Ui::load(&ui_dir)?;
    let engine_path: PathFn = match args.socket {
        Some(p) => Arc::new(move || p.clone()),
        None => Arc::new(audivane_dsp_ui::paths::socket_path),
    };
    let listeners = bind(port)?;
    let gw = gateway::Gateway::new(gateway::Parts {
        port,
        settings,
        hostname: gethostname::gethostname().to_string_lossy().into_owned(),
        files_root: dirs.files.clone(),
        devices_file: dirs.devices_file(),
        ui,
        net: net::NetCache::new(),
        engine_path: engine_path.clone(),
        limits: files::Limits::default(),
    });
    gw.files
        .ensure_dirs()
        .with_context(|| format!("cannot create {}", gw.files.root().display()))?;
    let startup_status = gw.engine.call("status", None).ok();
    gw.clean_partial_at_start(startup_status.as_ref());
    gw.hub.start(engine_path);
    let admin = admin::Admin::start(gw.clone(), &dirs.admin_socket())?;

    // Partial uploads left for an hour go.
    let cleaner = {
        let gw = gw.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(600));
            loop {
                t.tick().await;
                let gw = gw.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    gw.files.clean_parts(Some(Duration::from_secs(3600)))
                })
                .await;
            }
        })
    };

    let app = http::router(gw.clone());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut servers = Vec::new();
    for l in listeners {
        let addr = l.local_addr()?;
        log::info!("listening on http://{addr}");
        let mut rx = stop_rx.clone();
        let app = app.clone();
        servers.push(tokio::spawn(async move {
            let serve = axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|s| *s).await;
                });
            if let Err(e) = serve.await {
                log::error!("server: {e}");
            }
        }));
    }
    for a in net::display_addresses(&gw.interfaces()) {
        log::info!(
            "open http://{} on a paired device",
            net::host_port(&a, port)
        );
    }

    stop_signal().await;
    log::info!("stopping");
    cleaner.abort();
    admin.stop();
    let hub = gw.hub.clone();
    let _ = tokio::task::spawn_blocking(move || hub.stop(hub::CLOSE_STOPPING)).await;
    // Let the pages get their close frames.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while gw.open_sockets() > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = stop_tx.send(true);
    for s in servers {
        let _ = tokio::time::timeout(Duration::from_secs(5), s).await;
    }
    Ok(())
}

//! `engine-web`: the Audivane DSP daemon module for the browser.
//!
//! Built for `wasm32-wasip1-threads`, `_start` runs in the engine's main
//! worker. It is the body of the desktop daemon's `main` without the CLI,
//! OS signals or service supervision: load the config from `/config`, boot
//! the control `Service` around the real engine (`WaitingEngine` until the
//! browser output driver is wired; `RealEngine` once it is), and publish
//! the shared-memory IPC table through the host import `ipc_ready` when the
//! listener binds. The host stops it with the IPC `shutdown` call.

#[cfg(any(target_os = "wasi", test))]
mod player;
#[cfg(any(target_os = "wasi", test))]
mod separation;

// Share the streaming pipeline and tensor kernels with the desktop worker.
// Only its small model interface is local, leaving the ONNX host out of WASM.
#[cfg(any(target_os = "wasi", test))]
mod model;
#[cfg(any(target_os = "wasi", test))]
#[allow(dead_code)]
mod native;
#[cfg(any(target_os = "wasi", test))]
#[path = "../../stems/src/pipeline.rs"]
#[allow(dead_code)]
mod pipeline;
#[cfg(any(target_os = "wasi", test))]
#[path = "../../stems/src/resample.rs"]
mod resample;
#[cfg(any(target_os = "wasi", test))]
#[path = "../../stems/src/tensor/mod.rs"]
#[allow(dead_code, unused_imports)]
mod tensor;

#[cfg(not(target_os = "wasi"))]
fn main() {
    eprintln!("engine-web is built for wasm32-wasip1-threads only");
}

#[cfg(target_os = "wasi")]
fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();
    if let Err(err) = run() {
        log::error!("{err:#}");
        eprintln!("engine-web: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "wasi")]
fn run() -> anyhow::Result<()> {
    use audivane_dsp_daemon::api::Engine;
    use audivane_dsp_daemon::control::config::{self, ConfigStore};
    use audivane_dsp_daemon::control::cpu_budget;
    use audivane_dsp_daemon::control::daemon::{Daemon, DaemonOptions};
    use audivane_dsp_daemon::control::ipc;
    use audivane_dsp_daemon::engine::waiting::{NO_ENGINE_TEXT, WaitingEngine};
    use audivane_dsp_daemon::engine::{HAS_OUTPUT_DRIVER, RealEngine};
    use std::sync::Arc;

    // The design workspace cap before the config's designs are validated.
    cpu_budget::init_design_workspace();
    cpu_budget::machine();

    let socket = ipc::socket_path(None).map_err(anyhow::Error::msg)?;
    let store = Arc::new(ConfigStore::new(ConfigStore::default_path()));
    let loaded = store.load();
    if let Some(warning) = &loaded.warning {
        log::warn!("{warning}");
    }
    let config = loaded.config;
    log::info!(
        "engine-web {} starting: device {}, socket {}",
        env!("CARGO_PKG_VERSION"),
        config.device,
        socket.display()
    );

    // `RealEngine::start_with_recovery` is the desktop path. On wasm
    // without a driver yet (`HAS_OUTPUT_DRIVER` is false until the browser
    // output driver is wired) the waiting engine answers every call and
    // reports why nothing plays.
    let engine: Arc<dyn Engine> = if HAS_OUTPUT_DRIVER {
        match RealEngine::start_with_recovery(&config) {
            Ok(engine) => engine as Arc<dyn Engine>,
            Err(err) => {
                let present = config::device_present(&config.device);
                log::error!("cannot start the engine: {}", err.error);
                let engine = WaitingEngine::after_start_failure(config.clone(), present, err);
                if let Some(reason) = engine.snapshot().error {
                    log::warn!("waiting: {reason}");
                }
                Arc::new(engine)
            }
        }
    } else {
        log::warn!("waiting: {NO_ENGINE_TEXT}");
        Arc::new(WaitingEngine::new(config.clone(), NO_ENGINE_TEXT.into()))
    };

    let opts = DaemonOptions::new(socket).with_store(Arc::clone(&store));
    // `Daemon::start` binds the IPC listener, which allocates and publishes
    // the shared-memory IPC table once through `audivane::ipc_ready`.
    let daemon = match Daemon::start(Arc::clone(&engine), config, opts) {
        Ok(daemon) => daemon,
        Err(err) => {
            engine.shutdown();
            return Err(err);
        }
    };
    // The local file player runs beside the daemon: its control channel is
    // published through `audivane::player_ready` and its feed thread writes
    // into the DSP endpoint. It is stopped before the daemon tears down.
    let player = player::start();
    // The host requests shutdown with the IPC `shutdown` call; there are no
    // OS signals in the module. Wait for the request, then tear down.
    daemon.wait();
    player.shutdown();
    daemon.shutdown();
    Ok(())
}

//! `audivane-dsp`: the engine daemon (systemd user service).
//!
//! Loads the config, starts the engine, the PipeWire graph watcher, the MPRIS
//! watcher and the control socket, then waits for SIGTERM/SIGINT or an IPC
//! `shutdown` before tearing everything down gracefully (the previous default
//! sink is restored, the device is released and the socket removed).

use audivane_dsp_daemon::api::Engine;
use audivane_dsp_daemon::control::config::{self, ConfigStore};
use audivane_dsp_daemon::control::daemon::{Daemon, DaemonOptions};
use audivane_dsp_daemon::control::ipc;
use audivane_dsp_daemon::engine::waiting::{NO_ENGINE_TEXT, WaitingEngine};
use audivane_dsp_daemon::engine::{HAS_OUTPUT_DRIVER, RealEngine};
use audivane_dsp_daemon::platform::{lifecycle, rt};
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "audivane-dsp",
    version,
    about = "Audivane DSP engine daemon",
    long_about = "Applies EQ, convolution and upsampling to system or per-app audio and \
                  drives the DAC directly. Control it with `avdsp ctl`."
)]
struct Args {
    /// Config file (default: $XDG_CONFIG_HOME/audivane-dsp/config.json).
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Control socket (default: $AUDIVANE_DSP_SOCKET or
    /// $XDG_RUNTIME_DIR/audivane-dsp.sock).
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Keep running in the foreground. This is implied: the daemon never
    /// forks, so a systemd `Type=simple` unit works.
    #[arg(long)]
    foreground: bool,
    /// Log filter (off, error, warn, info, debug, trace). RUST_LOG wins when
    /// both are set.
    #[arg(long, value_name = "LEVEL", default_value = "info")]
    log_level: String,
}

fn main() {
    let args = Args::parse();

    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| args.log_level.clone());
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter))
        .format_timestamp_millis()
        .init();

    if let Err(err) = run(args) {
        log::error!("{err:#}");
        eprintln!("audivane-dsp: {err:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> anyhow::Result<()> {
    // The `SIGXCPU` handler first, before the config is read and the
    // filters are designed (an automatic-length design takes seconds): the
    // signal's default action ends the process, and a PipeWire context can
    // set a soft `RLIMIT_RTTIME` before the engine's audio thread exists.
    if let Err(err) = rt::install_overload_guard() {
        log::warn!("could not install the SIGXCPU handler: {err}");
    }
    let socket = ipc::socket_path(args.socket.as_deref()).map_err(anyhow::Error::msg)?;
    // A second copy (e.g. started by hand while the service runs) would only
    // get "device reservation denied" from the first one: say what is going on
    // before touching the config or the device.
    if ipc::probe(&socket) {
        let how = if cfg!(target_os = "linux") {
            " (systemctl --user status audivane-dsp)"
        } else {
            " (avdsp service status)"
        };
        anyhow::bail!(
            "Audivane DSP is already running{how}. Its control socket {} answers; stop it \
             first to run another copy.",
            socket.display()
        );
    }
    // The design workspace cap, before the config's designs are validated.
    audivane_dsp_daemon::control::cpu_budget::init_design_workspace();
    audivane_dsp_daemon::control::cpu_budget::machine();
    let store = Arc::new(ConfigStore::new(
        args.config
            .clone()
            .unwrap_or_else(ConfigStore::default_path),
    ));
    let loaded = store.load();
    if let Some(warning) = &loaded.warning {
        log::warn!("{warning}");
    }
    let mut config = loaded.config;
    use audivane_dsp_daemon::control::uploads;
    if uploads::migrate_startup(&mut config, &uploads::default_root())
        && let Err(err) = store.save(&config)
    {
        log::warn!("cannot save {}: {err}", store.path().display());
    }
    // On Windows an empty device is waited for (an endpoint may come up
    // later); on Linux the config must name one.
    if config.device.is_empty() && HAS_OUTPUT_DRIVER && cfg!(target_os = "linux") {
        anyhow::bail!(
            "no ALSA output device configured (set `device` in {})",
            store.path().display()
        );
    }
    log::info!(
        "audivane-dsp {} starting: device {}, socket {}",
        env!("CARGO_PKG_VERSION"),
        config.device,
        socket.display()
    );
    log::debug!("config {}", store.path().display());

    // `hw:2,0` names whatever card the kernel numbered 2 this boot. While it
    // is present, pin it by card id so the next boot finds the same DAC.
    if config::device_present(&config.device)
        && let Some(stable) = config::stable_device_name(&config.device)
    {
        log::info!("device {} is {stable}; saving it by card id", config.device);
        config.device = stable;
        if let Err(err) = store.save(&config) {
            log::warn!("cannot save {}: {err}", store.path().display());
        }
    }

    // Identical DACs may have come up under each other's names: each
    // output follows its own USB device (an old config records them now).
    if audivane_dsp_daemon::control::device_identity::reconcile_at_start(&mut config)
        && let Err(err) = store.save(&config)
    {
        log::warn!("cannot save {}: {err}", store.path().display());
    }

    // A device that is not there (unplugged), or there but failing to open,
    // does not stop the engine: its sinks come up on the engine's own clock
    // and it opens the device when it can. Any other start failure still
    // leaves the daemon running: the app and `avdsp ctl` then show why and
    // can pick another device, instead of systemd restarting a failing
    // service until it gives up.
    //
    // Without an output driver on this OS the daemon runs the waiting
    // engine from the start: config, presets and the UI work, nothing
    // plays, and there is no device to wait for.
    let mut waiting = None;
    let started = if HAS_OUTPUT_DRIVER {
        RealEngine::start_with_recovery(&config).map(|engine| engine as Arc<dyn Engine>)
    } else {
        log::warn!("waiting: {NO_ENGINE_TEXT}");
        Ok(Arc::new(WaitingEngine::new(config.clone(), NO_ENGINE_TEXT.into())) as Arc<dyn Engine>)
    };
    let engine: Arc<dyn Engine> = match started {
        Ok(engine) => engine,
        Err(err) => {
            let present = config::device_present(&config.device);
            log::error!("cannot start the engine: {}", err.error);
            let engine = Arc::new(WaitingEngine::after_start_failure(
                config.clone(),
                present,
                err,
            ));
            if let Some(reason) = engine.snapshot().error {
                log::warn!("waiting: {reason}");
            }
            waiting = Some((Arc::clone(&engine), present));
            engine
        }
    };

    let opts = DaemonOptions::new(socket).with_store(Arc::clone(&store));
    let daemon = match Daemon::start(Arc::clone(&engine), config, opts) {
        Ok(daemon) => daemon,
        Err(err) => {
            // Do not leave the DAC reserved when the control socket is taken.
            engine.shutdown();
            return Err(err);
        }
    };

    // The software endpoints' feed (Windows, until the driver's endpoints
    // exist): test clients play WAV data into the engine through it. Next
    // to the control socket, whose folder exists now.
    #[cfg(windows)]
    let _feed =
        audivane_io_win::soft_endpoints_enabled().then(|| start_soft_feed(daemon.socket_path()));
    // No device yet (none was active at start): take the default one when
    // it appears, through the normal config path.
    #[cfg(windows)]
    adopt_default_device(daemon.service(), daemon.shutdown_flag())?;

    lifecycle::install_shutdown_handlers(Arc::clone(&daemon.shutdown_flag()))?;

    let restart = Arc::new(AtomicBool::new(false));
    if let Some((engine, present)) = waiting {
        watch_for_device(
            engine,
            present,
            daemon.shutdown_flag(),
            Arc::clone(&restart),
        )?;
    } else {
        watch_engine(engine, daemon.shutdown_flag(), Arc::clone(&restart))?;
    }

    // Block until SIGTERM/SIGINT (Windows: console close or end of
    // session) or `avdsp ctl shutdown`.
    daemon.wait();
    daemon.shutdown();
    if restart.load(Ordering::Acquire) {
        lifecycle::restart_self()?;
    }
    lifecycle::finished();
    Ok(())
}

/// Listen for software endpoint clients next to the control socket. A
/// failure only means nothing can play into the engine.
#[cfg(windows)]
fn start_soft_feed(control: &std::path::Path) -> Option<audivane_io_win::feed::FeedServer> {
    let path = audivane_io_win::feed::socket_path_for(control);
    match audivane_io_win::feed::FeedServer::start(audivane_io_win::soft::SoftCore::global(), &path)
    {
        Ok(server) => Some(server),
        Err(err) => {
            log::warn!("software endpoint feed unavailable: {err}");
            None
        }
    }
}

/// While the config names no device, look for a default one every second
/// and select it (saved, and passed to the engine and its driver together)
/// once one is there.
#[cfg(windows)]
fn adopt_default_device(
    service: Arc<audivane_dsp_daemon::control::Service>,
    shutdown: Arc<audivane_dsp_daemon::control::ShutdownFlag>,
) -> std::io::Result<()> {
    if !service.config().device.trim().is_empty() {
        return Ok(());
    }
    log::warn!("no output device yet; waiting for one");
    std::thread::Builder::new()
        .name("avdsp-default-device".into())
        .spawn(move || {
            while !shutdown.is_requested() {
                std::thread::sleep(DEVICE_POLL);
                if !service.config().device.trim().is_empty() {
                    return;
                }
                let Some(device) = config::default_playback_device() else {
                    continue;
                };
                match service.adopt_device_if_empty(device.clone()) {
                    Ok(true) => {
                        log::info!("output device {device} appeared; selected it");
                        return;
                    }
                    // The user picked one meanwhile.
                    Ok(false) => return,
                    Err(e) => log::warn!("cannot select output device {device}: {}", e.message),
                }
            }
        })?;
    Ok(())
}

/// How often a waiting daemon looks for its device.
const DEVICE_POLL: Duration = Duration::from_secs(1);

/// Retry startup when the device becomes available or measured crossfeed
/// can be retried. Reuse normal shutdown so a repairing edit reaches disk
/// before startup reads the config again.
fn watch_for_device(
    engine: Arc<WaitingEngine>,
    present_at_start: bool,
    shutdown: Arc<audivane_dsp_daemon::control::ShutdownFlag>,
    restart: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let start_device = engine.device();
    std::thread::Builder::new()
        .name("avdsp-device-wait".into())
        .spawn(move || {
            let mut was_present = present_at_start;
            while !shutdown.wait_timeout(DEVICE_POLL) {
                let device = engine.device();
                let present = config::device_present(&device);
                let changed = device != start_device;
                if present && (changed || !was_present || engine.retry_profile()) {
                    log::info!("retrying engine startup on {device}");
                    restart.store(true, Ordering::Release);
                    shutdown.request();
                    return;
                }
                was_present = present;
            }
        })?;
    Ok(())
}

/// Restart a running engine that can no longer play: its audio thread
/// ended. An unplugged device does not end it (the engine waits for the
/// device with its sinks up); this covers the failures it cannot recover
/// from by reopening.
fn watch_engine(
    engine: Arc<dyn Engine>,
    shutdown: Arc<audivane_dsp_daemon::control::ShutdownFlag>,
    restart: Arc<AtomicBool>,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("avdsp-engine-watch".into())
        .spawn(move || {
            while !shutdown.is_requested() {
                std::thread::sleep(DEVICE_POLL);
                if !engine.needs_restart() {
                    continue;
                }
                let device = engine.snapshot().device;
                if config::device_present(&device) {
                    // Still there, so not an unplug: do not restart in a
                    // tight loop if it keeps failing.
                    log::warn!("output device {device} stopped working; restarting the engine");
                    std::thread::sleep(RETRY_PRESENT_DEVICE);
                } else {
                    log::warn!("output device {device} is gone; restarting the engine");
                }
                restart.store(true, Ordering::Release);
                shutdown.request();
                return;
            }
        })?;
    Ok(())
}

/// Pause before restarting an engine whose device failed but is still present.
const RETRY_PRESENT_DEVICE: Duration = Duration::from_secs(5);

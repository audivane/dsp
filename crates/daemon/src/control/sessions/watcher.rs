//! The session watcher handle and its thread: the same public surface as
//! the Linux `GraphWatcher`, over any [`SessionBackend`].

use super::backend::{EndpointMatch, SessionBackend, Wake};
use super::state::State;
use crate::control::graph::Facts;
use crate::control::stream_level::{STREAM_VOLUME_TIMEOUT, Ticket};
use crate::control::volume_guard::{SLEW_TICK, VolumeEventLog};
use audivane_protocol::ipc::{AppRule, RpcError, SinkChoice, StreamVolume, VolumeGuard};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a start waits for the backend and its first look.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// What the watcher starts with.
#[derive(Clone, Debug)]
pub struct SessionOptions {
    pub dsp: EndpointMatch,
    pub direct: EndpointMatch,
    /// App rules for per-app routing.
    pub rules: Vec<AppRule>,
    /// Start in system-wide mode (make our DSP endpoint the default).
    pub system_default: bool,
    /// The default endpoints before takeover, for crash repair. `None`
    /// turns crash safety off (tests that never touch the default).
    pub restore_path: Option<PathBuf>,
    /// The apps whose endpoint this daemon persisted.
    pub apps_path: Option<PathBuf>,
    pub shared_rate: Option<u32>,
    pub shared_format_path: Option<PathBuf>,
    /// A full look this often even without a notification (a process that
    /// exited leaves an inactive session behind without one).
    pub resync: Duration,
}

pub(super) enum Command {
    /// Something changed: look again.
    Rescan,
    SetSystemDefault(bool),
    SetRules(Vec<AppRule>),
    RouteNode {
        node: u32,
        sink: SinkChoice,
    },
    SetVolumeGuard(VolumeGuard, Arc<VolumeEventLog>),
    SetStreamVolume {
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
        reply: mpsc::Sender<Result<StreamVolume, RpcError>>,
        ticket: Arc<Ticket>,
    },
    /// Stop, giving back the default and the app routes.
    Quit,
    /// Stop without giving anything back (test hook: what a crash leaves).
    QuitAbandon,
}

pub(super) struct Shared {
    pub(super) facts: Mutex<Facts>,
    #[cfg(windows)]
    pub(super) pause_candidates: Mutex<Vec<crate::control::players::StreamOwner>>,
    pub(super) generation: AtomicU64,
    /// The requested rate and its edit generation are read together by the watcher.
    pub(super) shared_rate: Mutex<(Option<u32>, u64)>,
    quit: AtomicBool,
    /// Why per-app routing is not available, when it is not.
    app_routing: Mutex<Option<String>>,
    /// Why the default endpoint cannot be set, when it cannot.
    default_routing: Mutex<Option<String>>,
}

/// Handle to the watcher thread. All methods are cheap and non-blocking
/// except [`Self::set_stream_volume`], which waits for its answer.
pub struct SessionWatcher {
    shared: Arc<Shared>,
    wake: Wake,
    tx: mpsc::Sender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SessionWatcher {
    /// Start the watcher thread; `make` builds the backend on that thread
    /// (COM objects stay where they were made) and gets the [`Wake`] its
    /// notifications use. Fails when the backend cannot be made.
    pub fn spawn_with<B, F>(opts: SessionOptions, make: F) -> anyhow::Result<Arc<Self>>
    where
        B: SessionBackend,
        F: FnOnce(Wake) -> anyhow::Result<B> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            facts: Mutex::new(Facts::default()),
            #[cfg(windows)]
            pause_candidates: Mutex::default(),
            generation: AtomicU64::new(0),
            shared_rate: Mutex::new((opts.shared_rate, 0)),
            quit: AtomicBool::new(false),
            app_routing: Mutex::new(None),
            default_routing: Mutex::new(None),
        });
        let wake = Wake::new(tx.clone());
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let thread_shared = Arc::clone(&shared);
        let thread_wake = wake.clone();
        let handle = thread::Builder::new()
            .name("avdsp-sessions".into())
            .spawn(move || run(thread_shared, opts, rx, thread_wake, make, ready_tx))?;
        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = handle.join();
                anyhow::bail!("{err}");
            }
            Err(_) => {
                // Leave the thread: it stops by itself once it gets going
                // and finds the handle gone.
                shared.quit.store(true, Ordering::SeqCst);
                let _ = tx.send(Command::Quit);
                anyhow::bail!("timed out starting the audio session watcher");
            }
        }
        Ok(Arc::new(Self {
            shared,
            wake,
            tx,
            thread: Mutex::new(Some(handle)),
        }))
    }

    #[cfg(windows)]
    pub(crate) fn pause_candidates(&self) -> Vec<crate::control::players::StreamOwner> {
        self.shared
            .pause_candidates
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    pub fn facts(&self) -> Facts {
        self.shared
            .facts
            .lock()
            .map(|f| f.clone())
            .unwrap_or_default()
    }

    /// Bumped whenever the facts change.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Relaxed)
    }

    /// False once the watcher has stopped (commands are dropped then).
    pub fn is_running(&self) -> bool {
        !self.shared.quit.load(Ordering::Relaxed)
    }

    /// Whether routing requests are delivered: always, while running
    /// (there is no metadata object to wait for on Windows; per-app
    /// routing has its own check, [`Self::app_routing_unavailable`]).
    pub fn has_metadata(&self) -> bool {
        self.is_running()
    }

    /// Why per-app routing does not work here, when it does not.
    pub fn app_routing_unavailable(&self) -> Option<String> {
        self.shared.app_routing.lock().ok().and_then(|r| r.clone())
    }

    /// Why the default endpoint cannot be set here, when it cannot.
    pub fn default_routing_unavailable(&self) -> Option<String> {
        self.shared
            .default_routing
            .lock()
            .ok()
            .and_then(|r| r.clone())
    }

    /// A queued rescan uses the most recent requested rate.
    pub fn set_shared_rate(&self, rate: u32) {
        let mut request = self
            .shared
            .shared_rate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if request.0 != Some(rate) {
            *request = (Some(rate), request.1.wrapping_add(1));
            self.wake.wake();
        }
    }

    /// Enter or leave system-wide routing.
    pub fn set_system_default(&self, enabled: bool) {
        self.send(Command::SetSystemDefault(enabled));
    }

    /// Replace the app rules; matching apps are routed at once.
    pub fn set_rules(&self, rules: Vec<AppRule>) {
        self.send(Command::SetRules(rules));
    }

    /// Guard the volume of app streams on our endpoints.
    pub fn set_volume_guard(&self, guard: VolumeGuard, log: Arc<VolumeEventLog>) {
        self.send(Command::SetVolumeGuard(guard, log));
    }

    /// Route one stream's app to one of our endpoints (`Default` hands it
    /// back to what it had).
    pub fn route_node(&self, node: u32, sink: SinkChoice) {
        self.send(Command::RouteNode { node, sink });
    }

    /// Set one app stream's level and/or mute and wait for the answer.
    pub fn set_stream_volume(
        &self,
        node: u32,
        volume_db: Option<f64>,
        muted: Option<bool>,
    ) -> Result<StreamVolume, RpcError> {
        let stopped = || RpcError {
            code: RpcError::BAD_STATE,
            message: format!(
                "the {} has stopped; cannot set stream volumes",
                super::WATCHER_NAME
            ),
        };
        if !self.is_running() {
            return Err(stopped());
        }
        let (reply, answer) = mpsc::channel();
        let ticket = Arc::new(Ticket::default());
        if self
            .tx
            .send(Command::SetStreamVolume {
                node,
                volume_db,
                muted,
                reply,
                ticket: Arc::clone(&ticket),
            })
            .is_err()
        {
            return Err(stopped());
        }
        match answer.recv_timeout(STREAM_VOLUME_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(stopped()),
            Err(mpsc::RecvTimeoutError::Timeout) if ticket.abandon() => Err(RpcError {
                code: RpcError::IO,
                message: format!(
                    "the {} did not answer in time; nothing was changed",
                    super::WATCHER_NAME
                ),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                answer.recv().unwrap_or_else(|_| Err(stopped()))
            }
        }
    }

    fn send(&self, command: Command) {
        if !self.is_running() || self.tx.send(command).is_err() {
            log::warn!(
                "the {} has stopped; the routing change was not applied",
                super::WATCHER_NAME
            );
        }
    }

    /// Stop, giving back the default endpoint and the app routes first.
    pub fn shutdown(&self) {
        self.stop(Command::Quit);
    }

    /// Test hook: stop without giving anything back, leaving what a crash
    /// would (the default still ours, the restore files on disk).
    #[doc(hidden)]
    pub fn stop_without_restore(&self) {
        self.stop(Command::QuitAbandon);
    }

    fn stop(&self, command: Command) {
        if self.shared.quit.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.tx.send(command);
        let thread = self.thread.lock().ok().and_then(|mut t| t.take());
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

impl Drop for SessionWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run<B, F>(
    shared: Arc<Shared>,
    opts: SessionOptions,
    rx: mpsc::Receiver<Command>,
    wake: Wake,
    make: F,
    ready: mpsc::Sender<Result<(), String>>,
) where
    B: SessionBackend,
    F: FnOnce(Wake) -> anyhow::Result<B>,
{
    let backend = match make(wake.clone()) {
        Ok(backend) => backend,
        Err(err) => {
            shared.quit.store(true, Ordering::SeqCst);
            let _ = ready.send(Err(format!("{err:#}")));
            return;
        }
    };
    if let Ok(mut slot) = shared.app_routing.lock() {
        *slot = backend.app_routing().err();
    }
    if let Ok(mut slot) = shared.default_routing.lock() {
        *slot = backend.default_routing().err();
    }
    let resync = opts.resync;
    let mut state = State::new(backend, opts, Arc::clone(&shared));
    wake.taken();
    state.rescan();
    let mut last_scan = Instant::now();
    if ready.send(Ok(())).is_err() {
        // The start timed out and was reported as failed: nothing of
        // ours may stay behind.
        state.quit();
        return;
    }
    loop {
        let wait = if state.guarding() {
            SLEW_TICK
        } else {
            resync.saturating_sub(last_scan.elapsed())
        }
        .max(Duration::from_millis(1));
        match rx.recv_timeout(wait) {
            Ok(Command::Rescan) => {
                wake.taken();
                state.rescan();
                last_scan = Instant::now();
            }
            Ok(Command::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                state.quit();
                break;
            }
            Ok(Command::QuitAbandon) => break,
            Ok(command) => state.handle(command),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        state.guard_tick();
        if last_scan.elapsed() >= resync {
            wake.taken();
            state.rescan();
            last_scan = Instant::now();
        }
    }
    shared.quit.store(true, Ordering::SeqCst);
}

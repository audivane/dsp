//! The watcher handle: connect, supervise, send commands, shut down.

use super::pw_thread::run_loop;
use super::*;

/// Handle to the watcher thread. All methods are cheap and non-blocking.
pub struct GraphWatcher {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl GraphWatcher {
    fn new(opts: &GraphOptions) -> Self {
        let shared = Arc::new(Shared {
            facts: Mutex::new(Facts::default()),
            generation: AtomicU64::new(0),
            want_default: AtomicBool::new(opts.system_default),
            default_name: Mutex::new(opts.dsp_sink_name.clone()),
            meta_ready: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            connection: Mutex::new(Connection {
                sender: None,
                rules: opts.rules.clone(),
                guard: None,
            }),
            wake: Condvar::new(),
        });
        Self {
            shared,
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Start the watcher. It keeps trying if the PipeWire session is unavailable.
    pub fn spawn(opts: GraphOptions) -> anyhow::Result<Arc<Self>> {
        let watcher = Arc::new(Self::new(&opts));
        let shared = Arc::clone(&watcher.shared);
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("avdsp-graph".into())
            .spawn(move || supervise_connections(thread_shared, opts, ready_tx))?;

        watcher.threads.lock().unwrap().push(handle);
        let _ = ready_rx.recv_timeout(Duration::from_secs(4));

        // Supervisor: keeps the system default pointed at our sink while
        // system mode is active (WirePlumber may re-evaluate it when devices
        // come and go). Doing this from its own thread keeps the metadata
        // write out of PipeWire property callbacks.
        let sup_shared = Arc::clone(&shared);
        let supervisor = thread::Builder::new()
            .name("avdsp-graph-sup".into())
            .spawn(move || {
                while !wait_for_quit(&sup_shared, DEFAULT_ASSERT_INTERVAL) {
                    if !sup_shared.want_default.load(Ordering::Relaxed) {
                        continue;
                    }
                    let name = sup_shared
                        .default_name
                        .lock()
                        .map(|n| n.clone())
                        .unwrap_or_default();
                    let stale = sup_shared
                        .facts
                        .lock()
                        .map(|f| {
                            // Also when our sink vanished while still the
                            // default: the handler then hands it back.
                            f.default_sink.as_deref() != Some(name.as_str())
                                || f.sink(SinkChoice::Dsp).is_none()
                        })
                        .unwrap_or(false);
                    if stale && let Some(tx) = &sup_shared.connection.lock().unwrap().sender {
                        let _ = tx.send(Command::AssertSystemDefault);
                    }
                }
            })?;

        watcher.threads.lock().unwrap().push(supervisor);
        Ok(watcher)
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

    /// Whether the current graph is ready to accept commands.
    pub fn is_running(&self) -> bool {
        self.shared.connected.load(Ordering::Acquire)
    }

    /// True while the `default` metadata is bound, i.e. requests that write
    /// per-stream routing keys are actually delivered.
    pub fn has_metadata(&self) -> bool {
        self.shared.meta_ready.load(Ordering::Relaxed)
    }

    /// Why per-app routing does not work, when it does not. PipeWire always
    /// has it (a missing `default` metadata is [`Self::has_metadata`]).
    pub fn app_routing_unavailable(&self) -> Option<String> {
        None
    }

    /// Why the default sink cannot be set, when it cannot (never here).
    pub fn default_routing_unavailable(&self) -> Option<String> {
        None
    }

    /// Enter or leave system-wide routing. Entering remembers the current
    /// default and points `default.audio.sink` at our DSP sink; leaving
    /// restores (or clears) it.
    pub fn set_system_default(&self, enabled: bool) {
        let connection = self.shared.connection.lock().unwrap();
        self.shared.want_default.store(enabled, Ordering::Relaxed);
        if let Some(tx) = &connection.sender {
            let _ = tx.send(Command::SetSystemDefault(enabled));
        }
    }

    /// Replace the app rules; matching streams are moved immediately.
    pub fn set_rules(&self, rules: Vec<AppRule>) {
        let mut connection = self.shared.connection.lock().unwrap();
        connection.rules = rules;
        if let Some(tx) = &connection.sender {
            let _ = tx.send(Command::SetRules(connection.rules.clone()));
        }
    }

    /// Guard the volume of app streams on our sinks; blocked changes go to
    /// `log`. Sending the same guard again is a no-op.
    pub fn set_volume_guard(&self, guard: VolumeGuard, log: Arc<VolumeEventLog>) {
        let mut connection = self.shared.connection.lock().unwrap();
        if let Some(tx) = &connection.sender {
            let _ = tx.send(Command::SetVolumeGuard(guard, Arc::clone(&log)));
        }
        connection.guard = Some((guard, log));
    }

    /// Route one stream to one of our sinks (`Default` unroutes it).
    pub fn route_node(&self, node: u32, sink: SinkChoice) {
        if !self.send(Command::RouteNode { node, sink }) {
            log::warn!("PipeWire graph unavailable; the route was not applied");
        }
    }

    pub(super) fn send(&self, command: Command) -> bool {
        self.is_running()
            && self
                .shared
                .connection
                .lock()
                .unwrap()
                .sender
                .as_ref()
                .is_some_and(|tx| tx.send(command).is_ok())
    }

    /// Stop the loop, restoring the previous default sink first.
    pub fn shutdown(&self) {
        self.stop(Command::Quit);
    }

    /// Test hook: stop the loop *without* restoring the session default, so
    /// what remains behind is exactly what `kill -9` would leave (the default
    /// still pointing at our sink and the restore file still on disk).
    #[doc(hidden)]
    pub fn stop_without_restore(&self) {
        self.stop(Command::QuitAbandon);
    }

    fn stop(&self, command: Command) {
        {
            let connection = self.shared.connection.lock().unwrap();
            if self.shared.quit.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(tx) = &connection.sender {
                let _ = tx.send(command);
            }
            self.shared.wake.notify_all();
        }
        let threads = self
            .threads
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

impl Drop for GraphWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wait_for_quit(shared: &Shared, delay: Duration) -> bool {
    let connection = shared.connection.lock().unwrap();
    let _wait = shared
        .wake
        .wait_timeout_while(connection, delay, |_| !shared.quit.load(Ordering::Acquire))
        .unwrap();
    shared.quit.load(Ordering::Acquire)
}

fn supervise_connections(shared: Arc<Shared>, opts: GraphOptions, ready: mpsc::Sender<()>) {
    use audivane_io_pw::reconnect::RetryBackoff;
    let mut ready = Some(ready);
    let mut backoff = RetryBackoff::new(Instant::now());
    while !shared.quit.load(Ordering::Acquire) {
        let connected = run_loop(Arc::clone(&shared), opts.clone(), &mut ready);
        shared.disconnect();
        if let Some(ready) = ready.take() {
            let _ = ready.send(());
        }
        let now = Instant::now();
        if connected {
            backoff = RetryBackoff::new(now);
        }
        if wait_for_quit(&shared, backoff.remaining(now)) {
            break;
        }
        backoff.failed(Instant::now());
    }
}

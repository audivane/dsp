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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_loss_discards_old_facts_and_preserves_routing_edits() {
        let watcher = GraphWatcher::new(&GraphOptions::default());
        let (sender, _receiver) = pw::channel::channel();
        watcher.shared.connection.lock().unwrap().sender = Some(sender);
        watcher.shared.connected.store(true, Ordering::Release);
        watcher.shared.meta_ready.store(true, Ordering::Release);
        watcher.shared.facts.lock().unwrap().default_sink = Some("old-sink".into());

        assert!(!watcher.shared.on_core_error(7));
        assert!(watcher.is_running());
        assert!(watcher.shared.on_core_error(pw::core::PW_ID_CORE));
        assert!(!watcher.is_running());
        assert!(!watcher.send(Command::RouteNode {
            node: 7,
            sink: SinkChoice::Direct
        }));
        watcher.shared.disconnect();
        assert_eq!(watcher.facts(), Facts::default());
        assert!(!watcher.has_metadata());

        watcher.set_system_default(false);
        let rules = vec![AppRule {
            app: "player".into(),
            sink: SinkChoice::Dsp,
        }];
        watcher.set_rules(rules.clone());
        assert!(!watcher.shared.want_default.load(Ordering::Acquire));
        assert_eq!(watcher.shared.connection.lock().unwrap().rules, rules);
    }

    #[test]
    fn a_late_default_metadata_ack_recovers_the_journal_in_app_mode() {
        use super::super::registry::track_default_metadata;
        use super::super::snapshot::{DefaultSnapshot, save_snapshot};
        use std::os::unix::net::UnixStream;

        let path = std::env::temp_dir().join(format!(
            "avdsp-late-default-{}-{:?}.json",
            std::process::id(),
            thread::current().id(),
        ));
        let previous = r#"{"name":"normal-output"}"#.to_owned();
        let ours = r#"{"name":"audivane_dsp"}"#.to_owned();
        save_snapshot(
            &path,
            &DefaultSnapshot {
                written: vec!["audivane_dsp".into()],
                effective: Some(previous.clone()),
                configured: Some(previous.clone()),
            },
        )
        .unwrap();
        let opts = GraphOptions {
            system_default: false,
            restore_path: Some(path.clone()),
            ..GraphOptions::default()
        };
        let watcher = GraphWatcher::new(&opts);

        // Local proxies over an inert socket pair, with no PipeWire server.
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let context = pw::context::ContextRc::new(&main_loop, None).unwrap();
        let (client, _peer) = UnixStream::pair().unwrap();
        let core = context.connect_fd_rc(client.into(), None).unwrap();
        let graph = Rc::new(RefCell::new(Graph::new(
            Arc::clone(&watcher.shared),
            opts,
            core.clone(),
        )));

        graph.borrow_mut().on_core_sync_done(core.sync(0).unwrap());
        assert!(graph.borrow().pending_recovery.is_some());
        let meta = core
            .create_object::<Metadata>("metadata", &pw::properties::PropertiesBox::new())
            .unwrap();
        track_default_metadata(&graph, meta);
        let mut graph = graph.borrow_mut();
        graph.default_sink = Some("audivane_dsp".into());
        graph.default_sink_raw = Some(ours.clone());
        graph.configured_sink = graph.default_sink.clone();
        graph.configured_sink_raw = Some(ours.clone());
        let snapshot_sync = graph.default_metadata_sync.unwrap();

        graph.on_core_sync_done(core.sync(0).unwrap());
        assert_eq!(graph.default_sink_raw.as_deref(), Some(ours.as_str()));
        assert!(graph.pending_recovery.is_some());

        graph.on_core_sync_done(snapshot_sync);
        assert_eq!(graph.default_sink_raw.as_deref(), Some(previous.as_str()));
        assert_eq!(
            graph.configured_sink_raw.as_deref(),
            Some(previous.as_str())
        );
        assert!(!graph.system_default);
        assert!(graph.pending_recovery.is_none());
        assert!(graph.journal.begin_quit_wait());
        assert!(
            path.is_file(),
            "keep the journal until the restore is acknowledged"
        );
        fs::remove_file(path).unwrap();
    }
}

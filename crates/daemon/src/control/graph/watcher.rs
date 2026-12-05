//! The watcher handle: connect, supervise, send commands, shut down.

use super::pw_thread::run_loop;
use super::*;

/// Handle to the watcher thread. All methods are cheap and non-blocking.
pub struct GraphWatcher {
    shared: Arc<Shared>,
    pub(super) tx: pw::channel::Sender<Command>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl GraphWatcher {
    /// Connect to PipeWire and start watching + routing.
    ///
    /// Returns an error when there is no usable PipeWire session; callers
    /// normally log that and run with an empty graph.
    pub fn spawn(opts: GraphOptions) -> anyhow::Result<Arc<Self>> {
        let (tx, rx) = pw::channel::channel();
        let shared = Arc::new(Shared {
            facts: Mutex::new(Facts::default()),
            generation: AtomicU64::new(0),
            want_default: AtomicBool::new(opts.system_default),
            default_name: Mutex::new(opts.dsp_sink_name.clone()),
            meta_ready: AtomicBool::new(false),
            quit: AtomicBool::new(false),
        });
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let thread_shared = Arc::clone(&shared);
        let thread_opts = opts.clone();
        let handle = thread::Builder::new()
            .name("avdsp-graph".into())
            .spawn(move || run_loop(thread_shared, thread_opts, rx, ready_tx))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = handle.join();
                anyhow::bail!("cannot connect to PipeWire: {err}");
            }
            Err(_) => {
                anyhow::bail!("timed out connecting to PipeWire");
            }
        }

        // Supervisor: keeps the system default pointed at our sink while
        // system mode is active (WirePlumber may re-evaluate it when devices
        // come and go). Doing this from its own thread keeps the metadata
        // write out of PipeWire property callbacks.
        let sup_shared = Arc::clone(&shared);
        let sup_tx = tx.clone();
        let supervisor = thread::Builder::new()
            .name("avdsp-graph-sup".into())
            .spawn(move || {
                while !sup_shared.quit.load(Ordering::Relaxed) {
                    thread::sleep(DEFAULT_ASSERT_INTERVAL);
                    if sup_shared.quit.load(Ordering::Relaxed) {
                        break;
                    }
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
                    if stale {
                        let _ = sup_tx.send(Command::AssertSystemDefault);
                    }
                }
            })?;

        Ok(Arc::new(Self {
            shared,
            tx,
            threads: Mutex::new(vec![handle, supervisor]),
        }))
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

    /// False once the PipeWire loop has stopped (commands are dropped then).
    pub fn is_running(&self) -> bool {
        !self.shared.quit.load(Ordering::Relaxed)
    }

    /// True while the `default` metadata is bound, i.e. requests that write
    /// per-stream routing keys are actually delivered.
    pub fn has_metadata(&self) -> bool {
        self.shared.meta_ready.load(Ordering::Relaxed)
    }

    /// Enter or leave system-wide routing. Entering remembers the current
    /// default and points `default.audio.sink` at our DSP sink; leaving
    /// restores (or clears) it.
    pub fn set_system_default(&self, enabled: bool) {
        self.shared.want_default.store(enabled, Ordering::Relaxed);
        self.send(Command::SetSystemDefault(enabled));
    }

    /// Replace the app rules; matching streams are moved immediately.
    pub fn set_rules(&self, rules: Vec<AppRule>) {
        self.send(Command::SetRules(rules));
    }

    /// Guard the volume of app streams on our sinks; blocked changes go to
    /// `log`. Sending the same guard again is a no-op.
    pub fn set_volume_guard(&self, guard: VolumeGuard, log: Arc<VolumeEventLog>) {
        self.send(Command::SetVolumeGuard(guard, log));
    }

    /// Route one stream to one of our sinks (`Default` unroutes it).
    pub fn route_node(&self, node: u32, sink: SinkChoice) {
        self.send(Command::RouteNode { node, sink });
    }

    /// Queue a command; a stopped watcher must not look like success in the
    /// log.
    fn send(&self, command: Command) {
        if self.tx.send(command).is_err() {
            log::warn!(
                "the PipeWire graph watcher has stopped; the routing change was not applied"
            );
        }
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
        if self.shared.quit.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.tx.send(command);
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

//! The PipeWire thread: connection, listeners, initial routing and the main
//! loop.

use super::registry::on_global;
use super::snapshot::{RestoreJournalTracker, load_snapshot};
use super::*;

/// Run the loop until the server answers a `sync`; every request sent before
/// this one (proxy binds, property writes) has been answered by then.
fn roundtrip(
    core: &pw::core::Core,
    main_loop: &pw::main_loop::MainLoopRc,
    shared: &Shared,
    disconnected: &std::cell::Cell<bool>,
) -> bool {
    let Ok(pending) = core.sync(0) else {
        return false;
    };
    let done = Rc::new(std::cell::Cell::new(false));
    let _sync_listener = core
        .add_listener_local()
        .done({
            let done = Rc::clone(&done);
            move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.set(true);
                }
            }
        })
        .register();
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !done.get()
        && !disconnected.get()
        && !shared.quit.load(Ordering::Acquire)
        && Instant::now() < deadline
    {
        main_loop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
    }
    done.get() && !disconnected.get()
}

pub(super) fn run_loop(
    shared: Arc<Shared>,
    opts: GraphOptions,
    ready: &mut Option<mpsc::Sender<()>>,
) -> bool {
    pw::init();
    let Ok(main_loop) = pw::main_loop::MainLoopRc::new(None) else {
        return false;
    };
    let Ok(context) = audivane_io_pw::rt_context::new_context(&main_loop) else {
        return false;
    };
    let Ok(core) = context.connect_rc(None) else {
        return false;
    };
    let Ok(registry) = core.get_registry_rc() else {
        return false;
    };
    let disconnected = Rc::new(std::cell::Cell::new(false));

    let graph = Rc::new(RefCell::new(Graph::new(
        Arc::clone(&shared),
        opts,
        core.clone(),
    )));

    // Registry listener: lives until this function returns (the loop thread
    // ends), so it needs no other owner.
    let registry_listener = registry
        .add_listener_local()
        .global({
            let weak = Rc::downgrade(&graph);
            let registry = registry.clone();
            move |global| {
                if let Some(graph) = weak.upgrade() {
                    on_global(&registry, &graph, global);
                }
            }
        })
        .global_remove({
            let weak = Rc::downgrade(&graph);
            move |id| {
                if let Some(graph) = weak.upgrade() {
                    graph.borrow_mut().on_global_remove(id);
                }
            }
        })
        .register();

    let core_listener = core
        .add_listener_local()
        .done({
            let disconnected = Rc::clone(&disconnected);
            let weak = Rc::downgrade(&graph);
            let main_loop = main_loop.downgrade();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE
                    && !disconnected.get()
                    && let Some(graph) = weak.upgrade()
                    && let Ok(mut g) = graph.try_borrow_mut()
                    && g.on_core_sync_done(seq)
                    && let Some(main_loop) = main_loop.upgrade()
                {
                    main_loop.quit();
                }
            }
        })
        .error({
            let disconnected = Rc::clone(&disconnected);
            let shared = Arc::clone(&shared);
            let weak = Rc::downgrade(&graph);
            let main_loop = main_loop.downgrade();
            move |id, seq, res, message| {
                if shared.on_core_error(id) {
                    log::warn!(
                        "PipeWire graph connection lost id:{id} seq:{seq} res:{res}: {message}"
                    );
                    disconnected.set(true);
                    if let Some(graph) = weak.upgrade()
                        && let Ok(mut g) = graph.try_borrow_mut()
                    {
                        g.journal.on_core_error();
                    }
                    if let Some(main_loop) = main_loop.upgrade() {
                        main_loop.quit();
                    }
                } else {
                    // e.g. `EnumFormat` on a node that has no format yet.
                    log::debug!("PipeWire error id:{id} seq:{seq} res:{res}: {message}");
                }
            }
        })
        .register();

    // Two round-trips: the first discovers every global (binding our node and
    // metadata proxies), the second flushes the contents those proxies report
    // on bind. Only then are the session default keys actually known, which
    // the snapshot below depends on.
    if !roundtrip(&core, &main_loop, &shared, &disconnected)
        || !roundtrip(&core, &main_loop, &shared, &disconnected)
    {
        return false;
    }
    let (sender, receiver) = pw::channel::channel();
    {
        let mut connection = shared.connection.lock().unwrap();
        if shared.quit.load(Ordering::Acquire) {
            return false;
        }
        let mut graph = graph.borrow_mut();
        graph.rules = connection.rules.clone();
        graph.system_default = shared.want_default.load(Ordering::Relaxed);
        if let Some((guard, log)) = &connection.guard {
            graph.handle(Command::SetVolumeGuard(*guard, Arc::clone(log)));
        }
        connection.sender = Some(sender);
        shared.connected.store(true, Ordering::Release);
    }

    // Apply the initial routing mode now that the current default is known.
    {
        let mut graph = graph.borrow_mut();
        graph.publish();
        let system_default = graph.system_default;
        if system_default {
            if graph.dsp_sink_present() {
                graph.enter_system_default();
            }
            // Otherwise the supervisor takes the default once the sink
            // appears (`AssertSystemDefault`).
        } else if !graph.rules.is_empty() {
            let rules = graph.rules.clone();
            graph.handle(Command::SetRules(rules));
        }
    }

    let _receiver = receiver.attach(main_loop.loop_(), {
        let main_loop = main_loop.clone();
        let graph = Rc::clone(&graph);
        let disconnected = Rc::clone(&disconnected);
        move |command: Command| match command {
            _ if disconnected.get() => {}
            Command::Quit => {
                if let Ok(mut graph) = graph.try_borrow_mut() {
                    // Restore the previous default on the way out; if a sync was
                    // issued, the loop below waits for `core.done` (bounded) before
                    // tearing down the PipeWire connection.
                    graph.set_system_default(false);
                    graph.journal.begin_quit_wait();
                }
                main_loop.quit();
            }
            Command::QuitAbandon => {
                if let Ok(mut graph) = graph.try_borrow_mut() {
                    graph.journal.on_core_error();
                }
                main_loop.quit();
            }
            other => {
                if let Ok(mut graph) = graph.try_borrow_mut() {
                    graph.handle(other);
                }
            }
        }
    });

    // The volume guard settles new streams and steps guarded rises.
    let guard_timer = main_loop.loop_().add_timer({
        let weak = Rc::downgrade(&graph);
        move |_exp| {
            if let Some(graph) = weak.upgrade()
                && let Ok(mut g) = graph.try_borrow_mut()
            {
                g.handle(Command::GuardTick);
            }
        }
    });
    let _ = guard_timer.update_timer(
        Some(crate::control::volume_guard::SLEW_TICK),
        Some(crate::control::volume_guard::SLEW_TICK),
    );

    if let Some(ready) = ready.take() {
        let _ = ready.send(());
    }
    main_loop.run();
    drop(guard_timer);

    if !disconnected.get() && graph.borrow().journal.is_waiting_for_quit() {
        let quit_timer = main_loop.loop_().add_timer({
            let weak = Rc::downgrade(&graph);
            let main_loop = main_loop.downgrade();
            move |_exp| {
                let should_quit = weak.upgrade().is_some_and(|graph| {
                    graph
                        .try_borrow_mut()
                        .map(|mut g| g.journal.on_quit_timeout())
                        .unwrap_or(true)
                });
                if should_quit && let Some(main_loop) = main_loop.upgrade() {
                    main_loop.quit();
                }
            }
        });
        let _ = quit_timer.update_timer(Some(RESTORE_SYNC_TIMEOUT), None);
        while !disconnected.get() && graph.borrow().journal.is_waiting_for_quit() {
            main_loop.run();
        }
        drop(quit_timer);
    }

    drop(_receiver);
    drop(core_listener);
    drop(registry_listener);
    true
}

impl Graph {
    pub(super) fn new(shared: Arc<Shared>, opts: GraphOptions, core: pw::core::CoreRc) -> Self {
        let pending_recovery = opts
            .restore_path
            .as_deref()
            .and_then(|path| load_snapshot(path).map(|snapshot| (path.to_path_buf(), snapshot)));
        let mut journal = RestoreJournalTracker::default();
        if pending_recovery.is_some() {
            journal.note_snapshot_saved();
        }
        Self {
            rules: Vec::new(),
            system_default: false,
            opts,
            shared: Arc::clone(&shared),
            core: Some(core),
            nodes: HashMap::new(),
            links: BTreeMap::new(),
            clients: HashMap::new(),
            other_sinks: HashMap::new(),
            meta: None,
            meta_listener: None,
            default_sink: None,
            default_sink_raw: None,
            configured_sink: None,
            configured_sink_raw: None,
            defaults_known: false,
            default_metadata_sync: None,
            prev_defaults: None,
            pending_recovery,
            journal,
            rule_routed: HashSet::new(),
            routed: HashSet::new(),
            published: Facts::default(),
            volume_guard: VolumeGuard::default(),
            volume_log: None,
            stream_guards: StreamGuards::default(),
            stream_log: SettledLog::default(),
        }
    }
}

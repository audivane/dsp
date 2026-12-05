//! The PipeWire thread: connection, listeners, initial routing and the main
//! loop.

use super::registry::on_global;
use super::snapshot::{RestoreJournalTracker, load_snapshot};
use super::*;

/// Run the loop until the server answers a `sync`; every request sent before
/// this one (proxy binds, property writes) has been answered by then.
fn roundtrip(core: &pw::core::Core, main_loop: &pw::main_loop::MainLoopRc, shared: &Arc<Shared>) {
    let Ok(pending) = core.sync(0) else { return };
    let done = Rc::new(std::cell::Cell::new(false));
    let sync_listener = core
        .add_listener_local()
        .done({
            let done = Rc::clone(&done);
            let main_loop = main_loop.clone();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.set(true);
                    main_loop.quit();
                }
            }
        })
        .register();
    while !done.get() && !shared.quit.load(Ordering::Relaxed) {
        main_loop.run();
    }
    drop(sync_listener);
}

pub(super) fn run_loop(
    shared: Arc<Shared>,
    opts: GraphOptions,
    receiver: pw::channel::Receiver<Command>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    pw::init();
    let main_loop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(main_loop) => main_loop,
        Err(err) => {
            let _ = ready.send(Err(format!("cannot create main loop: {err}")));
            return;
        }
    };
    let context = match audivane_io_pw::rt_context::new_context(&main_loop) {
        Ok(context) => context,
        Err(err) => {
            let _ = ready.send(Err(format!("cannot create context: {err}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(core) => core,
        Err(err) => {
            let _ = ready.send(Err(format!("cannot connect: {err}")));
            return;
        }
    };
    let registry = match core.get_registry_rc() {
        Ok(registry) => registry,
        Err(err) => {
            let _ = ready.send(Err(format!("cannot get registry: {err}")));
            return;
        }
    };

    let pending_recovery = opts
        .restore_path
        .as_deref()
        .and_then(|path| load_snapshot(path).map(|snapshot| (path.to_path_buf(), snapshot)));
    let mut journal = RestoreJournalTracker::default();
    if pending_recovery.is_some() {
        journal.note_snapshot_saved();
    }
    let graph = Rc::new(RefCell::new(Graph {
        rules: opts.rules.clone(),
        system_default: opts.system_default,
        opts,
        shared: Arc::clone(&shared),
        core: Some(core.clone()),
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
        settle_ticks: 0,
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
    }));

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
            let weak = Rc::downgrade(&graph);
            let main_loop = main_loop.downgrade();
            move |id, seq| {
                if id == pw::core::PW_ID_CORE
                    && let Some(graph) = weak.upgrade()
                    && let Ok(mut g) = graph.try_borrow_mut()
                    && g.journal.on_sync_done(seq)
                    && let Some(main_loop) = main_loop.upgrade()
                {
                    main_loop.quit();
                }
            }
        })
        .error({
            let weak = Rc::downgrade(&graph);
            let main_loop = main_loop.downgrade();
            move |id, seq, res, message| {
                if id == pw::core::PW_ID_CORE {
                    log::error!("PipeWire error id:{id} seq:{seq} res:{res}: {message}");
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
    roundtrip(&core, &main_loop, &shared);
    roundtrip(&core, &main_loop, &shared);

    // Apply the initial routing mode now that the current default is known.
    {
        let mut graph = graph.borrow_mut();
        graph.publish();
        if graph.meta.is_some() {
            graph.defaults_known = true;
        }
        graph.recover_defaults();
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

    if shared.quit.load(Ordering::Relaxed) {
        let _ = ready.send(Ok(()));
        return;
    }

    let _receiver = receiver.attach(main_loop.loop_(), {
        let main_loop = main_loop.clone();
        let graph = Rc::clone(&graph);
        move |command: Command| match command {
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

    let _ = ready.send(Ok(()));
    main_loop.run();
    drop(guard_timer);

    if graph.borrow().journal.is_waiting_for_quit() {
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
        while graph.borrow().journal.is_waiting_for_quit() {
            main_loop.run();
        }
        drop(quit_timer);
    }

    drop(_receiver);
    drop(core_listener);
    drop(registry_listener);
    shared.quit.store(true, Ordering::SeqCst);
}

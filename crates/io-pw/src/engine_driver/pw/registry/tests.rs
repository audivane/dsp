use super::*;

use std::os::unix::net::UnixStream;

fn local_core() -> (pw::context::ContextRc, pw::core::CoreRc, UnixStream) {
    // Create client-side PipeWire objects without a real server or DAC.
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None).unwrap();
    let context = pw::context::ContextRc::new(&main_loop, None).unwrap();
    let (client, peer) = UnixStream::pair().unwrap();
    let core = context.connect_fd_rc(client.into(), None).unwrap();
    (context, core, peer)
}

fn local_tracker(core: &pw::core::CoreRc) -> Rc<RefCell<RegistryTracker>> {
    let dsp = pw::stream::StreamRc::new(
        core.clone(),
        "test dsp",
        pw::properties::PropertiesBox::new(),
    )
    .unwrap();
    let direct = pw::stream::StreamRc::new(
        core.clone(),
        "test direct",
        pw::properties::PropertiesBox::new(),
    )
    .unwrap();
    let config = EngineDriverConfig::default();
    let tracker = Rc::new(RefCell::new(RegistryTracker::new(
        Arc::new(SharedEngineState::new(&config)),
        Arc::new(EventFd::new().unwrap()),
        config.rate_policy,
        48_000,
        config.quantum,
        config.channels,
        dsp,
        direct,
    )));
    RegistryTracker::track_settings(
        &tracker,
        1,
        core.create_object("metadata", &pw::properties::PropertiesBox::new())
            .unwrap(),
    );
    tracker
}

#[test]
fn registered_callbacks_do_not_keep_a_session_tracker_alive() {
    let (context, core, _peer) = local_core();
    let context_weak = context.downgrade();
    let tracker = local_tracker(&core);
    let props = pw::properties::PropertiesBox::new();
    RegistryTracker::track_client(
        &tracker,
        2,
        core.create_object("adapter", &props).unwrap(),
        "test".into(),
        false,
    );
    RegistryTracker::track_link(
        &tracker,
        3,
        core.create_object("link-factory", &props).unwrap(),
    );

    let tracker_weak = Rc::downgrade(&tracker);
    drop(tracker);
    drop(core);
    drop(context);
    assert!(tracker_weak.upgrade().is_none());
    assert!(context_weak.upgrade().is_none());
}

#[test]
fn startup_sync_after_teardown_cannot_publish_clock_policy() {
    let (_context, core, _peer) = local_core();
    let tracker = local_tracker(&core);
    let mut tracker = tracker.borrow_mut();
    let dir = std::env::temp_dir().join(format!("audivane-late-sync-{}", std::process::id()));
    let journal = dir.join("settings-restore.json");
    tracker.meta_tracker = MetadataTracker::with_path(journal.clone());
    tracker.meta_tracker.on_property(
        0,
        Some("clock.force-rate"),
        Some("Spa:String:JSON"),
        Some("0"),
    );
    tracker.meta_tracker.on_property(
        0,
        Some("clock.allowed-rates"),
        Some("Spa:String:JSON"),
        Some("[ 44100 48000 ]"),
    );

    // Release started before the outstanding snapshot's done callback.
    tracker.stop_metadata_writes();
    tracker.restore_metadata();
    let startup_synced = Cell::new(false);
    assert!(!tracker.complete_startup_sync(&startup_synced));

    let published_policy = tracker.meta_tracker.is_dirty() || journal.exists();
    tracker.meta_tracker.remove_restore_file();
    let _ = std::fs::remove_dir(dir);
    assert!(
        !published_policy,
        "the closing session wrote a clock policy"
    );
    assert!(!startup_synced.get());
    assert!(!tracker.settings_ready);
}

#[test]
fn late_settings_snapshot_during_teardown_requests_recovery_fence() {
    let (_context, core, _peer) = local_core();
    let tracker = local_tracker(&core);
    let mut tracker = tracker.borrow_mut();
    let dir = std::env::temp_dir().join(format!("audivane-late-recovery-{}", std::process::id()));
    let journal = dir.join("settings-restore.json");
    let mut previous = MetadataTracker::with_path(journal.clone());
    let originals = [
        ("clock.allowed-rates", "[ 44100 48000 ]"),
        ("clock.force-rate", "0"),
    ];
    let installed = [
        ("clock.allowed-rates", "[ 96000 ]"),
        ("clock.force-rate", "96000"),
    ];
    for (key, value) in originals {
        previous.on_property(0, Some(key), Some("Spa:String:JSON"), Some(value));
    }
    assert!(previous.complete_initial_sync_and_recover().is_empty());
    let saved = previous
        .plan_writes(&installed.map(|(key, value)| (key, "Spa:String:JSON", value)))
        .unwrap();
    assert_eq!(saved.len(), 2);
    let restore_file = std::fs::read(&journal).unwrap();

    tracker.meta_tracker = MetadataTracker::with_path(journal.clone());
    tracker.stop_metadata_writes();
    tracker.restore_metadata();
    for (key, value) in installed {
        tracker
            .meta_tracker
            .on_property(0, Some(key), Some("Spa:String:JSON"), Some(value));
    }
    let startup_synced = Cell::new(false);
    let needs_fence = tracker.complete_startup_sync(&startup_synced);
    let current_restore_file = std::fs::read(&journal).unwrap();
    tracker.meta_tracker.remove_restore_file();
    std::fs::remove_dir(dir).unwrap();

    assert!(needs_fence, "late clock recovery must be sent and fenced");
    assert_eq!(current_restore_file, restore_file);
    assert!(!tracker.meta_tracker.is_dirty());
    assert!(!startup_synced.get());
}

#[test]
fn request_tracks_rate_moves_and_config_edits() {
    let now = Instant::now();
    let format_rate = Cell::new(None);
    let mut request = LatencyRequest::new(1024, 48_000, now);
    assert_eq!(node_latency(request.frames, request.rate), "1024/48000");
    assert_eq!(request.update(1024, 48_000), None);

    request.predict(now);
    assert_eq!(request.update(1024, 44_100).as_deref(), Some("1024/44100"));
    assert_eq!(
        request.reconcile(now, true, Some(48_000), &format_rate),
        44_100
    );
    assert_eq!(
        request.reconcile(now, true, Some(44_100), &format_rate),
        44_100
    );
    assert_eq!(request.update(128, 44_100).as_deref(), Some("128/44100"));
    assert_eq!(request.update(128, 44_100), None);

    request.predict(now);
    assert_eq!(request.update(128, 48_000).as_deref(), Some("128/48000"));
    assert_eq!(
        request.reconcile(now, true, Some(44_100), &format_rate),
        48_000
    );
    let actual = request.reconcile(now + FLAP_GRACE, true, Some(44_100), &format_rate);
    assert_eq!(request.update(128, actual).as_deref(), Some("128/44100"));
    assert_eq!(request.update(128, actual), None);
    let actual = request.reconcile(now + FLAP_GRACE, true, Some(48_000), &format_rate);
    assert_eq!(request.update(128, actual).as_deref(), Some("128/48000"));
}

#[test]
fn idle_format_update_is_not_discarded_by_a_cached_clock_sample() {
    let now = Instant::now();
    let mut request = LatencyRequest::new(1024, 48_000, now);
    let format = Cell::new(Some(48_000));
    let cached = Some(48_000);
    assert_eq!(request.reconcile(now, true, cached, &format), 48_000);
    assert_eq!(format.get(), None);

    // A last RT iteration can still leave a sample when playback pauses.
    format.set(Some(44_100));
    let actual = request.reconcile(now, false, cached, &format);
    assert_eq!(request.update(1024, actual).as_deref(), Some("1024/44100"));
    assert_eq!(request.reconcile(now, false, cached, &format), 44_100);
    assert_eq!(format.get(), Some(44_100));

    assert_eq!(request.reconcile(now, true, Some(44_100), &format), 44_100);
    assert_eq!(format.get(), None);
}

//! Tests for the graph modules.

use super::snapshot::*;
use super::stream_volume::*;
use super::*;

#[cfg(test)]
mod stream_volume_tests {
    use super::*;
    use audivane_protocol::ipc::StreamVolumeLimit;

    /// The guard never writes a channel volume above 1.0: a level that
    /// would need more (an app master turned far down) stays lower, with
    /// the balance kept.
    #[test]
    fn guard_writes_never_exceed_unity_per_channel() {
        let ch = guarded_channels(&[0.1, 0.05], Some(0.1), -10.0);
        assert!(ch.iter().all(|&v| v <= 1.0), "{ch:?}");
        assert!((ch[0] - 1.0).abs() < 1e-6);
        assert!((ch[1] / ch[0] - 0.5).abs() < 1e-6);
        let flat = guarded_channels(&[0.0, 0.0], Some(0.01), 0.0);
        assert!(flat.iter().all(|&v| v <= 1.0), "{flat:?}");
        // Within unity the decided level is met exactly.
        let ok = guarded_channels(&[0.5, 0.25], Some(2.0), -12.0);
        assert!((played_db(&ok, Some(2.0)).unwrap() + 12.0).abs() < 1e-4);
    }

    fn vg(mode: GuardMode, stream_max_db: Option<f64>) -> VolumeGuard {
        VolumeGuard {
            mode,
            stream_max_db,
            ..VolumeGuard::default()
        }
    }

    /// The stream cap holds in every guard mode, and is reported.
    #[test]
    fn stream_volume_is_capped_by_stream_max_in_every_mode() {
        for mode in [GuardMode::Off, GuardMode::Lock, GuardMode::Limit] {
            let g = vg(mode, Some(-12.0));
            let plan =
                plan_stream_volume(&g, 7, Some(&[0.1, 0.1]), Some(1.0), false, Some(-2.0), None)
                    .unwrap();
            assert_eq!(plan.reply.volume_db, -12.0, "{mode:?}");
            assert_eq!(plan.reply.max_db, -12.0);
            assert_eq!(plan.reply.limited_by, Some(StreamVolumeLimit::StreamMax));
            assert_eq!(plan.capped_from, Some(-2.0));
            // Below the cap: as asked.
            let plan = plan_stream_volume(
                &g,
                7,
                Some(&[0.1, 0.1]),
                Some(1.0),
                false,
                Some(-20.0),
                None,
            )
            .unwrap();
            assert_eq!(plan.reply.volume_db, -20.0);
            assert_eq!(plan.reply.limited_by, None);
        }
    }

    /// A request the caller gave up on is never run, and one the watcher
    /// took is never reported as given up.
    #[test]
    fn a_timed_out_request_never_applies_later() {
        let late = Ticket::default();
        assert!(late.abandon());
        assert!(!late.claim(), "the watcher drops it");
        let taken = Ticket::default();
        assert!(taken.claim());
        assert!(!taken.abandon(), "the caller waits for the answer");
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn default_snapshot_file_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "avdsp-default-snapshot-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("default-sink-restore.json");
        let snapshot = DefaultSnapshot {
            written: vec!["audivane_dsp".into()],
            effective: Some(r#"{"name":"alsa_output.hdmi"}"#.into()),
            configured: None,
        };
        save_snapshot(&path, &snapshot).unwrap();
        assert!(path.is_file());
        assert_eq!(load_snapshot(&path), Some(snapshot.clone()));
        // The temp file never lingers.
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["default-sink-restore.json".to_string()]);
        // Unreadable content is ignored rather than panicking.
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(load_snapshot(&path), None);
        remove_snapshot(&path);
        assert!(!path.exists());
        remove_snapshot(&path); // idempotent
        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_restore_path(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "avdsp-journal-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("default-sink-restore.json");
        (dir, path)
    }

    #[test]
    fn restore_journal_waits_for_sync_then_removes_file() {
        let (dir, path) = temp_restore_path("sync");
        let snapshot = DefaultSnapshot {
            written: vec!["audivane_dsp".into()],
            effective: Some(r#"{"name":"alsa_output.hdmi"}"#.into()),
            configured: None,
        };
        save_snapshot(&path, &snapshot).unwrap();

        let mut tracker = RestoreJournalTracker::<u32>::default();
        tracker.note_snapshot_saved();
        tracker.finish_restore(Some(&path), true, || Ok(42));
        // The file is still there right after the restore metadata is written.
        assert!(path.is_file());
        // Quit must wait for the pending sync seq.
        assert!(tracker.begin_quit_wait());
        // Unrelated sync completion must neither delete the file nor exit the quit wait.
        assert!(!tracker.on_sync_done(41));
        assert!(path.is_file());
        // Matching sync completion deletes the file and ends the quit wait.
        assert!(tracker.on_sync_done(42));
        assert!(!path.exists());
        assert!(!tracker.begin_quit_wait());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_journal_preserved_on_sync_error_disconnect_and_quit_timeout() {
        // 1) core.sync failure preserves journal and does not stall Quit.
        let (dir1, path1) = temp_restore_path("err");
        save_snapshot(&path1, &DefaultSnapshot::default()).unwrap();
        let mut t1 = RestoreJournalTracker::<u32>::default();
        t1.note_snapshot_saved();
        t1.finish_restore(Some(&path1), true, || Err(()));
        assert!(path1.is_file());
        assert!(!t1.begin_quit_wait());
        let _ = fs::remove_dir_all(&dir1);

        // 2) Core error / disconnect preserves journal even if an ack races in later.
        let (dir2, path2) = temp_restore_path("disc");
        save_snapshot(&path2, &DefaultSnapshot::default()).unwrap();
        let mut t2 = RestoreJournalTracker::<u32>::default();
        t2.note_snapshot_saved();
        t2.finish_restore(Some(&path2), true, || Ok(7));
        t2.on_core_error();
        assert!(!t2.begin_quit_wait());
        assert!(!t2.on_sync_done(7));
        assert!(path2.is_file());
        let _ = fs::remove_dir_all(&dir2);

        // 3) Quit timeout preserves un-acked journal.
        let (dir3, path3) = temp_restore_path("timeout");
        save_snapshot(&path3, &DefaultSnapshot::default()).unwrap();
        let mut t3 = RestoreJournalTracker::<u32>::default();
        t3.note_snapshot_saved();
        t3.finish_restore(Some(&path3), true, || Ok(9));
        assert!(t3.begin_quit_wait());
        assert!(t3.on_quit_timeout());
        assert!(path3.is_file());
        // Second timeout firing is a no-op.
        assert!(!t3.on_quit_timeout());
        let _ = fs::remove_dir_all(&dir3);
    }
}

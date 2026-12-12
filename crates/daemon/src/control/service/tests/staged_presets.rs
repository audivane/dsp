use super::*;
use crate::api::{RatePlan, StagedChainEdit};
use audivane_protocol::EqProfile;
use audivane_protocol::ipc::{AbB, AbHeadroom, DeviceIdentity};
use std::sync::mpsc;
use std::time::Duration;

use Completion::*;

enum Completion {
    Publish,
    Decline,
    Refuse,
}

pub(super) struct Gate {
    ready: mpsc::Sender<()>,
    resume: mpsc::Receiver<Completion>,
}

impl Gate {
    pub(super) fn stage(self, engine: &MockEngine) -> Box<dyn StagedChainEdit + '_> {
        Box::new(Build { engine, gate: self })
    }
}

struct Build<'a> {
    engine: &'a MockEngine,
    gate: Gate,
}

impl StagedChainEdit for Build<'_> {
    fn build(&mut self, _: &RatePlan) -> Result<bool, EngineError> {
        self.gate.ready.send(()).unwrap();
        match self
            .gate
            .resume
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
        {
            Publish => Ok(true),
            Decline => Ok(false),
            Refuse => Err(EngineError::new(RpcError::INVALID_PARAMS, "refused build")),
        }
    }

    fn commit(&mut self, cfg: &EngineConfig, _: &RatePlan) -> Result<(), EngineError> {
        self.engine.apply(cfg)
    }
}

fn paused(
    svc: &Service,
    engine: &MockEngine,
    call: Call,
    built: Completion,
    during: impl FnOnce(),
) -> Result<Dispatch, RpcError> {
    let (ready, started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *engine.build_gate.lock().unwrap() = Some(Gate { ready, resume });
    std::thread::scope(|scope| {
        let task = scope.spawn(move || svc.dispatch(call));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        during();
        release.send(built).unwrap();
        task.join().unwrap()
    })
}

fn with_presets(test: impl FnOnce(&Service, &MockEngine)) {
    let dir = std::env::temp_dir().join(format!("avdsp-staged-{}", new_instance_id()));
    let store = Arc::new(ConfigStore::new(dir.join("config.json")));
    let (svc, engine) = service_with_store(Some(store.clone()));
    *engine.graph_rate.lock().unwrap() = Some(48_000);
    test(&svc, &engine);
    svc.flush_persist().unwrap();
    assert_eq!(store.load().config, svc.config());
    svc.stop_persist();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn load_and_blank_keep_live_controls_and_only_clear_covered_names() {
    with_presets(|svc, engine| {
        let eq = Some(PresetPart::Eq);
        let output = Some(PresetPart::Output);
        svc.set_ab(Some(AbConfig {
            level: LevelMatch::Off,
            ..AbConfig::chain(svc.config().chain)
        }))
        .unwrap();
        svc.save_preset("Output", false, output, None).unwrap();
        svc.save_preset("Local", false, eq, None).unwrap();
        let mut mix = Preset::new("Mix", svc.config().chain);
        mix.parts = Some(vec![PresetPart::Eq]);
        mix.chain.eq = Some(EqProfile {
            preamp_db: -6.0,
            ..Default::default()
        });
        svc.preset_store().unwrap().save(&mix).unwrap();

        let load = Call::LoadPreset {
            name: "Mix".into(),
            part: None,
        };
        paused(svc, engine, load, Publish, || {
            svc.set_volume(Some(-30.0), Some(-4.0), Some(true), None)
                .unwrap();
            svc.ab_select(AbSide::B, 0.0).unwrap();
            let status = svc.status();
            assert!(status.preset.is_none());
            assert_eq!(status.part_presets.len(), 2);
        })
        .unwrap();
        let cfg = svc.config();
        assert_eq!(cfg.chain.eq, mix.chain.eq);
        assert_eq!(cfg.volume.volume_db, -30.0);
        assert_eq!(cfg.volume.balance_db, -4.0);
        assert!(cfg.volume.muted);
        assert_eq!(*engine.config.lock().unwrap(), cfg);
        assert_eq!(svc.ab_status().current, Some(AbSide::B));
        assert!(!svc.status().preset.unwrap().modified);
        assert!(!cfg.active_part_presets.contains_key(&PresetPart::Eq));
        assert!(svc.lock_presets().get(eq).is_none());
        assert_eq!(svc.lock_presets().get(output).unwrap().name, "Output");

        // A declined build must take the same cache update through full apply.
        let local = Call::LoadPreset {
            name: "Local".into(),
            part: eq,
        };
        paused(svc, engine, local, Decline, || {
            svc.set_volume(None, Some(2.0), None, None).unwrap();
        })
        .unwrap();
        assert_eq!(svc.config().volume.balance_db, 2.0);
        assert_eq!(svc.lock_presets().get(eq).unwrap().name, "Local");
        let blank = Call::BlankPreset {
            part: PresetPart::Eq,
        };
        paused(svc, engine, blank, Publish, || {
            assert!(svc.lock_presets().get(eq).is_some());
        })
        .unwrap();
        assert_eq!(svc.config().chain.eq, Some(EqProfile::default()));
        assert!(
            !svc.config()
                .active_part_presets
                .contains_key(&PresetPart::Eq)
        );
        assert!(svc.lock_presets().get(eq).is_none());
        let status = svc.status();
        assert!(status.preset.unwrap().modified);
        assert_eq!(status.part_presets.len(), 1);
        assert_eq!(status.part_presets[0].name, "Output");
    });
}

#[test]
fn same_name_overwrite_stales_both_publication_and_full_fallback() {
    with_presets(|svc, engine| {
        let part = Some(PresetPart::Eq);
        svc.save_preset("Local", false, part, None).unwrap();
        for (built, preamp_db) in [(Publish, -3.0), (Decline, -6.0)] {
            svc.dispatch(Call::SetEq(Some(EqProfile {
                preamp_db,
                ..Default::default()
            })))
            .unwrap();
            let before = svc.config();
            let revision = svc.structural_revision.load(Ordering::Relaxed);
            let applies = engine.applies.load(Ordering::Relaxed);
            let load = Call::LoadPreset {
                name: "Local".into(),
                part,
            };
            let err = paused(svc, engine, load, built, || {
                svc.save_preset("Local", true, part, None).unwrap();
                assert_eq!(svc.structural_revision.load(Ordering::Relaxed), revision);
            })
            .unwrap_err();
            assert_eq!(err.code, RpcError::STALE_REVISION);
            assert_eq!(engine.applies.load(Ordering::Relaxed), applies);
            assert_eq!(svc.config(), before);
            assert!(!svc.status().part_presets[0].modified);
        }
    });
}

#[test]
fn failed_config_write_keeps_the_accepted_blank_and_cache_in_sync() {
    let dir = std::env::temp_dir().join(format!("avdsp-staged-{}", new_instance_id()));
    // Preset files remain writable, but config.json cannot be replaced.
    let path = dir.join("config.json");
    std::fs::create_dir_all(&path).unwrap();
    let (svc, engine) = service_with_store(Some(Arc::new(ConfigStore::new(path))));
    let part = PresetPart::Eq;
    svc.save_preset("Local", false, Some(part), None).unwrap();
    paused(&svc, &engine, Call::BlankPreset { part }, Publish, || {}).unwrap();
    assert!(svc.flush_persist().is_err());
    assert!(svc.persist_error().is_some());
    assert!(!svc.config().active_part_presets.contains_key(&part));
    assert!(svc.lock_presets().get(Some(part)).is_none());
    svc.stop_persist();
    std::fs::remove_dir_all(dir).unwrap();
}

fn comparison(svc: &Service) -> AbConfig {
    AbConfig {
        level: LevelMatch::Off,
        ..AbConfig::chain(svc.config().chain)
    }
}

#[test]
fn set_ab_keeps_live_controls_and_only_ends_blind_on_acceptance() {
    with_presets(|svc, engine| {
        let mut ab = comparison(svc);
        paused(svc, engine, Call::SetAb(Some(ab.clone())), Publish, || {
            assert!(svc.config().ab.is_none());
        })
        .unwrap();
        assert_eq!(svc.ab_status().current, Some(AbSide::A));

        svc.set_ab_blind(true).unwrap();
        ab.headroom = AbHeadroom::Fixed { db: 3.0 };
        let change = Call::SetAb(Some(ab.clone()));
        let before = svc.config();
        let err = paused(svc, engine, change.clone(), Refuse, || {
            assert!(svc.ab_status().blind);
        })
        .unwrap_err();
        assert_eq!(err.code, RpcError::INVALID_PARAMS);
        assert!(svc.ab_status().blind);
        assert_eq!(svc.config(), before);

        let reply = paused(svc, engine, change, Publish, || {
            svc.set_volume(Some(-24.0), Some(-2.0), Some(true), None)
                .unwrap();
            assert_eq!(svc.ab_select(AbSide::B, 0.0).unwrap().current, None);
            assert_eq!(svc.config().ab, before.ab);
        })
        .unwrap();
        let Dispatch::Value(value) = reply else {
            panic!("missing status")
        };
        assert_eq!(value["blind"], false);
        assert_eq!(value["current"], "b");
        let cfg = svc.config();
        assert_eq!(cfg.ab, Some(ab));
        assert_eq!(
            (
                cfg.volume.volume_db,
                cfg.volume.balance_db,
                cfg.volume.muted
            ),
            (-24.0, -2.0, true)
        );
        assert_eq!(*engine.config.lock().unwrap(), cfg);

        paused(svc, engine, Call::SetAb(None), Publish, || {
            assert_eq!(svc.ab_status().current, Some(AbSide::B));
        })
        .unwrap();
        assert_eq!(svc.ab_status().current, Some(AbSide::A));
    });
}

#[test]
fn whole_filters_refresh_presets_and_keep_identity_levels_and_blind_mask() {
    for completion in [Publish, Decline] {
        with_presets(|svc, engine| {
            svc.set_ab(Some(comparison(svc))).unwrap();
            let mut preset = Preset::new("Quiet", svc.config().chain);
            preset.chain.eq = Some(EqProfile {
                preamp_db: -6.0,
                ..Default::default()
            });
            svc.preset_store().unwrap().save(&preset).unwrap();
            let mut next = svc.config();
            next.chain = preset.chain.clone();
            next.active_preset = Some(preset.name.clone());
            next.device_identity = Some(DeviceIdentity {
                card: "USB".into(),
                usb_id: "0000:0000".into(),
                serial: None,
                port: None,
            });
            next.volume.volume_db = 10.0;
            paused(svc, engine, Call::SetConfig(next), completion, || {
                svc.set_volume(Some(-35.0), Some(3.0), Some(true), None)
                    .unwrap();
                svc.ab_select(AbSide::B, 0.0).unwrap();
                svc.set_ab_blind(true).unwrap();
                assert!(svc.config().chain.eq.is_none());
                assert!(svc.status().preset.is_none());
            })
            .unwrap();
            let cfg = svc.config();
            assert_eq!(cfg.chain, preset.chain);
            assert!(cfg.device_identity.is_none());
            assert_eq!(
                (
                    cfg.volume.volume_db,
                    cfg.volume.balance_db,
                    cfg.volume.muted
                ),
                (-35.0, 3.0, true)
            );
            assert_eq!(*engine.config.lock().unwrap(), cfg);
            assert!(!svc.status().preset.unwrap().modified);
            assert!(svc.ab_status().blind);
            assert_eq!(svc.set_ab_blind(false).unwrap().current, Some(AbSide::B));
        });
    }
}

#[test]
fn invalid_or_stale_replacements_leave_the_measurement_on_its_pair() {
    with_presets(|svc, engine| {
        svc.set_ab(Some(comparison(svc))).unwrap();
        svc.ab_measure(None, false, false).unwrap();
        let epoch = engine.measure.lock().unwrap().0;
        assert_ne!(epoch, 0);
        let mut next = svc.config();
        next.ab = Some(AbConfig::new(AbB::Patch(
            serde_json::json!({"limiter": {}}),
        )));
        for call in [Call::SetAb(next.ab.clone()), Call::SetConfig(next)] {
            assert_eq!(
                svc.dispatch(call).unwrap_err().code,
                RpcError::INVALID_PARAMS
            );
        }
        let mut next = svc.config();
        next.chain.eq = Some(EqProfile::default());
        let error = paused(svc, engine, Call::SetConfig(next.clone()), Refuse, || {}).unwrap_err();
        assert_eq!(error.code, RpcError::INVALID_PARAMS);
        assert_eq!(engine.measure.lock().unwrap().0, epoch);

        // A fixed offset stays live even with the build slot occupied.
        for (completion, offset_db) in [(Publish, -2.0), (Decline, -4.0)] {
            let error = paused(
                svc,
                engine,
                Call::SetConfig(next.clone()),
                completion,
                || {
                    let mut ab = svc.config().ab.unwrap();
                    ab.level = LevelMatch::Manual { offset_db };
                    svc.set_ab(Some(ab)).unwrap();
                },
            )
            .unwrap_err();
            assert_eq!(error.code, RpcError::STALE_REVISION);
            assert!(svc.config().chain.eq.is_none());
            assert_eq!(engine.measure.lock().unwrap().0, epoch);
        }
        paused(svc, engine, Call::SetConfig(next), Publish, || {
            assert_eq!(engine.measure.lock().unwrap().0, epoch);
        })
        .unwrap();
        assert_eq!(engine.measure.lock().unwrap().0, 0);
        assert!(svc.ab_status().measure_error.is_some());
    });
}

#[test]
fn mixed_config_supersedes_paused_ab_and_shutdown_drains_an_accepted_build() {
    with_presets(|svc, engine| {
        let edit = Call::SetAb(Some(comparison(svc)));
        let mut mixed = svc.config();
        mixed.chain.eq = Some(EqProfile::default());
        mixed.quantum = 512;
        let error = paused(svc, engine, edit.clone(), Publish, || {
            svc.dispatch(Call::SetConfig(mixed.clone())).unwrap();
        })
        .unwrap_err();
        assert_eq!(error.code, RpcError::STALE_REVISION);
        assert_eq!(svc.config(), mixed);
        assert_eq!(*engine.config.lock().unwrap(), mixed);

        paused(svc, engine, edit, Publish, || {
            svc.begin_shutdown();
            assert_eq!(
                svc.dispatch(Call::GetConfig).unwrap_err().code,
                RpcError::BAD_STATE
            );
        })
        .unwrap();
        svc.drain_dispatches();
        assert!(svc.config().ab.is_some());
    });
}

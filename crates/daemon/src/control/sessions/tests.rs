//! The session watcher over a fake Windows: facts, system and per-app
//! routing with their restore journals, stream volumes and the guard.

use super::backend::*;
use super::journal::{AppJournal, DefaultSnapshot};
use super::state::{binary_name, rule_matches};
use super::watcher::{SessionOptions, SessionWatcher};
use crate::control::volume_guard::VolumeEventLog;
use audivane_protocol::ipc::{AppRule, GuardMode, RpcError, SinkChoice, VolumeGuard};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DAC: &str = "{0.0.0.00000000}.{dac}";
const SPK: &str = "{0.0.0.00000000}.{speakers}";
const DSP: &str = "{0.0.0.00000000}.{dsp}";
const DIRECT: &str = "{0.0.0.00000000}.{direct}";

/// The fake system: what the backend reads and what it was asked to do.
#[derive(Default)]
struct World {
    endpoints: Vec<EndpointInfo>,
    sessions: Vec<SessionInfo>,
    defaults: Defaults,
    /// Persisted app endpoints by pid and role (Windows uses the executable).
    app_endpoints: HashMap<(u32, Role), Option<String>>,
    app_write_error: Option<(Role, bool)>,
    app_routing: Option<String>,
    default_routing: Option<String>,
    set_defaults: Vec<(Role, String)>,
    set_apps: Vec<(u32, Role, Option<String>)>,
    shared_writes: Vec<(String, u32)>,
    shared_write_failure: Option<String>,
    set_volumes: Vec<(String, Option<f32>, Option<bool>)>,
    wake: Option<Wake>,
}

impl World {
    fn app_endpoint(&self, pid: u32, role: Role) -> Option<&str> {
        self.app_endpoints
            .get(&(pid, role))
            .and_then(Option::as_deref)
    }
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn with<R>(&self, f: impl FnOnce(&mut World) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }

    /// A change Windows would notify.
    fn notify(&self) {
        let wake = self.with(|w| w.wake.clone());
        wake.expect("started").wake();
    }
}

impl SessionBackend for Fake {
    fn endpoints(&mut self) -> Vec<EndpointInfo> {
        self.with(|w| w.endpoints.clone())
    }
    fn set_shared_format(&mut self, id: &str, rate: u32) -> Result<MixFormat, String> {
        self.with(|w| {
            w.shared_writes.push((id.to_owned(), rate));
            if w.shared_write_failure.as_deref() == Some(id) {
                return Err("format rejected".into());
            }
            let ep = w.endpoints.iter_mut().find(|ep| ep.id == id).unwrap();
            ep.rate = Some(rate);
            ep.channels = Some(2);
            ep.format = Some("F32LE".into());
            Ok(MixFormat::from(&*ep))
        })
    }

    fn sessions(&mut self) -> Vec<SessionInfo> {
        self.with(|w| w.sessions.clone())
    }
    fn defaults(&mut self) -> Defaults {
        self.with(|w| w.defaults.clone())
    }
    fn default_routing(&self) -> Result<(), String> {
        self.with(|w| w.default_routing.clone().map_or(Ok(()), Err))
    }
    fn set_default(&mut self, role: Role, endpoint: &str) -> Result<(), String> {
        self.with(|w| {
            w.defaults.set(role, Some(endpoint.to_string()));
            w.set_defaults.push((role, endpoint.to_string()));
        });
        Ok(())
    }
    fn app_routing(&self) -> Result<(), String> {
        self.with(|w| w.app_routing.clone().map_or(Ok(()), Err))
    }
    fn app_endpoint(&mut self, pid: u32, role: Role) -> Result<Option<String>, String> {
        Ok(self.with(|w| w.app_endpoint(pid, role).map(str::to_owned)))
    }
    fn set_app_endpoint(
        &mut self,
        pid: u32,
        role: Role,
        endpoint: Option<&str>,
    ) -> Result<(), String> {
        self.with(|w| {
            let fail = w
                .app_write_error
                .filter(|(failed_role, _)| *failed_role == role);
            if fail.is_none_or(|(_, applied)| applied) {
                w.app_endpoints
                    .insert((pid, role), endpoint.map(str::to_string));
                w.set_apps.push((pid, role, endpoint.map(str::to_string)));
            }
            fail.map_or(Ok(()), |_| Err("setter failed".into()))
        })
    }
    fn set_session_volume(
        &mut self,
        key: &str,
        level: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String> {
        self.with(|w| {
            for s in w.sessions.iter_mut().filter(|s| s.key == key) {
                if let Some(l) = level {
                    s.volume = Some(l);
                }
                if let Some(m) = muted {
                    s.muted = m;
                }
            }
            w.set_volumes.push((key.to_string(), level, muted));
        });
        Ok(())
    }
}

fn endpoint(id: &str, name: &str) -> EndpointInfo {
    EndpointInfo {
        audivane: None,
        id: id.into(),
        name: name.into(),
        volume: Some(1.0),
        muted: false,
        channels: Some(2),
        rate: Some(48_000),
        format: Some("F32LE".into()),
    }
}

fn session(key: &str, endpoint: &str, pid: u32, exe: &str, active: bool) -> SessionInfo {
    SessionInfo {
        key: key.into(),
        endpoint: endpoint.into(),
        pid,
        exe: Some(exe.into()),
        app_id: None,
        package_family: None,
        display_name: None,
        active,
        volume: Some(1.0),
        muted: false,
        system: false,
    }
}

fn world() -> Fake {
    let fake = Fake::default();
    fake.with(|w| {
        w.endpoints = vec![
            endpoint(DAC, "Speakers (USB DAC)"),
            endpoint(SPK, "Speakers (Onboard)"),
            endpoint(DSP, "Speakers (Audivane DSP)"),
            endpoint(DIRECT, "Speakers (Audivane Direct)"),
        ];
        w.defaults = Defaults {
            console: Some(SPK.into()),
            multimedia: Some(SPK.into()),
        };
    });
    fake
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "avdsp-sessions-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn defaults(&self) -> PathBuf {
        self.0.join("default-endpoint-restore.json")
    }
    fn apps(&self) -> PathBuf {
        self.0.join("app-routes-restore.json")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts(dir: &Dir, system: bool, rules: Vec<AppRule>) -> SessionOptions {
    SessionOptions {
        dsp: EndpointMatch::parse("Audivane DSP"),
        direct: EndpointMatch::parse("Audivane Direct"),
        rules,
        system_default: system,
        restore_path: Some(dir.defaults()),
        apps_path: Some(dir.apps()),
        shared_rate: None,
        shared_format_path: None,
        resync: Duration::from_secs(60),
    }
}

fn start(fake: &Fake, opts: SessionOptions) -> Arc<SessionWatcher> {
    let backend = fake.clone();
    SessionWatcher::spawn_with(opts, move |wake| {
        backend.with(|w| w.wake = Some(wake));
        Ok(backend)
    })
    .unwrap()
}

/// Wait until `check` holds (the watcher thread acts asynchronously).
fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for: {what}");
}

/// Commands are handled in order: a round trip through the thread (a
/// volume request) means everything sent before it was handled.
fn settle(watcher: &SessionWatcher) {
    let _ = watcher.set_stream_volume(u32::MAX, None, None);
}

fn rule(app: &str, sink: SinkChoice) -> AppRule {
    AppRule {
        app: app.into(),
        sink,
    }
}

#[test]
fn names_and_rules_match_with_or_without_exe() {
    assert_eq!(
        binary_name(r"C:\Program Files\Spotify\Spotify.exe").as_deref(),
        Some("Spotify")
    );
    assert_eq!(binary_name("player.EXE").as_deref(), Some("player"));
    assert!(rule_matches("spotify", [None, Some("Spotify")]));
    assert!(rule_matches("Spotify.exe", [None, Some("Spotify")]));
    assert!(rule_matches("My Player", [Some("my player"), None]));
    assert!(!rule_matches("", [Some(""), None]));
    assert!(!rule_matches("spot", [None, Some("Spotify")]));
}

#[test]
fn endpoints_match_by_id_or_name() {
    let dsp = endpoint(DSP, "Speakers (Audivane DSP)");
    assert!(EndpointMatch::parse("audivane dsp").matches(&dsp));
    assert!(EndpointMatch::parse(DSP).matches(&dsp));
    assert!(!EndpointMatch::parse("{0.0.0.00000000}.{other}").matches(&dsp));
    assert!(!EndpointMatch::parse("").matches(&dsp));
}

#[test]
fn facts_group_sessions_by_process_and_show_where_they_play() {
    let fake = world();
    fake.with(|w| {
        w.sessions = vec![
            // A player on the DSP endpoint, with an old idle session on the
            // speakers: it shows once, on DSP.
            session("a1", SPK, 10, r"C:\Apps\Player.exe", false),
            session("a2", DSP, 10, r"C:\Apps\Player.exe", true),
            // A browser on the speakers.
            SessionInfo {
                display_name: Some("Web Browser".into()),
                ..session("b1", SPK, 20, r"C:\Apps\browser.exe", true)
            },
            // System sounds never show.
            SessionInfo {
                system: true,
                ..session("sys", DSP, 0, "", true)
            },
        ];
    });
    let dir = Dir::new("facts");
    let watcher = start(&fake, opts(&dir, false, Vec::new()));
    let facts = watcher.facts();
    assert_eq!(facts.sinks.len(), 2);
    let dsp = facts.sink(SinkChoice::Dsp).unwrap();
    assert_eq!(dsp.name, "Speakers (Audivane DSP)");
    assert_eq!(facts.streams.len(), 2, "{:?}", facts.streams);
    let player = facts.streams.iter().find(|s| s.pid == Some(10)).unwrap();
    assert_eq!(player.sink, Some(SinkChoice::Dsp));
    assert_eq!(player.binary.as_deref(), Some("Player"));
    assert_eq!(player.app_name.as_deref(), Some("Player"));
    assert_eq!(player.rate, Some(48_000));
    assert!(player.running);
    let browser = facts.streams.iter().find(|s| s.pid == Some(20)).unwrap();
    assert_eq!(browser.sink, None);
    assert_eq!(browser.app_name.as_deref(), Some("Web Browser"));
    assert_eq!(facts.streams_on(SinkChoice::Dsp).len(), 1);
    // Not in system mode: the default is someone else's.
    assert_eq!(facts.normal_output.as_deref(), Some("Speakers (Onboard)"));

    // The browser moves to Direct: notified, the facts follow, same node.
    let node = browser.node;
    fake.with(|w| {
        w.sessions
            .push(session("b2", DIRECT, 20, r"C:\Apps\browser.exe", true))
    });
    fake.with(|w| {
        w.sessions
            .iter_mut()
            .find(|s| s.key == "b1")
            .unwrap()
            .active = false
    });
    fake.notify();
    eventually("the browser on Direct", || {
        watcher
            .facts()
            .streams
            .iter()
            .any(|s| s.node == node && s.sink == Some(SinkChoice::Direct))
    });
    // The player exits: its stream goes.
    fake.with(|w| w.sessions.retain(|s| s.pid != 10));
    fake.notify();
    eventually("the player gone", || {
        watcher.facts().streams.iter().all(|s| s.pid != Some(10))
    });
}

#[test]
fn system_mode_takes_the_default_and_gives_it_back() {
    let fake = world();
    let dir = Dir::new("system");
    let watcher = start(&fake, opts(&dir, true, Vec::new()));
    let defaults = fake.with(|w| w.defaults.clone());
    assert_eq!(defaults.console.as_deref(), Some(DSP));
    assert_eq!(defaults.multimedia.as_deref(), Some(DSP));
    let saved: DefaultSnapshot =
        serde_json::from_str(&std::fs::read_to_string(dir.defaults()).unwrap()).unwrap();
    assert_eq!(saved.console.as_deref(), Some(SPK));
    assert_eq!(saved.written, vec![DSP.to_string()]);
    assert_eq!(watcher.facts().normal_output, None);

    // Something else takes the default: it is taken back.
    fake.with(|w| w.defaults.console = Some(DAC.into()));
    fake.notify();
    eventually("the default retaken", || {
        fake.with(|w| w.defaults.console.as_deref() == Some(DSP))
    });

    // Leaving system mode gives the speakers back and removes the file.
    watcher.set_system_default(false);
    settle(&watcher);
    let defaults = fake.with(|w| w.defaults.clone());
    assert_eq!(defaults.console.as_deref(), Some(SPK));
    assert_eq!(defaults.multimedia.as_deref(), Some(SPK));
    assert!(!dir.defaults().exists());

    // Back in system mode, then shut down: given back again.
    watcher.set_system_default(true);
    settle(&watcher);
    assert_eq!(
        fake.with(|w| w.defaults.console.clone()).as_deref(),
        Some(DSP)
    );
    watcher.shutdown();
    let defaults = fake.with(|w| w.defaults.clone());
    assert_eq!(defaults.console.as_deref(), Some(SPK));
    assert!(!dir.defaults().exists());
}

#[test]
fn a_users_new_default_is_not_overwritten_on_leaving() {
    let fake = world();
    let dir = Dir::new("user-default");
    let watcher = start(&fake, opts(&dir, true, Vec::new()));
    // The user picks the DAC for multimedia, and system mode is left
    // before the watcher looked again.
    fake.with(|w| w.defaults.multimedia = Some(DAC.into()));
    watcher.set_system_default(false);
    settle(&watcher);
    let defaults = fake.with(|w| w.defaults.clone());
    assert_eq!(defaults.console.as_deref(), Some(SPK));
    assert_eq!(defaults.multimedia.as_deref(), Some(DAC));
}

#[test]
fn a_crash_left_default_is_repaired_on_the_next_start() {
    let fake = world();
    let dir = Dir::new("crash");
    let watcher = start(&fake, opts(&dir, true, Vec::new()));
    watcher.stop_without_restore();
    assert_eq!(
        fake.with(|w| w.defaults.console.clone()).as_deref(),
        Some(DSP)
    );
    assert!(dir.defaults().exists());

    // The next run is in per-app mode: the speakers come back at once.
    let watcher = start(&fake, opts(&dir, false, Vec::new()));
    let defaults = fake.with(|w| w.defaults.clone());
    assert_eq!(defaults.console.as_deref(), Some(SPK));
    assert_eq!(defaults.multimedia.as_deref(), Some(SPK));
    assert!(!dir.defaults().exists());
    drop(watcher);
}

#[test]
fn the_default_goes_back_while_audivane_dsp_is_away() {
    let fake = world();
    let dir = Dir::new("dsp-away");
    let watcher = start(&fake, opts(&dir, true, Vec::new()));
    fake.with(|w| {
        w.endpoints.retain(|e| e.id != DSP);
        // Windows picks something itself when the default goes away.
        w.defaults.console = Some(DAC.into());
        w.defaults.multimedia = Some(DAC.into());
    });
    fake.notify();
    eventually("our sink gone", || {
        watcher.facts().sink(SinkChoice::Dsp).is_none()
    });
    settle(&watcher);
    // The DAC was Windows' pick, not ours to undo; nothing points at DSP.
    assert_eq!(
        fake.with(|w| w.defaults.console.clone()).as_deref(),
        Some(DAC)
    );
    assert!(!dir.defaults().exists());
    // It comes back: taken again.
    fake.with(|w| w.endpoints.push(endpoint(DSP, "Speakers (Audivane DSP)")));
    fake.notify();
    eventually("the default retaken", || {
        fake.with(|w| w.defaults.console.as_deref() == Some(DSP))
    });
}

#[test]
fn shared_rate_applies_to_both_and_preserves_a_windows_override() {
    let fake = world();
    let dir = Dir::new("shared-format");
    let mut options = opts(&dir, false, Vec::new());
    options.dsp = EndpointMatch::Audivane(SinkChoice::Dsp);
    options.direct = EndpointMatch::Audivane(SinkChoice::Direct);
    options.shared_rate = Some(48_000);
    options.shared_format_path = Some(dir.0.join("shared-format.json"));
    let mut dsp = endpoint(DSP, "Audivane DSP");
    dsp.audivane = Some(SinkChoice::Dsp);
    dsp.rate = Some(44_100);
    let mut direct = endpoint(DIRECT, "Audivane Direct");
    direct.audivane = Some(SinkChoice::Direct);
    direct.rate = Some(44_100);
    fake.with(|w| w.endpoints = vec![dsp.clone(), direct]);
    let watcher = start(&fake, options.clone());
    let initial = watcher.facts().windows_shared_format.unwrap();
    assert_eq!(initial.dsp.rate, Some(48_000));
    assert_eq!(initial.direct.rate, Some(48_000));
    assert_eq!(fake.with(|w| w.shared_writes.len()), 2);

    dsp.rate = Some(96_000);
    fake.with(|w| w.endpoints[0] = dsp.clone());
    fake.notify();
    settle(&watcher);
    assert!(
        watcher
            .facts()
            .windows_shared_format
            .unwrap()
            .dsp
            .overridden
    );

    fake.with(|w| w.endpoints.remove(0));
    fake.notify();
    settle(&watcher);
    assert_eq!(
        watcher.facts().windows_shared_format.unwrap().dsp.rate,
        None
    );
    fake.with(|w| w.endpoints.push(dsp));
    fake.notify();
    settle(&watcher);
    assert!(
        watcher
            .facts()
            .windows_shared_format
            .unwrap()
            .dsp
            .overridden
    );
    assert_eq!(fake.with(|w| w.shared_writes.len()), 2);

    watcher.shutdown();
    let watcher = start(&fake, options);
    assert!(
        watcher
            .facts()
            .windows_shared_format
            .unwrap()
            .dsp
            .overridden
    );
    watcher.set_shared_rate(44_100);
    settle(&watcher);
    let updated = watcher.facts().windows_shared_format.unwrap();
    assert_eq!(updated.requested_rate, 44_100);
    assert_eq!(updated.dsp.rate, Some(44_100));
    assert!(!updated.dsp.overridden);
    assert_eq!(updated.direct.rate, Some(44_100));
    assert_eq!(fake.with(|w| w.shared_writes.len()), 4);
}

#[test]
fn shared_format_reports_a_failed_endpoint_and_retries_it_on_reappearance() {
    let fake = world();
    let dir = Dir::new("shared-appearance");
    let mut options = opts(&dir, false, Vec::new());
    options.dsp = EndpointMatch::Audivane(SinkChoice::Dsp);
    options.direct = EndpointMatch::Audivane(SinkChoice::Direct);
    options.shared_rate = Some(44_100);
    let mut dsp = endpoint(DSP, "Audivane DSP");
    dsp.audivane = Some(SinkChoice::Dsp);
    let mut direct = endpoint(DIRECT, "Audivane Direct");
    direct.audivane = Some(SinkChoice::Direct);
    fake.with(|w| {
        w.endpoints = vec![dsp.clone(), direct];
        w.shared_write_failure = Some(DSP.into());
    });
    let watcher = start(&fake, options);
    let failed = watcher.facts().windows_shared_format.unwrap();
    assert_eq!(failed.dsp.error.as_deref(), Some("format rejected"));
    assert_eq!(failed.direct.rate, Some(44_100));
    fake.notify();
    settle(&watcher);
    assert_eq!(fake.with(|w| w.shared_writes.len()), 2);

    fake.with(|w| w.endpoints.remove(0));
    fake.notify();
    settle(&watcher);
    fake.with(|w| {
        w.shared_write_failure = None;
        w.endpoints.push(dsp);
    });
    fake.notify();
    settle(&watcher);
    let recovered = watcher.facts().windows_shared_format.unwrap();
    assert_eq!(recovered.dsp.rate, Some(44_100));
    assert_eq!(recovered.dsp.error, None);
    assert_eq!(fake.with(|w| w.shared_writes.len()), 3);
}

#[test]
fn app_rules_route_apps_and_give_them_back() {
    let fake = world();
    fake.with(|w| {
        w.sessions = vec![
            session("p", SPK, 10, r"C:\Apps\Player.exe", true),
            session("g", SPK, 30, r"C:\Games\game.exe", true),
        ];
        // The game was already set to the DAC by the user.
        w.app_endpoints
            .insert((30, Role::Multimedia), Some(DAC.into()));
        w.app_endpoints
            .insert((30, Role::Console), Some(SPK.into()));
    });
    let dir = Dir::new("apps");
    let rules = vec![
        rule("player", SinkChoice::Direct),
        rule("game.exe", SinkChoice::Dsp),
    ];
    let watcher = start(&fake, opts(&dir, false, rules));
    assert_eq!(
        fake.with(|w| w.app_endpoint(10, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DIRECT)
    );
    assert_eq!(
        fake.with(|w| w.app_endpoint(30, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DSP)
    );
    let journal: AppJournal =
        serde_json::from_str(&std::fs::read_to_string(dir.apps()).unwrap()).unwrap();
    assert_eq!(journal.apps.len(), 2);
    assert_eq!(
        journal.apps[r"c:\games\game.exe"].roles[&Role::Multimedia]
            .previous
            .as_deref(),
        Some(DAC)
    );
    assert_eq!(
        journal.apps[r"c:\games\game.exe"].roles[&Role::Console]
            .previous
            .as_deref(),
        Some(SPK)
    );
    // Untouched defaults in per-app mode.
    assert!(fake.with(|w| w.set_defaults.is_empty()));

    // The game rule goes: the game gets the DAC back, the player stays.
    watcher.set_rules(vec![rule("player", SinkChoice::Direct)]);
    settle(&watcher);
    assert_eq!(
        fake.with(|w| w.app_endpoint(30, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DAC)
    );
    assert_eq!(
        fake.with(|w| w.app_endpoint(10, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DIRECT)
    );
    assert_eq!(
        fake.with(|w| w.app_endpoint(30, Role::Console).map(str::to_owned))
            .as_deref(),
        Some(SPK)
    );
    // The same rules again change nothing.
    let writes = fake.with(|w| w.set_apps.len());
    watcher.set_rules(vec![rule("player", SinkChoice::Direct)]);
    settle(&watcher);
    assert_eq!(fake.with(|w| w.set_apps.len()), writes);

    // Shutdown gives the player back to the default (it had none).
    watcher.shutdown();
    assert!(fake.with(|w| w.app_endpoint(10, Role::Multimedia).is_none()));
    assert!(!dir.apps().exists());
}

#[test]
fn an_app_changed_by_the_user_is_left_alone() {
    let fake = world();
    fake.with(|w| w.sessions = vec![session("p", SPK, 10, r"C:\Apps\Player.exe", true)]);
    let dir = Dir::new("app-user");
    let watcher = start(
        &fake,
        opts(&dir, false, vec![rule("player", SinkChoice::Dsp)]),
    );
    // The user moves it to the DAC in Windows' settings.
    fake.with(|w| {
        w.app_endpoints
            .insert((10, Role::Multimedia), Some(DAC.into()));
    });
    watcher.set_rules(Vec::new());
    settle(&watcher);
    assert_eq!(
        fake.with(|w| w.app_endpoint(10, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DAC)
    );
    assert!(fake.with(|w| w.app_endpoint(10, Role::Console).is_none()));
    assert!(!dir.apps().exists());
}

#[test]
fn app_routes_left_by_a_crash_are_given_back_when_the_app_plays_again() {
    let fake = world();
    fake.with(|w| w.sessions = vec![session("p", SPK, 10, r"C:\Apps\Player.exe", true)]);
    let dir = Dir::new("app-crash");
    let watcher = start(
        &fake,
        opts(&dir, false, vec![rule("player", SinkChoice::Dsp)]),
    );
    watcher.stop_without_restore();
    assert!(dir.apps().exists());
    // Next run: system mode, and the player is not running yet.
    fake.with(|w| w.sessions.clear());
    let watcher = start(&fake, opts(&dir, true, Vec::new()));
    assert!(dir.apps().exists(), "kept until the app is there");
    fake.with(|w| w.sessions = vec![session("p2", DSP, 11, r"C:\Apps\Player.exe", true)]);
    // Windows keeps the route per executable: the new process has it too.
    fake.with(|w| {
        for role in ROLES {
            w.app_endpoints.insert((11, role), Some(DSP.into()));
        }
    });
    fake.notify();
    eventually("the route given back", || !dir.apps().exists());
    assert!(fake.with(|w| w.app_endpoint(11, Role::Multimedia).is_none()));
    drop(watcher);
}

#[test]
fn a_failed_retarget_keeps_both_roles_recoverable_after_a_crash() {
    for applied in [false, true] {
        let fake = world();
        fake.with(|w| {
            w.sessions = vec![session("p", SPK, 10, r"C:\Apps\Player.exe", true)];
            w.app_endpoints
                .insert((10, Role::Console), Some(SPK.into()));
            w.app_endpoints
                .insert((10, Role::Multimedia), Some(DAC.into()));
        });
        let dir = Dir::new("app-partial");
        let watcher = start(
            &fake,
            opts(&dir, false, vec![rule("player", SinkChoice::Dsp)]),
        );
        fake.with(|w| w.app_write_error = Some((Role::Multimedia, applied)));
        watcher.set_rules(vec![rule("player", SinkChoice::Direct)]);
        settle(&watcher);
        watcher.stop_without_restore();
        assert!(dir.apps().exists());
        let (console, multimedia) = fake.with(|w| {
            w.app_write_error = None;
            (
                w.app_endpoints[&(10, Role::Console)].clone(),
                w.app_endpoints[&(10, Role::Multimedia)].clone(),
            )
        });
        assert_eq!(console.as_deref(), Some(DIRECT));
        assert_eq!(
            multimedia.as_deref(),
            Some(if applied { DIRECT } else { DSP })
        );

        let watcher = start(&fake, opts(&dir, false, Vec::new()));
        assert!(!dir.apps().exists());
        fake.with(|w| {
            assert_eq!(w.app_endpoints[&(10, Role::Console)].as_deref(), Some(SPK));
            assert_eq!(
                w.app_endpoints[&(10, Role::Multimedia)].as_deref(),
                Some(DAC)
            );
        });
        drop(watcher);
    }
}

#[test]
fn routing_by_hand_wins_over_rules_until_the_rules_change() {
    let fake = world();
    fake.with(|w| w.sessions = vec![session("p", SPK, 10, r"C:\Apps\Player.exe", true)]);
    let dir = Dir::new("explicit");
    let watcher = start(
        &fake,
        opts(&dir, false, vec![rule("player", SinkChoice::Dsp)]),
    );
    let node = watcher.facts().streams[0].node;
    watcher.route_node(node, SinkChoice::Direct);
    settle(&watcher);
    assert_eq!(
        fake.with(|w| w.app_endpoint(10, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DIRECT)
    );
    // Routing it to Default hands it back to the rule.
    watcher.route_node(node, SinkChoice::Default);
    settle(&watcher);
    assert_eq!(
        fake.with(|w| w.app_endpoint(10, Role::Multimedia).map(str::to_owned))
            .as_deref(),
        Some(DSP)
    );
}

#[test]
fn per_app_routing_unavailable_is_reported_and_writes_nothing() {
    let fake = world();
    fake.with(|w| {
        w.sessions = vec![session("p", SPK, 10, r"C:\Apps\Player.exe", true)];
        w.app_routing = Some("not on this Windows build".into());
    });
    let dir = Dir::new("no-apps");
    let watcher = start(
        &fake,
        opts(&dir, false, vec![rule("player", SinkChoice::Dsp)]),
    );
    assert_eq!(
        watcher.app_routing_unavailable().as_deref(),
        Some("not on this Windows build")
    );
    assert_eq!(watcher.default_routing_unavailable(), None);
    assert!(fake.with(|w| w.set_apps.is_empty()));
}

#[test]
fn stream_volumes_are_set_capped_and_guarded() {
    let fake = world();
    fake.with(|w| {
        w.sessions = vec![
            session("p", DSP, 10, r"C:\Apps\Player.exe", true),
            session("q", SPK, 20, r"C:\Apps\Other.exe", true),
        ]
    });
    let dir = Dir::new("volume");
    let watcher = start(&fake, opts(&dir, false, Vec::new()));
    let facts = watcher.facts();
    let on_dsp = facts
        .streams
        .iter()
        .find(|s| s.pid == Some(10))
        .unwrap()
        .node;
    let elsewhere = facts
        .streams
        .iter()
        .find(|s| s.pid == Some(20))
        .unwrap()
        .node;

    let reply = watcher.set_stream_volume(on_dsp, Some(-6.0), None).unwrap();
    assert!((reply.volume_db + 6.0).abs() < 0.01, "{reply:?}");
    let level = fake.with(|w| w.sessions[0].volume.unwrap());
    assert!((20.0 * f64::from(level).log10() + 6.0).abs() < 0.01);
    let shown = watcher
        .facts()
        .streams
        .iter()
        .find(|s| s.node == on_dsp)
        .and_then(|s| s.volume_db);
    assert_eq!(shown, Some(-6.0));

    let err = watcher
        .set_stream_volume(elsewhere, Some(-6.0), None)
        .unwrap_err();
    assert_eq!(err.code, RpcError::BAD_STATE);
    let err = watcher
        .set_stream_volume(9999, None, Some(true))
        .unwrap_err();
    assert_eq!(err.code, RpcError::INVALID_PARAMS);

    // Lock: the app jumps itself to full volume after settling; it is
    // put back.
    let log = Arc::new(VolumeEventLog::default());
    watcher.set_volume_guard(
        VolumeGuard {
            mode: GuardMode::Lock,
            ..VolumeGuard::default()
        },
        Arc::clone(&log),
    );
    settle(&watcher);
    std::thread::sleep(crate::control::volume_guard::STREAM_SETTLE);
    fake.with(|w| w.sessions[0].volume = Some(1.0));
    fake.notify();
    eventually("the jump undone", || {
        fake.with(|w| w.sessions[0].volume.is_some_and(|v| v < 0.9))
    });
    assert!(log.snapshot().1.is_some(), "the blocked change is logged");
}

#[test]
fn a_backend_that_cannot_start_fails_the_spawn() {
    let dir = Dir::new("fail");
    let result = SessionWatcher::spawn_with(
        opts(&dir, true, Vec::new()),
        |_wake| -> anyhow::Result<Fake> { Err(anyhow::anyhow!("no audio service")) },
    );
    let err = result.err().expect("fails");
    assert!(format!("{err:#}").contains("no audio service"));
}

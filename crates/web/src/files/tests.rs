use super::*;
use serde_json::{Value, json};

fn setup() -> (tempfile::TempDir, Files) {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::new(dir.path().join("files"));
    files.ensure_dirs().unwrap();
    (dir, files)
}

fn put(files: &Files, content: &[u8], name: &str) -> PathBuf {
    let d = files.kind_dir("ir");
    let part = files.part_dir().join("x.part");
    std::fs::write(&part, content).unwrap();
    let sha: [u8; 32] = Sha256::digest(content).into();
    files
        .publish(&d, &part, name, content.len() as u64, sha, None)
        .unwrap()
}

#[test]
fn the_path_rule() {
    let (dir, files) = setup();
    let ir = files.kind_dir("ir").join("room.wav");
    std::fs::write(&ir, b"RIFF").unwrap();
    let ir = ir.to_string_lossy().into_owned();
    let outside = dir.path().join("secret.wav");
    std::fs::write(&outside, b"x").unwrap();
    let outside = outside.to_string_lossy().into_owned();
    let known: HashSet<String> = ["/music/irs/hall.wav".to_string()].into();
    let allowed = |p: &str| files.resolve(p, &known).is_some();

    // Inside the folder.
    assert_eq!(files.resolve(&ir, &known), Some(ir.clone()));
    // Already in the config.
    assert_eq!(
        files.resolve("/music/irs/hall.wav", &known).as_deref(),
        Some("/music/irs/hall.wav")
    );
    // Outside.
    assert!(!allowed(&outside));
    assert!(!allowed("/etc/passwd"));
    assert!(!allowed("room.wav"));
    // Traversal out of the folder.
    let up = format!("{}/ir/../../secret.wav", files.root().display());
    assert!(!allowed(&up));
    // Other spellings of an upload go in canonical form.
    let root = files.root().display();
    for odd in [
        format!("{root}/ir/./room.wav"),
        format!("{root}/ir//room.wav"),
        format!("{root}/binaural/../ir/room.wav"),
    ] {
        assert_eq!(files.resolve(&odd, &known), Some(ir.clone()), "{odd}");
    }
    // Folders are not files.
    assert!(!allowed(&files.kind_dir("ir").to_string_lossy()));
    assert!(!allowed(&files.root().to_string_lossy()));
    // Missing files.
    let missing = files.kind_dir("ir").join("none.wav");
    assert!(!allowed(&missing.to_string_lossy()));
}

#[cfg(unix)]
#[test]
fn the_path_rule_follows_no_links_out() {
    let (dir, files) = setup();
    let none = HashSet::new();
    let outside = dir.path().join("secret.wav");
    std::fs::write(&outside, b"x").unwrap();
    let link = files.kind_dir("ir").join("link.wav");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(files.resolve(&link.to_string_lossy(), &none).is_none());
    let out_dir = dir.path().join("elsewhere");
    std::fs::create_dir(&out_dir).unwrap();
    std::fs::write(out_dir.join("a.wav"), b"x").unwrap();
    std::os::unix::fs::symlink(&out_dir, files.kind_dir("ir").join("sub")).unwrap();
    let via = files.kind_dir("ir").join("sub").join("a.wav");
    assert!(files.resolve(&via.to_string_lossy(), &none).is_none());
    // A link to the folder leads in: the upload goes in canonical form.
    let ir = files.kind_dir("ir").join("room.wav");
    std::fs::write(&ir, b"RIFF").unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(files.root(), &alias).unwrap();
    let via = alias.join("ir").join("room.wav");
    assert_eq!(
        files.resolve(&via.to_string_lossy(), &none),
        Some(ir.to_string_lossy().into_owned())
    );
}

#[test]
fn requests_are_checked_field_by_field() {
    let resolve = |p: &str| p.starts_with("/ok/").then(|| p.replace("//", "/"));
    let ok = |m: &str, mut p: Value| forward_paths(m, &mut p, resolve).is_ok();
    assert!(ok("set_convolution", json!({"ir_path": "/ok/a.wav"})));
    assert!(!ok("set_convolution", json!({"ir_path": "/etc/x.wav"})));
    assert!(!ok(
        "set_convolution",
        json!({"items": [{"matrix": [{"ir_path": "/etc/x.wav"}]}]})
    ));
    assert!(ok("set_crossfeed", json!({"binaural_path": ""})));
    assert!(!ok("set_crossfeed", json!({"binaural_path": "/etc/x.wav"})));
    assert!(!ok(
        "set_config",
        json!({"chain": {"convolution": {"ir_path": "/x"}}})
    ));
    assert!(!ok(
        "set_config",
        json!({"calibration": {"path": "/x/m.json"}})
    ));
    assert!(!ok(
        "set_config",
        json!({"ab": {"calibration_b": {"path": "/x/m.json"}}})
    ));
    assert!(!ok(
        "set_ab",
        json!({"chain_b": {"convolution": {"ir_path": "/x"}}})
    ));
    // `path` elsewhere is not a file path (an upsampler's arithmetic).
    assert!(ok(
        "set_config",
        json!({"upsampler": {"numerics": {"path": "f64"}}})
    ));
    assert!(!ok("bundle_load", json!({"path": "/x/m.json"})));
    assert!(!ok("bundle_ab", json!({"path": "/x/m.json"})));
    assert!(ok("bundle_ab", json!({"path": null})));
    assert!(!ok("import_stems_model", json!({"path": "/x"})));
    assert!(!ok("measure_play", json!({"file": "/x.wav", "routes": []})));
    assert!(!ok(
        "measure_run",
        json!({"play": {"run_id": "a", "file": "/x.wav"}})
    ));
    assert!(ok("set_volume", json!({"db": -20})));
    let mut p = json!({"path": "/x"});
    let err = forward_paths("bundle_load", &mut p, resolve).unwrap_err();
    assert_eq!(err.code, -32602);
    assert_eq!(err.message, REFUSED);
    // What goes on is what the rule answers, in every field.
    let mut p = json!({
        "chain": {"convolution": {"ir_path": "/ok//a.wav"}},
        "calibration": {"path": "/ok//m.json"},
    });
    forward_paths("set_config", &mut p, resolve).unwrap();
    assert_eq!(p["chain"]["convolution"]["ir_path"], "/ok/a.wav");
    assert_eq!(p["calibration"]["path"], "/ok/m.json");
    let mut p = json!({"path": "/ok//b.json"});
    forward_paths("bundle_load", &mut p, resolve).unwrap();
    assert_eq!(p["path"], "/ok/b.json");
    assert_eq!(
        request_paths("bundle_load", Some(&json!({"path": "/b"}))),
        vec!["/b"]
    );
}

fn in_use(files: &Files, config_path: &str) -> Vec<String> {
    let known: HashSet<String> = [config_path.to_string()].into();
    files
        .list(&known)
        .unwrap()
        .into_iter()
        .filter(|e| e.in_use)
        .map(|e| e.name)
        .collect()
}

#[test]
fn in_use_follows_every_spelling_of_a_config_path() {
    let (dir, files) = setup();
    put(&files, b"one", "room.wav");
    put(&files, b"two", "hall.wav");
    let root = files.root().display().to_string();
    // Only the Unix block below adds to the list.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut named = vec![
        format!("{root}/ir/room.wav"),
        format!("{root}/ir//room.wav"),
        format!("{root}/ir/./room.wav"),
        format!("{root}/binaural/../ir/room.wav"),
        // Relative to the engine's working folder: the gateway cannot
        // tell, so the file name decides.
        "files/ir/room.wav".to_string(),
        "room.wav".to_string(),
        // Missing or unreadable: the same.
        "/nowhere/room.wav".to_string(),
        r"C:\audio\ROOM.WAV".to_string(),
    ];
    #[cfg(unix)]
    {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(files.root(), &alias).unwrap();
        named.push(format!("{}/ir/room.wav", alias.display()));
        let other = dir.path().join("other.wav");
        std::fs::hard_link(files.kind_dir("ir").join("room.wav"), &other).unwrap();
        named.push(other.display().to_string());
    }
    for p in named {
        assert_eq!(in_use(&files, &p), vec!["room.wav"], "{p}");
    }
    // An existing file elsewhere with another name names nothing.
    let elsewhere = dir.path().join("x.wav");
    std::fs::write(&elsewhere, b"one").unwrap();
    assert!(in_use(&files, &elsewhere.display().to_string()).is_empty());
    assert!(in_use(&files, "other.wav").is_empty());
}

#[cfg(unix)]
#[test]
fn a_linked_uploads_folder_is_refused_before_anything_is_touched() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::create_dir_all(target.join("ir")).unwrap();
    std::fs::create_dir_all(target.join("binaural")).unwrap();
    let part = target.join("ir").join("x.part");
    let wav = target.join("ir").join("a.wav");
    std::fs::write(&part, b"x").unwrap();
    std::fs::write(&wav, b"RIFF").unwrap();
    let root = dir.path().join("files");
    symlink(&target, &root).unwrap();
    let files = Files::new(root);
    assert!(files.ensure_dirs().is_err());
    files.clean_parts(None);
    assert!(part.exists());
    assert!(files.list(&HashSet::new()).is_err());
    let none = HashSet::new();
    assert!(files.resolve(&wav.to_string_lossy(), &none).is_none());
    assert!(files.reserve(1).is_err());

    // A kind folder that is a link, and one that becomes a link later.
    let (dir, files) = setup();
    let ir = files.kind_dir("ir");
    let a = put(&files, b"one", "a.wav");
    std::fs::remove_file(&a).unwrap();
    std::fs::remove_dir(&ir).unwrap();
    symlink(dir.path(), &ir).unwrap();
    assert!(files.check_dirs().is_err());
    assert!(files.ensure_dirs().is_err());
    assert!(files.list(&HashSet::new()).is_err());
    std::fs::write(dir.path().join("y.part"), b"x").unwrap();
    files.clean_parts(None);
    assert!(dir.path().join("y.part").exists());
    let partial = files.part_dir().join("q.part");
    std::fs::write(&partial, b"x").unwrap();
    files.clean_parts(None);
    assert!(partial.exists());
    let p = files.part_dir().join("p.part");
    std::fs::write(&p, b"one").unwrap();
    let sha: [u8; 32] = Sha256::digest(b"one").into();
    assert!(
        files
            .publish(&files.kind_dir("binaural"), &p, "b.wav", 3, sha, None)
            .is_err()
    );
}

#[test]
fn positional_path_fields_are_refused() {
    let resolve = |p: &str| p.starts_with("/ok/").then(|| p.to_string());
    let check = |m: &str, p: Value| check_typed(m, Some(&p), resolve);
    // A convolution entry written as an array of its fields.
    let e = check("set_convolution", json!([[null, true, "/etc/x.wav", 0.0]])).unwrap_err();
    assert_eq!(e.message, REFUSED);
    assert!(check("set_convolution", json!([[null, true, "/ok/x.wav", 0.0]])).is_ok());
    // Named fields pass the rule as before.
    assert!(check("set_convolution", json!([{"ir_path": "/ok/a.wav"}])).is_ok());
    assert!(check("set_convolution", json!({"ir_path": "/ok/a.wav"})).is_ok());
    assert!(check("set_convolution", json!({"ir_path": "/etc/a.wav"})).is_err());
    // Nothing to check, and an omitted or null `params` stays as is.
    assert!(check_typed("status", None, resolve).is_ok());
    assert!(check_typed("set_crossfeed", Some(&Value::Null), resolve).is_ok());
    // A known method with parameters that do not read is refused as the
    // engine would; an unknown one goes on.
    let e = check("set_convolution", json!("x")).unwrap_err();
    assert_eq!(e.code, -32602);
    assert!(check_typed("slow", None, resolve).is_ok());
}

/// Where a raw patch carries a positional path.
fn raw_spots(patch: Value) -> Vec<(&'static str, Value)> {
    let dev = "hw:CARD=USB,DEV=0";
    vec![
        ("set_ab", json!({"b": {"patch": patch}})),
        ("set_follower", json!({"device": dev, "chain_patch": patch})),
        (
            "set_config",
            json!({"device": dev, "ab": {"b": {"patch": patch}}}),
        ),
        (
            "set_config",
            json!({"device": dev, "outputs": {"followers": [
                {"device": "hw:CARD=USB,DEV=1"},
                {"device": dev, "chain_patch": patch},
            ]}}),
        ),
    ]
}

fn calibration(restore: Value) -> Value {
    json!({"device": "hw:CARD=USB,DEV=0", "calibration": {
        "path": "/ok/m.json", "label": "Room", "design_rate_hz": 48000,
        "followers": [{
            "device": "hw:CARD=USB,DEV=1",
            "item": {"ir_path": "/ok/f.wav"},
            "trim_ms": 0.0,
            "restore": {"trim_ms": 0.0, "convolution": restore},
        }],
    }})
}

#[test]
fn raw_patches_are_checked_as_the_engine_reads_them() {
    let resolve = |p: &str| p.starts_with("/ok/").then(|| p.to_string());
    let check = |m: &str, p: &Value| check_typed(m, Some(p), resolve);
    let positional = [
        // A convolution item written as an array of its fields.
        json!({"convolution": [[null, true, "/outside/room.wav", 0.0]]}),
        // A matrix entry written so, in a named item.
        json!({"convolution": [{"matrix": [[0, 0, "/outside/m.wav"]]}]}),
        // Crossfeed written so.
        json!({"crossfeed": [
            true, "binaural", 700.0, 4.5, 1.0, "flat", 700.0, false, 100.0,
            "/outside/b.sofa",
        ]}),
        // A single item, as the list reader also takes, with a
        // positional matrix entry.
        json!({"convolution": {"matrix": [[0, 1, "/outside/m.wav", null, 0.0]]}}),
    ];
    for patch in positional {
        for (m, params) in raw_spots(patch.clone()) {
            let e = check(m, &params).unwrap_err();
            assert_eq!(e.message, REFUSED, "{m} {params}");
            // The same with a file the rule passes.
            let ok = serde_json::to_string(&params)
                .unwrap()
                .replace("/outside/", "/ok/");
            let ok: Value = serde_json::from_str(&ok).unwrap();
            assert!(check(m, &ok).is_ok(), "{m} {ok}");
        }
    }
    // A patch with no path-carrying part is the engine's to judge: it
    // reads on the engine's own base (a follower's, say), which the
    // gateway does not have. These two read there and on no other.
    let no_path = [
        json!({"eq": null}),
        json!({"harmonics": {"devices": null}, "upsampler": {"design": {"method": "catmull_rom"}}}),
        json!({"harmonics": {"enabled": false}}),
        json!({"upsampler": {"target": {"rate": 48000}}}),
    ];
    for patch in no_path {
        for (m, params) in raw_spots(patch) {
            assert!(check(m, &params).is_ok(), "{m} {params}");
        }
    }
    // A patch that is not an object replaces the chain whole.
    let whole = json!([
        null,
        [
            true,
            "binaural",
            700.0,
            4.5,
            1.0,
            "flat",
            700.0,
            false,
            100.0,
            "/outside/b.sofa"
        ]
    ]);
    for (m, params) in raw_spots(whole) {
        assert!(check(m, &params).is_err(), "{m} {params}");
    }
    // A patch the typed read refuses is refused.
    for (m, params) in raw_spots(json!({"convolution": [{"gain_db": "loud"}]})) {
        let e = check(m, &params).unwrap_err();
        assert_eq!(e.code, -32602);
        assert_ne!(e.message, REFUSED, "{m}");
    }
    // A cleared follower patch has nothing to read.
    let clear = json!({"device": "hw:CARD=USB,DEV=0", "chain_patch": null});
    assert!(check("set_follower", &clear).is_ok());

    // A calibration's saved items: each read on its own, as the engine
    // does when it puts them back.
    let bad = calibration(json!([[null, true, "/outside/room.wav", 0.0]]));
    assert_eq!(check("set_config", &bad).unwrap_err().message, REFUSED);
    let bad = calibration(json!([{"matrix": [[0, 0, "/outside/m.wav"]]}]));
    assert_eq!(check("set_config", &bad).unwrap_err().message, REFUSED);
    let ok = calibration(json!([[null, true, "/ok/room.wav", 0.0], {"gain_db": "x"}]));
    assert!(check("set_config", &ok).is_ok());
    // A flat list is items that do not read: the engine drops them all.
    let flat = calibration(json!([null, true, "/outside/room.wav", 0.0]));
    assert!(check("set_config", &flat).is_ok());
    // Not a list: the patch's `convolution` as it is, one item.
    let one = calibration(json!({"matrix": [[0, 0, "/outside/m.wav"]]}));
    assert_eq!(check("set_config", &one).unwrap_err().message, REFUSED);
    assert!(check("set_config", &calibration(Value::Null)).is_ok());
}

/// A path inside the uploads folder by its text is judged by the folder
/// rules alone, even when the config names it.
#[cfg(unix)]
#[test]
fn a_known_path_in_a_replaced_folder_is_refused() {
    let (dir, files) = setup();
    let ir = put(&files, b"one", "room.wav")
        .to_string_lossy()
        .into_owned();
    let known: HashSet<String> = [ir.clone(), "/music/hall.wav".into()].into();
    assert_eq!(files.resolve(&ir, &known), Some(ir.clone()));
    // `ir` becomes a link to a folder holding the same name.
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("room.wav"), b"two").unwrap();
    std::fs::rename(files.kind_dir("ir"), dir.path().join("old")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, files.kind_dir("ir")).unwrap();
    assert!(files.resolve(&ir, &known).is_none());
    let odd = format!("{}/ir/../ir/room.wav", files.root().display());
    assert!(files.resolve(&odd, &[odd.clone()].into()).is_none());
    // Through `ir_info` and a named call alike.
    assert!(check_path(&ir, |p| files.resolve(p, &known)).is_err());
    let mut p = json!({"ir_path": ir});
    assert!(forward_paths("set_convolution", &mut p, |p| files.resolve(p, &known)).is_err());
    // A known path outside the folder still goes as written.
    assert_eq!(
        files.resolve("/music/hall.wav", &known).as_deref(),
        Some("/music/hall.wav")
    );
}

#[test]
fn speaker_models_are_selected_locally() {
    let untrusted = "/home/test/model.json";
    let model = json!({"enabled":true, "path":untrusted, "drive_db":-6., "trim_db":-24.});
    assert!(check_typed("set_speaker", Some(&model), |s| Some(s.into())).is_err());
    let config = json!({"chain": {"speaker": model}});
    assert!(forward_paths("set_config", &mut config.clone(), |_| None).is_err());
    assert!(config_paths(&config).contains(untrusted));
    let patch = json!({"ab":{"b":{"patch":{"speaker":[true,untrusted,-6.,-24.,0.,0.,false]}}}});
    assert!(config_paths(&patch).contains(untrusted));
}

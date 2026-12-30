//! The bundled model: described from a read-only folder with
//! `SHA256SUMS`, loaded with no check first, listed next to imports
//! without shadowing them, never removed.

mod common;

use audivane_protocol::ipc::StemsLayout;
use audivane_stems::bundled::{self, BUNDLED_ID, MEDIUM_ID, QUALITY_ID, SUMS_FILE};
use audivane_stems::catalog::Models;
use audivane_stems::host::{Want, load_stage};
use audivane_stems::import;
use audivane_stems::manifest::{MANIFEST_FILE, Stage1};
use common::*;
use std::path::Path;

/// A split six-stem bundle with its sums (and, like the real archive, a
/// licence the engine does not read).
fn bundle() -> TempDir {
    let dir = TempDir::new("bundle");
    write_package(dir.path(), false, true, true, false);
    std::fs::remove_file(dir.path().join("stems.py")).unwrap();
    std::fs::remove_file(dir.path().join("best.pt")).unwrap();
    std::fs::write(dir.path().join("LICENSE-StemgenRT.txt"), "MIT\n").unwrap();
    write_sums(dir.path());
    dir
}

fn models(bundle: &Path, user: &Path) -> Models {
    Models {
        user: Some(user.to_path_buf()),
        bundled: Some(bundle.to_path_buf()),
    }
}

#[test]
fn describes_the_bundle_with_hashes_from_its_sums() {
    let b = bundle();
    let m = bundled::describe(b.path()).expect("describe");
    assert_eq!(m.id, BUNDLED_ID);
    assert!(matches!(m.stage1, Stage1::Split { .. }));
    assert_eq!(m.layouts(), vec![StemsLayout::Four, StemsLayout::Six]);
    let sums = bundled::read_sums(b.path()).unwrap();
    assert_eq!(m.files.len(), 5, "three specialists, merge and partition");
    for (f, e) in &m.files {
        assert_eq!(sums[f], e.sha256);
        assert_eq!(std::fs::metadata(b.path().join(f)).unwrap().len(), e.bytes);
    }
    assert!(
        !b.path().join(MANIFEST_FILE).exists(),
        "the bundle is never written to"
    );
}

#[test]
fn the_bundle_loads_with_no_check_and_writes_nothing() {
    let b = bundle();
    let user = TempDir::new("user");
    let ms = models(b.path(), user.path());
    let listed = ms.list();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].bundled && listed[0].error.is_none());
    for layout in [StemsLayout::Four, StemsLayout::Six] {
        let f = ms.find(BUNDLED_ID).unwrap();
        let want = Want {
            layout,
            budget: 1,
            ..Want::default()
        };
        let parts = load_stage(&f.dir, &f.manifest, 48_000, &want).expect("load");
        assert_eq!(parts.stems, f.manifest.layout_stems(layout));
    }
    assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 0);
    assert!(!b.path().join(MANIFEST_FILE).exists());
}

#[test]
fn a_changed_or_unlisted_file_is_refused() {
    // A damaged graph: listed, but loading fails on the graph checks
    // (the bundle's graphs are not hashed on the user's machine).
    let b = bundle();
    let user = TempDir::new("user");
    let merge = b.path().join("split/merge.onnx");
    let mut bytes = std::fs::read(&merge).unwrap();
    bytes.push(0);
    std::fs::write(&merge, bytes).unwrap();
    let ms = models(b.path(), user.path());
    let f = ms.find(BUNDLED_ID).unwrap();
    let err = load_stage(&f.dir, &f.manifest, 48_000, &Want::default())
        .err()
        .expect("tampered graph refused");
    assert!(err.contains("merge.onnx"), "{err}");

    // A graph missing from the sums.
    let b = bundle();
    let sums = std::fs::read_to_string(b.path().join(SUMS_FILE)).unwrap();
    let kept: String = sums
        .lines()
        .filter(|l| !l.ends_with("merge.onnx"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(b.path().join(SUMS_FILE), kept).unwrap();
    let err = bundled::describe(b.path()).unwrap_err();
    assert!(
        err.contains("merge.onnx") && err.contains(SUMS_FILE),
        "{err}"
    );

    // A changed description.
    let b = bundle();
    std::fs::write(
        b.path().join("independent.json"),
        independent_json(&["other"]),
    )
    .unwrap();
    let err = bundled::describe(b.path()).unwrap_err();
    assert!(err.contains("independent.json"), "{err}");
    // Listed with the error rather than dropped.
    let user = TempDir::new("user");
    let listed = models(b.path(), user.path()).list();
    assert_eq!(listed[0].id, BUNDLED_ID);
    assert!(listed[0].error.is_some());
}

#[test]
fn imports_and_the_bundle_do_not_shadow_each_other() {
    let b = bundle();
    let user = TempDir::new("user");
    let ms = models(b.path(), user.path());

    // The same package imported is a separate model.
    let imported = import::import_dir(b.path(), user.path(), &|_| {}).expect("import");
    assert_ne!(imported.id, BUNDLED_ID);
    let ids: Vec<String> = ms.list().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, vec![BUNDLED_ID.to_string(), imported.id.clone()]);
    assert!(ms.find(&imported.id).unwrap().dir.starts_with(user.path()));
    assert!(ms.find(BUNDLED_ID).unwrap().dir.starts_with(b.path()));

    // An import cannot take a bundled ID.
    let src = TempDir::new("src");
    let mut m = imported.clone();
    m.id = "bundled-mine".into();
    for f in m.files.keys() {
        let to = src.path().join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(user.path().join(&imported.id).join(f), to).unwrap();
    }
    std::fs::write(
        src.path().join(MANIFEST_FILE),
        serde_json::to_string(&m).unwrap(),
    )
    .unwrap();
    let other = TempDir::new("user2");
    let err = import::import_dir(src.path(), other.path(), &|_| {}).unwrap_err();
    assert!(err.contains("reserved"), "{err}");

    // A user folder with a bundled name is neither listed nor used.
    std::fs::create_dir_all(user.path().join(BUNDLED_ID)).unwrap();
    std::fs::copy(
        user.path().join(&imported.id).join(MANIFEST_FILE),
        user.path().join(BUNDLED_ID).join(MANIFEST_FILE),
    )
    .unwrap();
    assert_eq!(ms.list().len(), 2);
    assert!(ms.find(BUNDLED_ID).unwrap().dir.starts_with(b.path()));

    // The bundle cannot be removed; imports still can.
    assert!(ms.remove(BUNDLED_ID).is_err());
    assert!(b.path().join(SUMS_FILE).is_file());
    ms.remove(&imported.id).unwrap();
    assert_eq!(ms.list().len(), 1);

    // Without a bundle, a bundled ID is simply not there.
    let none = Models {
        user: Some(user.path().to_path_buf()),
        bundled: None,
    };
    assert!(none.find(BUNDLED_ID).is_err());
    assert!(none.list().iter().all(|m| !m.bundled));
}

#[test]
fn an_absent_or_empty_bundle_is_optional_on_wasi_only() {
    let missing = TempDir::new("missing").path().join("absent");
    assert!(bundled::is_absent_or_empty(&missing));
    let empty = TempDir::new("empty");
    assert!(bundled::is_absent_or_empty(empty.path()));

    let user = TempDir::new("user");
    for dir in [&missing, empty.path()] {
        let listed = Models {
            user: Some(user.path().to_path_buf()),
            bundled: Some(dir.to_path_buf()),
        }
        .list();
        if cfg!(target_os = "wasi") {
            assert!(listed.is_empty(), "an unstaged bundle is not listed");
        } else {
            assert_eq!(listed.len(), 1, "desktop keeps its damaged entry");
            assert!(listed[0].error.is_some());
        }
    }

    // A partial folder is present, so it is reported as damaged everywhere.
    let partial = TempDir::new("partial");
    std::fs::write(partial.path().join(SUMS_FILE), "not a checksum list\n").unwrap();
    assert!(!bundled::is_absent_or_empty(partial.path()));
    let listed = models(partial.path(), user.path()).list();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, BUNDLED_ID);
    assert!(listed[0].error.is_some());
}

#[test]
fn looks_next_to_the_engine_in_each_package_layout() {
    let c = bundled::candidates(Path::new("/usr/bin/audivane-dsp"));
    assert!(c.contains(&Path::new("/usr/share/audivane-dsp/stems").to_path_buf()));
    let c = bundled::candidates(Path::new("/home/u/.local/lib/audivane-dsp/audivane-dsp"));
    assert_eq!(c[0], Path::new("/home/u/.local/lib/audivane-dsp/stems"));
    let c = bundled::candidates(Path::new("/opt/Audivane/bin/audivane-dsp.exe"));
    assert!(c.contains(&Path::new("/opt/Audivane/stems").to_path_buf()));
}

#[test]
fn only_files_the_sums_list_are_part_of_the_bundle() {
    // A four-stem bundle with a stale partition left by an older install.
    let dir = TempDir::new("bundle-stale");
    write_package(dir.path(), false, true, false, false);
    write_sums(dir.path());
    std::fs::write(dir.path().join("partition.onnx"), b"stale").unwrap();
    let m = bundled::describe(dir.path()).expect("the stale file is ignored");
    assert!(m.stage2.is_none());
    assert_eq!(m.layouts(), vec![StemsLayout::Four]);
}

#[test]
fn an_older_import_with_timing_results_loads_as_is() {
    let src = TempDir::new("src");
    write_package(src.path(), false, true, true, false);
    let user = TempDir::new("user");
    let m = import::import_dir(src.path(), user.path(), &|_| {}).unwrap();
    // As written when imports were timed.
    let path = user.path().join(&m.id).join(MANIFEST_FILE);
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    v["admitted_modes"] = serde_json::json!(["balanced"]);
    v["six_admitted"] = serde_json::json!(false);
    std::fs::write(&path, v.to_string()).unwrap();
    let ms = Models {
        user: Some(user.path().to_path_buf()),
        bundled: None,
    };
    let f = ms.find(&m.id).unwrap();
    assert_eq!(f.manifest, m);
    let want = Want {
        layout: StemsLayout::Six,
        budget: 1,
        ..Want::default()
    };
    load_stage(&f.dir, &f.manifest, 48_000, &want).expect("six stems load");
}

// A valid directory and checksum pair, deliberately lacking real network weights.
fn native_header(splitter: &str) -> TempDir {
    native_fixture(serde_json::json!({"version": 1, "size": "medium", "splitter": splitter}))
}

fn native_fixture(mut header: serde_json::Value) -> TempDir {
    use audivane_stems::model::sha256_hex;
    let dir = TempDir::new("native");
    let payload = 1f32.to_le_bytes();
    let sha = sha256_hex(&payload);
    header["sha256"] = serde_json::json!(sha);
    header["tensors"] = serde_json::json!([{"name": "test", "shape": [1]}]);
    let json = serde_json::to_vec(&header).unwrap();
    std::fs::write(dir.path().join("model.json"), &json).unwrap();
    std::fs::write(dir.path().join("weights.bin"), payload).unwrap();
    std::fs::write(
        dir.path().join(SUMS_FILE),
        format!("{}  model.json\n{sha}  weights.bin\n", sha256_hex(&json)),
    )
    .unwrap();
    dir
}

fn r48(architecture: &str) -> TempDir {
    native_fixture(serde_json::json!({"version": 2, "architecture": architecture}))
}

fn dual_root(small: TempDir, medium: TempDir) -> TempDir {
    let root = TempDir::new("dual");
    std::fs::rename(small.path(), root.path().join("small")).unwrap();
    std::fs::rename(medium.path(), root.path().join("medium")).unwrap();
    root
}

#[cfg(unix)]
#[test]
fn flat_bundle_root_name_does_not_select_a_slot() {
    use audivane_stems::model::check_model;
    let flat = r48("R48BZ");
    let user = TempDir::new("user");
    let parent = TempDir::new("parent");
    let path = parent.path().join("small");
    std::os::unix::fs::symlink(flat.path(), &path).unwrap();
    let found = models(&path, user.path()).find(BUNDLED_ID).unwrap();
    assert_eq!(found.manifest.name, "Audivane Stems 1.0 Medium");
    check_model(&found.dir, &found.manifest, false).unwrap();
}

#[test]
fn empty_slot_directories_do_not_shadow_a_flat_upgrade() {
    let flat = native_header("plain");
    for slot in ["small", "medium", "quality"] {
        std::fs::create_dir(flat.path().join(slot)).unwrap();
    }
    let user = TempDir::new("user");
    let catalog = models(flat.path(), user.path());
    assert_eq!(catalog.list().len(), 1);
    assert_eq!(catalog.find(BUNDLED_ID).unwrap().dir, flat.path());
}

#[test]
fn dual_catalog_keeps_stable_ids_and_isolates_damage() {
    use audivane_stems::model::check_model;
    let root = dual_root(r48("R48BZS"), r48("R48BZ"));
    let user = TempDir::new("user");
    let catalog = models(root.path(), user.path());
    let imported = import::import_dir(bundle().path(), user.path(), &|_| {}).unwrap();
    catalog.warm_bundled();
    let listed = catalog.list();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[2].id, imported.id);
    for (info, id, leaf, name) in [
        (&listed[0], BUNDLED_ID, "small", "Audivane Stems 1.0 Small"),
        (&listed[1], MEDIUM_ID, "medium", "Audivane Stems 1.0 Medium"),
    ] {
        assert!(info.bundled && info.error.is_none());
        assert_eq!(info.id, id);
        assert_eq!(info.name, name);
        assert_eq!(info.layouts, [StemsLayout::Four, StemsLayout::Six]);
        let found = catalog.find(id).unwrap();
        assert_eq!(found.dir, root.path());
        assert!(
            found
                .manifest
                .files
                .contains_key(&format!("{leaf}/weights.bin"))
        );
        assert_eq!(found.manifest.id, id);
        assert!(catalog.remove(id).is_err());
        check_model(&found.dir, &found.manifest, false).unwrap();
    }
    assert!(catalog.find("bundled-stems-other").is_err());
    std::fs::remove_file(root.path().join("small").join("weights.bin")).unwrap();
    assert!(catalog.list()[0].error.is_some());
    assert!(catalog.find(BUNDLED_ID).is_err());
    assert!(catalog.find(MEDIUM_ID).is_ok());
}

#[test]
fn quality_is_optional_isolated_and_bound_to_its_architecture() {
    use audivane_stems::model::check_model;
    let root = dual_root(r48("R48BZS"), r48("R48BZ"));
    let user = TempDir::new("user");
    let catalog = models(root.path(), user.path());
    let quality = root.path().join("quality");
    std::fs::create_dir(&quality).unwrap();
    assert_eq!(catalog.list().len(), 2);
    assert!(catalog.find(QUALITY_ID).is_err());
    std::fs::remove_dir(&quality).unwrap();
    std::fs::rename(r48("R48B").path(), &quality).unwrap();
    catalog.warm_bundled();
    let listed = catalog.list();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[2].id, QUALITY_ID);
    assert_eq!(listed[2].name, "Audivane Stems 1.0 Quality");
    assert_eq!(listed[2].alignment, 1024);
    assert_eq!(listed[2].layouts, [StemsLayout::Four, StemsLayout::Six]);
    assert!(catalog.remove(QUALITY_ID).is_err());
    let mut m = catalog.find(QUALITY_ID).unwrap().manifest;
    assert_eq!(m.hop, 128);
    check_model(root.path(), &m, false).unwrap();
    m.alignment = 128;
    assert!(m.check().is_err());
    let mut medium = catalog.find(MEDIUM_ID).unwrap().manifest;
    medium.alignment = 1024;
    assert!(medium.check().is_err());

    std::fs::remove_file(quality.join("weights.bin")).unwrap();
    assert!(catalog.list()[2].error.is_some());
    assert!(catalog.find(QUALITY_ID).is_err());
    std::fs::remove_dir_all(&quality).unwrap();
    std::fs::rename(r48("R48BZ").path(), &quality).unwrap();
    assert!(catalog.find(QUALITY_ID).is_err());
    assert!(catalog.find(BUNDLED_ID).is_ok());
    assert!(catalog.find(MEDIUM_ID).is_ok());
}

#[test]
fn flat_native_alignment_must_match_the_checked_directory() {
    use audivane_stems::model::check_model;
    for (arch, alignment, wrong) in [("R48B", 1024, 128), ("R48BZ", 128, 1024)] {
        let flat = r48(arch);
        let mut m = bundled::describe(flat.path()).unwrap();
        assert_eq!(m.id, BUNDLED_ID);
        assert_eq!(m.alignment, alignment);
        check_model(flat.path(), &m, false).unwrap();
        m.alignment = wrong;
        assert!(check_model(flat.path(), &m, false).is_err());
        m.alignment = 256;
        assert!(m.check().is_err());
    }
}

#[test]
fn native_slots_reject_swaps_and_legacy_formats() {
    let user = TempDir::new("user");
    for wrong in [r48("R48BZ"), r48("R48B"), native_header("plain"), bundle()] {
        let root = dual_root(wrong, r48("R48BZ"));
        let catalog = models(root.path(), user.path());
        assert!(catalog.find(BUNDLED_ID).is_err());
        assert!(catalog.find(MEDIUM_ID).is_ok());
    }
    let root = dual_root(r48("R48BZS"), r48("R48BZS"));
    let catalog = models(root.path(), user.path());
    assert!(catalog.find(MEDIUM_ID).is_err());
    std::fs::remove_dir_all(root.path().join("medium")).unwrap();
    let listed = catalog.list();
    assert!(listed[0].error.is_none());
    assert!(listed[1].error.is_some());
    assert_eq!(listed[1].id, MEDIUM_ID);
}

#[cfg(unix)]
#[test]
fn a_slot_replaced_by_a_link_is_refused_even_after_lookup() {
    use audivane_stems::model::check_model;
    let root = dual_root(r48("R48BZS"), r48("R48BZ"));
    let user = TempDir::new("user");
    let catalog = models(root.path(), user.path());
    let found = catalog.find(MEDIUM_ID).unwrap();
    let moved = root.path().join("moved");
    let slot = root.path().join("medium");
    std::fs::rename(&slot, &moved).unwrap();
    std::os::unix::fs::symlink(moved, slot).unwrap();
    assert!(catalog.find(MEDIUM_ID).is_err());
    assert!(check_model(&found.dir, &found.manifest, false).is_err());
    assert!(catalog.find(BUNDLED_ID).is_ok());
}

#[test]
#[ignore = "requires small and medium exports under AUDIVANE_STEMS_BUNDLED_DIR"]
fn dual_native_bundles_load_both_layouts() {
    check_native_layouts(&[BUNDLED_ID, MEDIUM_ID], 256);
}

#[test]
#[ignore = "requires a quality export under AUDIVANE_STEMS_BUNDLED_DIR"]
fn quality_native_bundle_loads_both_layouts() {
    check_native_layouts(&[QUALITY_ID], 1152);
}

fn check_native_layouts(ids: &[&str], model_frames: usize) {
    use audivane_protocol::ipc::StemsEngineKind;
    let catalog = Models::discover(None);
    for &id in ids {
        let found = catalog.find(id).unwrap();
        assert_eq!(found.manifest.id, id);
        for layout in [StemsLayout::Four, StemsLayout::Six] {
            let want = Want {
                layout,
                ..Want::default()
            };
            let stage = load_stage(&found.dir, &found.manifest, 48_000, &want).unwrap();
            assert_eq!(stage.engine.kind, StemsEngineKind::Native);
            assert_eq!(stage.stems, layout.stems());
            assert_eq!(stage.model_frames, model_frames);
        }
    }
}

#[test]
fn native_bundles_are_read_only_and_report_their_real_layouts_and_precision() {
    use audivane_protocol::ipc::StemsPrecision;
    use audivane_stems::host::{Steps, plan_for};
    use audivane_stems::model::{Plan, Threads};
    for (b, kind, name, six) in [
        (native_header("none"), "r45", bundled::NAME, false),
        (native_header("plain"), "r45", bundled::NAME, true),
        (native_header("gated"), "r45", bundled::NAME, true),
        (r48("R48BZS"), "r48", "Audivane Stems 1.0 Small", true),
        (r48("R48BZ"), "r48", "Audivane Stems 1.0 Medium", true),
    ] {
        let user = TempDir::new("import-root");
        let catalog = models(b.path(), user.path());
        let m = catalog.find(BUNDLED_ID).unwrap().manifest;
        let mut layouts = vec![StemsLayout::Four];
        if six {
            layouts.push(StemsLayout::Six);
        }
        let info = &catalog.list()[0];
        assert_eq!(info.stage1, kind);
        assert_eq!(info.name, name);
        assert_eq!(info.layouts, layouts);
        assert_eq!(m.layouts(), layouts);
        for layout in layouts {
            assert_eq!(m.layout_stems(layout), layout.stems());
            assert!(!m.uses_partition(layout));
        }
        assert_eq!((m.sample_rate, m.hop, m.alignment), (44_100, 128, 128));
        for precision in [
            StemsPrecision::Efficient,
            StemsPrecision::Full,
            StemsPrecision::Auto,
        ] {
            let (plan, reason) = plan_for(
                &m,
                Ok(()),
                precision,
                Steps {
                    split: true,
                    wait: true,
                },
                8,
            );
            assert_eq!(plan, Plan::native(StemsPrecision::Full, Threads::One));
            assert_eq!(reason.is_some(), precision == StemsPrecision::Efficient);
        }
        assert!(import::import_dir(b.path(), user.path(), &|_| {}).is_err());
        assert!(serde_json::from_value::<Stage1>(serde_json::json!({"kind": kind})).is_err());
        // A checked directory alone does not authorize a malformed architecture.
        assert!(load_stage(b.path(), &m, 48_000, &Want::default()).is_err());
    }
}

#[test]
fn native_bundles_reject_mixed_formats_and_inconsistent_directories() {
    let b = native_header("gated");
    let path = b.path().join(SUMS_FILE);
    let sums = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!("{sums}{}  independent.json\n", "0".repeat(64)),
    )
    .unwrap();
    assert!(
        bundled::describe(b.path())
            .unwrap_err()
            .contains("ambiguous")
    );
    let (json, _) = sums.split_once('\n').unwrap();
    std::fs::write(&path, format!("{json}\n{}  weights.bin\n", "0".repeat(64))).unwrap();
    assert!(
        bundled::describe(b.path())
            .unwrap_err()
            .contains("disagree")
    );
    std::fs::write(&path, sums).unwrap();
    std::fs::write(b.path().join("weights.bin"), [0u8; 8]).unwrap();
    assert!(bundled::describe(b.path()).unwrap_err().contains("size"));
}

#[test]
fn native_bundles_check_both_files_again_at_load() {
    use audivane_stems::model::check_model;
    for file in ["model.json", "weights.bin"] {
        let b = native_header("gated");
        let m = bundled::describe(b.path()).unwrap();
        let path = b.path().join(file);
        let mut data = std::fs::read(&path).unwrap();
        data[0] ^= 1;
        std::fs::write(path, data).unwrap();
        let err = check_model(b.path(), &m, false).err().unwrap();
        assert!(err.contains(file), "{err}");
    }
    let b = native_header("gated");
    std::fs::write(b.path().join(SUMS_FILE), "0".repeat(64) + "  model.json\n").unwrap();
    assert!(
        bundled::describe(b.path())
            .unwrap_err()
            .contains("weights.bin")
    );
}

#[test]
#[ignore = "requires an exported six-stem fixture with SHA256SUMS in AUDIVANE_STEMS_BUNDLED_DIR"]
fn native_bundle_plays_both_layouts_aligned_to_the_export() {
    use audivane_protocol::ipc::{StemsEngineKind, StemsPrecision};
    use audivane_stems::model::{Separator, check_model};
    use audivane_stems::tensor::HOP;
    const WIDTH: usize = 2 * HOP;
    let catalog = Models::discover(None);
    let f = catalog.find(BUNDLED_ID).unwrap();
    assert!(matches!(f.manifest.stage1, Stage1::R45 | Stage1::R48));
    let samples = |file| {
        std::fs::read(f.dir.join(file))
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect::<Vec<_>>()
    };
    let input = samples("input.f32");
    let expected = samples("expected.f32");
    assert_eq!(expected.len(), input.len() * 6);
    let stereo: Vec<_> = input
        .as_chunks::<WIDTH>()
        .0
        .iter()
        .flat_map(|x| (0..HOP).flat_map(move |i| [x[i], x[HOP + i]]))
        .collect();
    let checked = check_model(&f.dir, &f.manifest, false).unwrap();
    for layout in [StemsLayout::Four, StemsLayout::Six] {
        let want = Want {
            layout,
            ..Want::default()
        };
        let stage = load_stage(&f.dir, &f.manifest, 48_000, &want).unwrap();
        assert_eq!(stage.stems, layout.stems());
        assert_eq!(stage.engine.kind, StemsEngineKind::Native);
        assert_eq!(stage.engine.precision, StemsPrecision::Full);
        let delay = f.manifest.alignment as usize;
        assert_eq!(stage.model_frames, delay + HOP);
        let plan = stage.plan;
        drop(stage);
        // Exercise both public construction routes, including the existing
        // six-output first stage given to a four-stem separator.
        let stage1 = audivane_stems::model::build_stage1(&checked, plan).unwrap();
        let mut sep = Separator::with_stage1(&checked, layout, stage1).unwrap();
        for block in stereo.chunks(2 * 991) {
            sep.push(block).unwrap();
        }
        let n = layout.stems().len();
        assert_eq!(sep.ready().len(), (input.len() - 2 * delay) * n);
        for stem in 0..n {
            let mut signal = 0.;
            let mut error = 0.;
            for (t, frame) in sep.ready().chunks_exact(n * 2).enumerate() {
                for ch in 0..2 {
                    let k = (((t + delay) / HOP) * 6 + stem) * WIDTH + ch * HOP + t % HOP;
                    let mut target = expected[k];
                    if n == 4 && stem == 3 {
                        target += expected[k + WIDTH] + expected[k + 2 * WIDTH];
                    }
                    signal += f64::from(target).powi(2);
                    error += f64::from(target - frame[2 * stem + ch]).powi(2);
                }
            }
            assert!(
                signal > 0. && error < signal * 1e-9,
                "{layout:?} stem {stem}: signal {signal}, error {error}"
            );
        }
        // Reuse a dirty real engine. The final partial hop needs future
        // silence even for streams that do not fill a complete batch.
        let mut pipe = audivane_stems::pipeline::Pipeline::new(sep, 44_100);
        let src = &stereo[..2 * 2051];
        for rate in [44_100, 48_000] {
            pipe.reset(rate);
            let mut rendered = Vec::new();
            for chunk in src.chunks(2 * 521) {
                pipe.push(chunk, &mut rendered).unwrap();
            }
            pipe.finish(&mut rendered).unwrap();
            assert_eq!(rendered.len(), src.len() * n);
            let mut padded = Vec::new();
            pipe.push(src, &mut padded).unwrap();
            pipe.push(&vec![0.; 2 * pipe.lag_frames()], &mut padded)
                .unwrap();
            let reference = &padded[..rendered.len()];
            let energy: f64 = reference.iter().map(|v| f64::from(*v).powi(2)).sum();
            let error: f64 = rendered
                .iter()
                .zip(reference)
                .map(|(a, b)| f64::from(a - b).powi(2))
                .sum();
            assert!(
                energy > 0. && error < energy * 1e-9,
                "{layout:?} {rate} Hz EOF energy {energy}, error {error}"
            );
        }
    }
}

#[test]
fn quality_delay_aligns_wet_audio_through_reset_and_eof() {
    use audivane_protocol::ipc::{StemsEngineKind, StemsPrecision};
    use audivane_stems::host;
    use audivane_stems::model::{EngineInfo, Separator, Stage1Engine, check_model};
    use audivane_stems::pipeline::Pipeline;

    // Predictable first stem with the same raw delay as R48B. Exercise
    // alignment even on builders without the exported weights.
    struct Delayed(Vec<f32>);
    impl Stage1Engine for Delayed {
        fn step(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String> {
            if input[0] == 0.875 {
                return Err("synthetic end-of-stream failure".into());
            }
            out.fill(0.);
            out[..input.len()].copy_from_slice(&self.0[..input.len()]);
            self.0.rotate_left(input.len());
            let start = self.0.len() - input.len();
            self.0[start..].copy_from_slice(input);
            Ok(())
        }
        fn reset(&mut self) {
            self.0.fill(0.);
        }
        fn threads(&self) -> usize {
            1
        }
        fn describe(&self) -> EngineInfo {
            EngineInfo {
                kind: StemsEngineKind::Native,
                precision: StemsPrecision::Full,
                threads: 1,
            }
        }
    }

    let flat = r48("R48B");
    let m = bundled::describe(flat.path()).unwrap();
    let checked = check_model(flat.path(), &m, false).unwrap();
    for layout in [StemsLayout::Four, StemsLayout::Six] {
        let delayed = Box::new(Delayed(vec![0.; 2 * 1024]));
        let sep = Separator::with_stage1(&checked, layout, delayed).unwrap();
        let mut pipe = Pipeline::new(sep, 44_100);
        let stride = pipe.stems() * 2;
        // This short input reaches the engine only when finish pads the hop.
        let mut prior = vec![0.125; stride];
        pipe.push(&[0.875, 0.], &mut prior).unwrap();
        assert!(pipe.finish(&mut prior).is_err());
        pipe.finish(&mut prior).unwrap();
        assert_eq!(prior, vec![0.125; stride]);
        for rate in [44_100, 48_000] {
            let mut discarded = Vec::new();
            pipe.push(&vec![0.5; 2 * 1729], &mut discarded).unwrap();
            pipe.reset(rate);
            assert_eq!(pipe.lag_frames(), host::lag_frames(rate, 1152));
            for n in [1, 127, 1024, 1152, 4321] {
                let mut src = vec![0.; n * 2];
                src[0] = 0.5;
                src[2 * n - 1] = -0.5;
                let mut wet = Vec::new();
                for block in src.chunks(2 * 211) {
                    pipe.push(block, &mut wet).unwrap();
                }
                if rate == 44_100 {
                    assert_eq!(wet.len(), (n / 128).saturating_sub(8) * 128 * stride);
                }
                pipe.finish(&mut wet).unwrap();
                pipe.finish(&mut wet).unwrap();
                assert_eq!(wet.len(), n * stride);
                assert!(wet[0] > 0.4 && wet[(n - 1) * stride + 1] < -0.4);
                if rate == 44_100 {
                    for (dry, frame) in src.as_chunks::<2>().0.iter().zip(wet.chunks_exact(stride))
                    {
                        assert_eq!(dry, &frame[..2]);
                    }
                }
                let mut padded = Vec::new();
                src.resize(2 * (n + pipe.lag_frames()), 0.);
                pipe.push(&src, &mut padded).unwrap();
                assert_eq!(wet, padded[..wet.len()]);
                pipe.reset(rate);
            }
        }
    }
}

#[test]
fn native_import_checks_memory_before_staging() {
    let src = r48("R48BZS");
    let root = TempDir::new("native-root");
    let stage = import::new_stage(root.path()).unwrap();
    let estimate = import::estimate_memory(src.path()).unwrap();
    assert_eq!(
        estimate.graph_bytes,
        ["model.json", "weights.bin", SUMS_FILE]
            .iter()
            .map(|file| std::fs::metadata(src.path().join(file)).unwrap().len())
            .sum::<u64>()
    );
    assert!(import::check_memory_with(src.path(), Some(1)).is_err());
    let error = import::check_into_available(src.path(), &stage, root.path(), &|_| {}, Some(1))
        .unwrap_err();
    assert!(error.contains("memory"), "{error}");
    assert!(!stage.exists());
}

#[test]
fn native_import_rejects_invalid_exports_and_cleans_staging() {
    let root = TempDir::new("native-root");
    let refuse = |src: &TempDir, reason: &str| {
        let error = import::import_dir(src.path(), root.path(), &|_| {}).unwrap_err();
        assert!(error.contains(reason), "{error} (expected {reason})");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    };
    refuse(&native_header("plain"), "1.0");
    refuse(&r48("R48BZS"), "carrier");
    for marker in [MANIFEST_FILE, "independent.json"] {
        let src = r48("R48BZ");
        std::fs::write(src.path().join(marker), "{}").unwrap();
        refuse(&src, "mixing");
    }
    for file in ["model.json", "weights.bin", SUMS_FILE] {
        let src = r48("R48BZ");
        std::fs::remove_file(src.path().join(file)).unwrap();
        refuse(&src, file);
    }
    for file in ["model.json", "weights.bin"] {
        let src = r48("R48B");
        let path = src.path().join(file);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(path, bytes).unwrap();
        refuse(&src, SUMS_FILE);
    }
    for entry in ["model.json", "../weights.bin", "extra.json"] {
        let src = r48("R48BZ");
        let path = src.path().join(SUMS_FILE);
        let sums = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, sums.replace("weights.bin", entry)).unwrap();
        refuse(
            &src,
            if entry.starts_with('.') {
                "path"
            } else {
                SUMS_FILE
            },
        );
    }
    let src = r48("R48B");
    std::fs::File::create(src.path().join("weights.bin"))
        .unwrap()
        .set_len((36 << 20) + 1)
        .unwrap();
    refuse(&src, "weights.bin");
}

#[cfg(unix)]
#[test]
fn native_import_never_follows_package_links() {
    let root = TempDir::new("native-root");
    for file in ["model.json", "weights.bin", SUMS_FILE] {
        let src = r48("R48BZ");
        let path = src.path().join(file);
        let other = src.path().join("link-target");
        std::fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(other, path).unwrap();
        let error = import::import_dir(src.path(), root.path(), &|_| {}).unwrap_err();
        assert!(error.contains(file), "{error}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

#[test]
#[ignore = "requires local long-small, long-medium and long-quality exports under target/r48"]
fn native_import_restarts_loads_and_removes_each_tier() {
    use audivane_protocol::ipc::StemsEngineKind;
    let exports = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/r48");
    let user = TempDir::new("native-root");
    let mut ids = std::collections::BTreeSet::new();
    for (tier, alignment) in [("Small", 128), ("Medium", 128), ("Quality", 1024)] {
        let src = exports.join(format!("long-{}", tier.to_lowercase()));
        let m = import::import_dir(&src, user.path(), &|_| {}).unwrap();
        assert!(ids.insert(m.id.clone()));
        assert!(!bundled::is_bundled_id(&m.id));
        assert_eq!(m.name, format!("Audivane Stems 1.0 {tier}"));
        assert_eq!(m.alignment, alignment);
        assert_eq!(m.stage1, Stage1::R48);
        assert!(
            import::import_dir(&src, user.path(), &|_| {})
                .unwrap_err()
                .contains("already installed")
        );
        let catalog = models(&src, user.path());
        let listed = catalog.list();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].bundled);
        assert!(!listed[1].bundled);
        assert_eq!(listed[1].id, m.id);
        assert!(listed[1].error.is_none());
        let found = catalog.find(&m.id).unwrap();
        assert_eq!(found.manifest, m);
        assert_eq!(std::fs::read_dir(&found.dir).unwrap().count(), 4);
        for layout in [StemsLayout::Four, StemsLayout::Six] {
            let stage = load_stage(
                &found.dir,
                &found.manifest,
                48_000,
                &Want {
                    layout,
                    ..Want::default()
                },
            )
            .unwrap();
            assert_eq!(stage.engine.kind, StemsEngineKind::Native);
            assert_eq!(stage.stems, layout.stems());
        }
        let path = found.dir.join("weights.bin");
        let mut weights = std::fs::read(&path).unwrap();
        weights[0] ^= 1;
        std::fs::write(path, weights).unwrap();
        assert!(load_stage(&found.dir, &found.manifest, 48_000, &Want::default()).is_err());
        assert!(catalog.remove(BUNDLED_ID).is_err());
        catalog.remove(&m.id).unwrap();
        assert!(catalog.find(&m.id).is_err());
        assert_eq!(std::fs::read_dir(user.path()).unwrap().count(), 0);
    }
}

#[test]
fn native_import_damaged_files_stay_listed_for_removal() {
    use audivane_stems::model::sha256_hex;
    let user = TempDir::new("native-root");
    let catalog = Models {
        user: Some(user.path().to_owned()),
        bundled: None,
    };
    for file in ["model.json", "weights.bin", SUMS_FILE] {
        for missing in [true, false] {
            let src = r48("R48BZS");
            let sums = std::fs::read(src.path().join(SUMS_FILE)).unwrap();
            let record = serde_json::json!({
                "native_r48_sums": {"sha256": sha256_hex(&sums), "bytes": sums.len()}
            });
            let hashes: String = std::str::from_utf8(&sums)
                .unwrap()
                .lines()
                .map(|line| &line[..64])
                .collect();
            let id = &format!("r48-{}", &sha256_hex(hashes.as_bytes())[..24]);
            let dir = user.path().join(id);
            std::fs::rename(src.path(), &dir).unwrap();
            std::fs::write(dir.join(MANIFEST_FILE), record.to_string()).unwrap();
            assert!(catalog.find(id).is_ok());
            if missing {
                std::fs::remove_file(dir.join(file)).unwrap();
            } else {
                std::fs::write(dir.join(file), [0]).unwrap();
            }
            assert!(catalog.find(id).is_err());
            let rows = catalog.list();
            assert_eq!(rows.len(), 1);
            assert_eq!(&rows[0].id, id);
            assert!(!rows[0].bundled);
            assert!(rows[0].error.is_some());
            catalog.remove(id).unwrap();
            assert!(!dir.exists());
        }
    }
}

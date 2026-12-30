//! Importing a native or ONNX model from a folder.
//!
//! A native Audivane Stems 1.0 export has a tensor directory, weights and
//! checksums. Only those three files are staged and validated.
//!
//! ONNX: an Audivane stems package (`independent.json` with the
//! combined graph and/or `split/split.json` with the specialist and merge
//! graphs, optionally `partition.onnx` for six stems), or a folder with a
//! `stems-model.json` manifest. Only `.onnx` and `.json` files are read;
//! other files (scripts, checkpoints, archives) are ignored and never run.
//! The importer writes the canonical manifest itself, copies the graphs
//! into a staging folder, reads the copy (hashes, the static graph walk
//! that keeps parsing bounded, the input and output shapes the manifest
//! wires, and whether the native engine recognises it), then renames it
//! into place. Nothing runs the model: it plays at once, and the stage's
//! runtime guard turns it off if it fails, returns invalid output or is
//! too slow.

use crate::bundled::{self, DIRECTORY, PAYLOAD, SUMS_FILE};
use crate::manifest::{
    FileEntry, MANIFEST_FILE, Manifest, Specialist, Stage1, Stage2, StatePair, check_id,
    check_rel_path,
};
use crate::model::{check_model_with, sha256_hex};
use crate::onnx_check::{self, MAX_FILE_BYTES, MAX_MODEL_BYTES};
use crate::safe_fs;
use crate::tensor;
use audivane_protocol::ipc::{STEMS_MANIFEST_SCHEMA, StemName, StemsLayout};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Largest JSON description read.
const MAX_JSON_BYTES: u64 = 4 << 20;

/// Memory an import and its loaded model need, from the graph files'
/// metadata before any graph is read ([`audivane_platform::memory`]).
///
/// - Early estimate: the pre-read gate and the web gateway's upload-start
///   gate allow twice the graph bytes plus 16 MiB for the import and three
///   times the graph bytes plus 16 MiB for the loaded model, calibrated from
///   measurements on the bundled model (47,000,324 bytes of graphs: 135.5 MB
///   peak loaded at Full precision, 115.2 MB Efficient and 112.0 MB on tract).
///   It is a cheap early refusal before any graph is read; the per-graph gate
///   is the real bound.
/// - Per-graph gate: `wire::check` walks each graph's encoding and returns the
///   bytes it would decode to (four times the file plus 64 MiB is only its
///   refusal limit). Before each graph is decoded, its actual cost is added to
///   the costs of the graphs kept decoded so far, the raw bytes of the largest
///   graph (the copy allowance), and the loaded-model estimate.
/// - Final gate: after the shape check, the actual decoded total, copy,
///   loaded-model estimate, state and activation sizes are checked together.
///   Import and loaded model are added because the import runs beside an
///   engine that may hold a model and the new model can be loaded afterwards.
pub use audivane_platform::memory::{MemoryEstimate, available_memory};

/// The graph files the import in `src` will read, from its small JSON
/// descriptions and the directory layout alone (no graph bytes are read).
/// `None` when the description is absent or unreadable, so the normal import
/// reports the problem before reading a graph.
fn graph_paths(src: &Path) -> Option<Vec<String>> {
    if present(src, MANIFEST_FILE) {
        let v = read_json(src, MANIFEST_FILE).ok()?;
        let m: Manifest = serde_json::from_value(v).ok()?;
        return Some(graph_files(&m));
    }
    if !present(src, "independent.json") {
        return None;
    }
    // Parsed like describe_package does before it reaches a graph.
    let _ = read_json(src, "independent.json").ok()?;
    let mut files = Vec::new();
    if present(src, "split/split.json") {
        let sj = read_json(src, "split/split.json").ok()?;
        let states = sj["states"].as_object()?;
        for name in states.keys() {
            files.push(format!("split/{name}.onnx"));
        }
        files.push("split/merge.onnx".into());
    } else {
        files.push("independent.onnx".into());
    }
    if present(src, "partition.onnx") {
        files.push("partition.onnx".into());
    }
    Some(files)
}

/// Estimate the memory importing and loading `src` needs from the sizes
/// of native package files or ONNX graphs, without reading the weights.
pub fn estimate_memory(src: &Path) -> Option<MemoryEstimate> {
    if native_source(src) {
        let sizes = native_sizes(src).ok()?;
        return audivane_platform::memory::estimate(&sizes);
    }
    let paths = graph_paths(src)?;
    let mut sizes = Vec::with_capacity(paths.len());
    for rel in paths {
        if let Ok(len) = safe_fs::file_len(src, &rel) {
            sizes.push(len);
        }
    }
    audivane_platform::memory::estimate(&sizes)
}

/// Refuse a model when its estimated import plus loaded-model memory does not
/// fit the available memory with a safety margin (a quarter kept free).
pub fn check_memory(src: &Path) -> Result<(), String> {
    check_memory_with(src, available_memory())
}

/// [`check_memory`] with the available memory given (tests). No refusal when
/// either side cannot be estimated/read.
pub fn check_memory_with(src: &Path, available: Option<u64>) -> Result<(), String> {
    let Some(est) = estimate_memory(src) else {
        return Ok(());
    };
    audivane_platform::memory::check(est.total_bytes, available)
}

/// The bytes of the state vectors a model keeps while it plays: every
/// specialist's states and context inputs, the combined graph's states and
/// the partition's state, `f32`.
fn state_bytes(m: &Manifest) -> u64 {
    fn values(shape: &[usize]) -> u64 {
        shape.iter().fold(1u64, |a, &d| a.saturating_mul(d as u64))
    }
    let mut total = 0u64;
    match &m.stage1 {
        Stage1::R45 | Stage1::R48 => {} // Bundled only.
        Stage1::Combined { states, .. } => {
            for s in states {
                total = total.saturating_add(values(&s.shape));
            }
        }
        Stage1::Split { specialists, .. } => {
            for sp in specialists {
                for s in &sp.states {
                    total = total.saturating_add(values(&s.shape));
                }
                for c in &sp.context {
                    if let Some((_, s)) = crate::manifest::context_source(specialists, c) {
                        total = total.saturating_add(values(&s.shape));
                    }
                }
            }
        }
    }
    if let Some(p) = &m.stage2 {
        total = total.saturating_add(values(&p.state_shape));
    }
    total.saturating_mul(4)
}

/// Whether something is at `rel` (a link counts, so reading it reports
/// the link rather than the file seeming absent).
fn present(dir: &Path, rel: &str) -> bool {
    let p = dir.join(rel);
    p.exists() || std::fs::symlink_metadata(&p).is_ok()
}

/// Read the JSON file `rel` inside `dir` (through plain folders only).
pub(crate) fn read_json(dir: &Path, rel: &str) -> Result<Value, String> {
    let bytes = safe_fs::read(dir, rel, MAX_JSON_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{rel}: {e}"))
}

fn str_list(v: &Value, what: &str) -> Result<Vec<String>, String> {
    v.as_array()
        .ok_or_else(|| format!("{what}: not a list"))?
        .iter()
        .map(|s| {
            s.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("{what}: not text"))
        })
        .collect()
}

fn stem(s: &str) -> Result<StemName, String> {
    StemName::parse(s).ok_or_else(|| format!("unknown stem {s:?}"))
}

/// A graph's input shapes (checked), by name.
fn graph_inputs(dir: &Path, file: &str, fix_t: bool) -> Result<onnx_check::GraphInfo, String> {
    let bytes = safe_fs::read(dir, file, MAX_FILE_BYTES)?;
    let mut fixed = BTreeMap::new();
    if fix_t {
        fixed.insert("T".to_string(), 1);
    }
    Ok(onnx_check::check_graph(&bytes, file, &fixed)?.1)
}

fn state_pairs(
    info: &onnx_check::GraphInfo,
    names: &[String],
    file: &str,
) -> Result<Vec<StatePair>, String> {
    names
        .iter()
        .map(|n| {
            let shape = info
                .input(n)
                .ok_or_else(|| format!("{file}: no state input {n}"))?
                .to_vec();
            Ok(StatePair {
                input: n.clone(),
                output: format!("next_{n}"),
                shape,
            })
        })
        .collect()
}

/// The channels of `file`'s audio input `name` (`[1, channels, hop]`).
fn channels(info: &onnx_check::GraphInfo, name: &str, file: &str) -> Result<u32, String> {
    match info.input(name) {
        Some([1, c, _]) => u32::try_from(*c).map_err(|_| format!("{file}: audio input")),
        _ => Err(format!(
            "{file}: audio input {name} is not [1, channels, hop]"
        )),
    }
}

/// Describe an Audivane stems package (Round 3 or later) as a manifest
/// (without hashes, id or timing): the stems from the host contract, the
/// specialists from `split/split.json` (each it lists states for, in the
/// order of their first stem; a specialist makes the stems its `stems`
/// entry lists, or else the stem it is named after, and takes the other
/// specialists' states its `context` entry lists) and the channels
/// from the first graph's audio input.
pub(crate) fn describe_package(dir: &Path) -> Result<Manifest, String> {
    describe_package_with(dir, &|rel| present(dir, rel))
}

/// [`describe_package`] with the optional parts (`split/split.json`,
/// `partition.onnx`) chosen by `has` (a bundle: what its sums list).
pub(crate) fn describe_package_with(
    dir: &Path,
    has: &dyn Fn(&str) -> bool,
) -> Result<Manifest, String> {
    let ind = read_json(dir, "independent.json")?;
    let schema = ind["schema"].as_str().unwrap_or_default();
    if !schema.starts_with("audivane-stems-") {
        return Err(format!("independent.json: unknown schema {schema:?}"));
    }
    let hc = &ind["host_contract"];
    let rate = hc["sample_rate"]
        .as_u64()
        .ok_or("host_contract.sample_rate")? as u32;
    let hop = hc["hop_samples"]
        .as_u64()
        .ok_or("host_contract.hop_samples")? as u32;
    let alignment = ind["export_report"]["architecture"]["graph_alignment_samples"]
        .as_u64()
        .unwrap_or(u64::from(hop)) as u32;
    let order = str_list(&hc["source_order"], "host_contract.source_order")?;
    let stems = order
        .iter()
        .map(|s| stem(s))
        .collect::<Result<Vec<_>, _>>()?;
    let residual = hc["residual"]
        .as_str()
        .and_then(|r| r.split_whitespace().next())
        .ok_or("host_contract.residual")?;
    let residual = stem(residual)?;
    let iface = &ind["interface"];
    let audio_in = str_list(&iface["input_names"], "interface.input_names")?
        .into_iter()
        .next()
        .ok_or("no audio input")?;
    let audio_out = str_list(&iface["output_names"], "interface.output_names")?
        .into_iter()
        .next()
        .ok_or("no audio output")?;
    let mut channels_in = None;
    let stage1 = if has("split/split.json") {
        let sj = read_json(dir, "split/split.json")?;
        let states = sj["states"].as_object().ok_or("split.json: states")?;
        let frontier = sj["frontier"].as_object().ok_or("split.json: frontier")?;
        let merge_inputs = str_list(&sj["merge_inputs"], "split.json: merge_inputs")?;
        let lists = sj.get("stems").and_then(Value::as_object);
        let contexts = sj.get("context").and_then(Value::as_object);
        // Each specialist's stems, at the position of its first stem.
        let mut order = Vec::with_capacity(states.len());
        for k in states.keys() {
            let own = match lists.and_then(|l| l.get(k)) {
                Some(v) => str_list(v, "split.json: stems")?
                    .iter()
                    .map(|s| stem(s))
                    .collect::<Result<Vec<_>, _>>()?,
                None => vec![stem(k).map_err(|_| {
                    format!("split.json: specialist {k:?} lists no stems and is not a stem")
                })?],
            };
            let at = own
                .iter()
                .map(|s| stems.iter().position(|x| x == s))
                .collect::<Option<Vec<_>>>()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    format!(
                        "split.json: specialist {k:?} makes a stem not in host_contract.source_order"
                    )
                })?;
            order.push((at[0], k, own));
        }
        order.sort_by_key(|o| o.0);
        let mut specialists = Vec::new();
        // In the stems' order (the first runs on the coordinator).
        for (_, name, own) in order {
            let st = &states[name];
            let file = format!("split/{name}.onnx");
            let info = graph_inputs(dir, &file, false)?;
            channels_in.get_or_insert(channels(&info, &audio_in, &file)?);
            let st = str_list(st, "split.json: states")?;
            let outputs = str_list(
                frontier.get(name).ok_or("split.json: frontier")?,
                "split.json: frontier",
            )?;
            let context = match contexts.and_then(|c| c.get(name)) {
                Some(v) => str_list(v, "split.json: context")?,
                None => Vec::new(),
            };
            specialists.push(Specialist {
                name: name.to_string(),
                stems: own,
                states: state_pairs(&info, &st, &file)?,
                context,
                file,
                outputs,
            });
        }
        Stage1::Split {
            specialists,
            merge: "split/merge.onnx".into(),
            merge_inputs,
        }
    } else {
        let file = "independent.onnx".to_string();
        let info = graph_inputs(dir, &file, false)?;
        channels_in = Some(channels(&info, &audio_in, &file)?);
        let names = str_list(&iface["state_names"], "interface.state_names")?;
        Stage1::Combined {
            states: state_pairs(&info, &names, &file)?,
            file,
        }
    };
    let stage2 = if has("partition.onnx") {
        let file = "partition.onnx".to_string();
        let info = graph_inputs(dir, &file, true)?;
        let state_shape = info
            .input("h")
            .ok_or("partition.onnx: no state input h")?
            .to_vec();
        Some(Stage2 {
            file,
            input: residual,
            outputs: vec![StemName::Guitar, StemName::Piano, residual],
            state_shape,
        })
    } else {
        None
    };
    let status = ind["status"].as_str().unwrap_or("Stem separation model");
    let upstream = ind["upstream"]["repository"].as_str().unwrap_or("unknown");
    let released = ind["released_weights_used"].as_bool();
    let mut notice = format!("{status}. Architecture: {upstream}.");
    if released == Some(false) {
        notice.push_str(" Not upstream released weights.");
    }
    notice.push_str(
        " Check the model's licence before use; the weights are never shared by Audivane.",
    );
    let mut m = Manifest {
        schema: STEMS_MANIFEST_SCHEMA.into(),
        id: String::new(),
        name: String::new(),
        notice,
        sample_rate: rate,
        channels: channels_in.ok_or("split.json: no specialist for any stem")?,
        hop,
        alignment,
        audio_in,
        audio_out,
        stems,
        residual,
        stage1,
        stage2,
        files: BTreeMap::new(),
    };
    m.name = match m.layouts().as_slice() {
        [StemsLayout::Four, StemsLayout::Six] => "Stems (four or six stems)",
        [StemsLayout::Six] => "Stems (six stems)",
        _ => "Stems (four stems)",
    }
    .into();
    Ok(m)
}

/// The graph files a manifest uses.
pub fn graph_files(m: &Manifest) -> Vec<String> {
    let mut v = Vec::new();
    match &m.stage1 {
        Stage1::R45 | Stage1::R48 => {}
        Stage1::Combined { file, .. } => v.push(file.clone()),
        Stage1::Split {
            specialists, merge, ..
        } => {
            v.extend(specialists.iter().map(|s| s.file.clone()));
            v.push(merge.clone());
        }
    }
    if let Some(p) = &m.stage2 {
        v.push(p.file.clone());
    }
    v
}

const NATIVE_FILES: [(&str, u64); 3] = [
    (SUMS_FILE, bundled::MAX_NATIVE_SUMS),
    (DIRECTORY, tensor::MAX_DIRECTORY),
    (PAYLOAD, tensor::MAX_PAYLOAD),
];

fn native_source(src: &Path) -> bool {
    !present(src, MANIFEST_FILE)
        && !present(src, "independent.json")
        && (present(src, DIRECTORY) || present(src, PAYLOAD))
}

fn native_sizes(src: &Path) -> Result<[u64; 3], String> {
    let mut sizes = [0; 3];
    for ((name, limit), size) in NATIVE_FILES.into_iter().zip(&mut sizes) {
        *size = safe_fs::file_len(src, name)?;
        if *size == 0 || *size > limit {
            return Err(format!("{name}: expected 1 to {limit} bytes"));
        }
    }
    Ok(sizes)
}

fn check_native_into(
    src: &Path,
    stage: &Path,
    root: &Path,
    progress: Progress,
    available: Option<u64>,
) -> Result<Manifest, String> {
    let sizes = native_sizes(src)?;
    if let Some(est) = audivane_platform::memory::estimate(&sizes) {
        audivane_platform::memory::check(est.total_bytes, available)?;
    }
    std::fs::create_dir(stage).map_err(|e| format!("cannot create the staging folder ({e})"))?;
    progress("copying the native model");
    for ((name, _), size) in NATIVE_FILES.into_iter().zip(sizes) {
        // Bind the read to the size admitted above even if the source changes.
        let bytes = safe_fs::read(src, name, size)?;
        if bytes.len() as u64 != size {
            return Err(format!("{name}: changed during import"));
        }
        std::fs::write(stage.join(name), bytes).map_err(|e| format!("copy {name}: {e}"))?;
    }
    progress("checking native checksums and tensor layout");
    let m = bundled::managed_native(stage)?;
    if NATIVE_FILES
        .iter()
        .zip(sizes)
        .any(|((name, _), size)| m.files[*name].bytes != size)
    {
        return Err("native model size changed during import".into());
    }
    check_installable(&m, root)?;
    let bundle = bundled::read_native(stage, &m)?;
    // Construction checks every tensor name, shape and value without inference.
    tensor::TensorEngine::load(&bundle.directory, &bundle.payload)?;
    Ok(m)
}

/// What an import reports while it runs.
pub type Progress<'a> = &'a dyn Fn(&str);

/// Import the model in `src` into `root` (one folder per model). Returns
/// the installed manifest.
pub fn import_dir(src: &Path, root: &Path, progress: Progress) -> Result<Manifest, String> {
    check_memory(src)?;
    let stage = new_stage(root)?;
    let res = check_into(src, &stage, root, progress).and_then(|m| install(&stage, root, m));
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    res
}

/// A fresh staging folder name inside `root` (created by [`check_into`]).
pub fn new_stage(root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("cannot create the model folder ({e})"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    Ok(root.join(format!(".import-{}-{nonce}", crate::process_id())))
}

/// Read the model in `src`, copy its graphs into `stage` and read the copy
/// (graphs and the interface the manifest wires). Returns the manifest to
/// install; nothing is written outside `stage`. Each graph is read once,
/// through plain folders only ([`safe_fs`]), and the bytes hashed are the
/// bytes staged.
pub fn check_into(
    src: &Path,
    stage: &Path,
    root: &Path,
    progress: Progress,
) -> Result<Manifest, String> {
    check_into_available(src, stage, root, progress, available_memory())
}

/// [`check_into`] with the available memory given (tests).
pub fn check_into_available(
    src: &Path,
    stage: &Path,
    root: &Path,
    progress: Progress,
    available: Option<u64>,
) -> Result<Manifest, String> {
    progress("reading the model description");
    if native_source(src) {
        return check_native_into(src, stage, root, progress, available);
    }
    if present(src, DIRECTORY) && present(src, PAYLOAD) {
        return Err("choose one model folder without mixing native and ONNX files".into());
    }
    let mut m = if present(src, MANIFEST_FILE) {
        let v = read_json(src, MANIFEST_FILE)?;
        let m: Manifest = serde_json::from_value(v).map_err(|e| format!("{MANIFEST_FILE}: {e}"))?;
        m
    } else if present(src, "independent.json") {
        describe_package(src)?
    } else {
        return Err(
            "choose one Audivane Stems 1.0 folder with model.json, weights.bin and SHA256SUMS, or an ONNX folder with independent.json or stems-model.json"
                .into(),
        );
    };
    let files = graph_files(&m);
    for f in &files {
        check_rel_path(f)?;
        if !f.ends_with(".onnx") {
            return Err(format!("{f}: only .onnx graphs are accepted"));
        }
    }
    std::fs::create_dir(stage).map_err(|e| format!("cannot create the staging folder ({e})"))?;
    progress("copying and hashing the graphs");
    let mut entries = BTreeMap::new();
    let mut total = 0u64;
    for f in &files {
        let bytes = safe_fs::read(src, f, MAX_FILE_BYTES)?;
        let len = bytes.len() as u64;
        total += len;
        if total > MAX_MODEL_BYTES {
            return Err(format!("model larger than {} MB", MAX_MODEL_BYTES >> 20));
        }
        let sum = sha256_hex(&bytes);
        if let Some(e) = m.files.get(f)
            && (e.sha256 != sum || e.bytes != len)
        {
            return Err(format!("{f}: does not match its manifest hash"));
        }
        let to = stage.join(f);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("copy: {e}"))?;
        }
        std::fs::write(&to, &bytes).map_err(|e| format!("copy {f}: {e}"))?;
        entries.insert(
            f.clone(),
            FileEntry {
                sha256: sum,
                bytes: len,
            },
        );
    }
    m.files = entries;
    if m.id.is_empty() {
        let all: String = m.files.values().map(|e| e.sha256.as_str()).collect();
        let tag = if m.layouts().contains(&StemsLayout::Six) {
            "six"
        } else {
            "four"
        };
        m.id = format!("{tag}-{}", &sha256_hex(all.as_bytes())[..12]);
    }
    check_installable(&m, root)?;
    // The real bound, with what the copy knows (every graph's actual size):
    // before each graph is decoded its wire-computed cost is added to the
    // graphs kept decoded so far, the raw bytes of the largest graph and the
    // loaded-model estimate; after the shape check the actual decoded total,
    // copy, loaded model and the state and activation sizes are checked again.
    let graph_sizes: Vec<u64> = graph_files(&m)
        .iter()
        .map(|f| m.files.get(f).map_or(0, |e| e.bytes))
        .collect();
    let est = audivane_platform::memory::estimate(&graph_sizes);
    let mut decoded_so_far = 0u64;
    let checked = {
        let mut before = |_file: &str, cost: u64| {
            decoded_so_far = decoded_so_far.saturating_add(cost);
            if let Some(est) = &est {
                let needed = decoded_so_far
                    .saturating_add(est.copy_bytes)
                    .saturating_add(est.model_bytes);
                audivane_platform::memory::check(needed, available)?;
            }
            Ok(())
        };
        progress("reading the graphs");
        check_model_with(stage, &m, m.stage2.is_some(), &mut before)?
    };
    if let Some(est) = &est {
        let needed = decoded_so_far
            .saturating_add(est.copy_bytes)
            .saturating_add(est.model_bytes)
            .saturating_add(state_bytes(&m))
            .saturating_add(checked.activation_bytes());
        audivane_platform::memory::check(needed, available)?;
    }
    let found = match &m.stage1 {
        Stage1::Split { specialists, .. } => format!("{} specialists", specialists.len()),
        Stage1::R45 | Stage1::R48 => return Err("native bundles cannot be imported".into()),
        Stage1::Combined { .. } => "one graph".into(),
    };
    let stems: Vec<&str> = m.stems.iter().map(|s| s.as_str()).collect();
    log::info!(
        "stems: {}: {} channels, stems {}, {found}",
        m.id,
        m.channels,
        stems.join(", ")
    );
    // As the host decides at load: the architecture, then this CPU.
    progress(&match crate::native::recognize(&checked) {
        Ok(r) => match crate::native::kernels() {
            Ok(_) => {
                log::info!("stems: {} runs on the native engine: {r}", m.id);
                format!("runs on the native engine ({r})")
            }
            Err(why) => {
                log::info!("stems: {} is native-capable ({r}) but {why}", m.id);
                format!("the native engine supports this model ({r}), but {why}")
            }
        },
        Err(why) => {
            log::info!("stems: {} runs on the reference runtime: {why}", m.id);
            format!("runs on the reference runtime: {why}")
        }
    });
    Ok(m)
}

/// `m` is well formed and its id is free in `root`.
fn check_installable(m: &Manifest, root: &Path) -> Result<(), String> {
    check_id(&m.id)?;
    if crate::bundled::is_bundled_id(&m.id) {
        return Err(format!("model id {} is reserved for bundled models", m.id));
    }
    m.check()?;
    if root.join(&m.id).exists() {
        return Err(format!("model {} is already installed", m.id));
    }
    Ok(())
}

/// Write `m` into `stage` (checked by [`check_into`]) and move it into
/// `root`. The staged graphs are hashed again first, so a manifest that
/// came from a helper process only installs the files it describes.
pub fn install(stage: &Path, root: &Path, m: Manifest) -> Result<Manifest, String> {
    check_installable(&m, root)?;
    let native = matches!(m.stage1, Stage1::R48);
    let files = if native {
        if bundled::managed_native(stage)? != m {
            return Err("native model changed during import".into());
        }
        m.files.keys().cloned().collect()
    } else {
        graph_files(&m)
    };
    let distinct: std::collections::BTreeSet<&String> = files.iter().collect();
    if distinct.len() != m.files.len() {
        return Err("the manifest lists other files than its graphs".into());
    }
    for f in &files {
        check_rel_path(f)?;
        let e = m
            .files
            .get(f)
            .ok_or_else(|| format!("{f}: not in the manifest"))?;
        let (len, sum) = safe_fs::hash(stage, f, MAX_FILE_BYTES.min(e.bytes))?;
        if len != e.bytes || sum != e.sha256 {
            return Err(format!("{f}: does not match its manifest hash"));
        }
    }
    let text = if native {
        serde_json::to_string_pretty(&crate::store::NativeRecord {
            native_r48_sums: m.files[SUMS_FILE].clone(),
        })
    } else {
        serde_json::to_string_pretty(&m)
    }
    .map_err(|e| e.to_string())?;
    std::fs::write(stage.join(MANIFEST_FILE), text).map_err(|e| format!("manifest: {e}"))?;
    std::fs::rename(stage, root.join(&m.id)).map_err(|e| format!("install: {e}"))?;
    Ok(m)
}

fn lcg(seed: &mut u64) -> f32 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    (((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0) as f32
}

/// Test signals at 44.1 kHz, interleaved stereo: silence, tones with
/// pulses, noise (2 s each).
pub fn test_signals() -> [Vec<f32>; 3] {
    let n = 2 * 44_100;
    let silence = vec![0.0f32; n * 2];
    let mut tone = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f32 / 44_100.0;
        let v = 0.2 * (std::f32::consts::TAU * 110.0 * t).sin()
            + 0.1 * (std::f32::consts::TAU * 440.0 * t).sin()
            + 0.05 * (std::f32::consts::TAU * 1760.0 * t).sin();
        let pulse = if i % 22_050 < 400 {
            0.3 * (-((i % 22_050) as f32) / 80.0).exp()
        } else {
            0.0
        };
        tone.push(v + pulse);
        tone.push(0.9 * v + pulse);
    }
    let mut seed = 7;
    let noise = (0..n * 2).map(|_| 0.1 * lcg(&mut seed)).collect();
    [silence, tone, noise]
}

/// The folder a model lives in.
pub fn model_dir(root: &Path, id: &str) -> Result<PathBuf, String> {
    check_id(id)?;
    Ok(root.join(id))
}

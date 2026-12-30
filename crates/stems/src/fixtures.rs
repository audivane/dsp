//! Fake ONNX graphs and packages for tests (built in code: no binary
//! fixtures). Behind the `fixtures` feature for other crates' tests.

use prost::Message;
use std::path::{Path, PathBuf};
use tract_onnx::pb;

pub const HOP: usize = 128;
/// Fake stem weights: drums, bass, vocals take these shares of the
/// previous hop; other is the remainder.
pub const SHARES: [f32; 3] = [0.1, 0.2, 0.3];

pub fn dims(d: &[i64]) -> pb::TypeProto {
    tensor_type(
        d.iter()
            .map(|&v| pb::tensor_shape_proto::Dimension {
                value: Some(if v > 0 {
                    pb::tensor_shape_proto::dimension::Value::DimValue(v)
                } else {
                    pb::tensor_shape_proto::dimension::Value::DimParam("T".into())
                }),
                ..Default::default()
            })
            .collect(),
    )
}

fn tensor_type(dim: Vec<pb::tensor_shape_proto::Dimension>) -> pb::TypeProto {
    pb::TypeProto {
        value: Some(pb::type_proto::Value::TensorType(pb::type_proto::Tensor {
            elem_type: 1,
            shape: Some(pb::TensorShapeProto { dim }),
        })),
        ..Default::default()
    }
}

pub fn vi(name: &str, d: &[i64]) -> pb::ValueInfoProto {
    pb::ValueInfoProto {
        name: name.into(),
        r#type: Some(dims(d)),
        ..Default::default()
    }
}

pub fn f32_init(name: &str, v: &[f32], d: &[i64]) -> pb::TensorProto {
    pb::TensorProto {
        name: name.into(),
        dims: d.to_vec(),
        data_type: 1,
        float_data: v.to_vec(),
        ..Default::default()
    }
}

pub fn i64_init(name: &str, v: &[i64]) -> pb::TensorProto {
    pb::TensorProto {
        name: name.into(),
        dims: vec![v.len() as i64],
        data_type: 7,
        int64_data: v.to_vec(),
        ..Default::default()
    }
}

pub fn node(op: &str, inputs: &[&str], outputs: &[&str]) -> pb::NodeProto {
    pb::NodeProto {
        op_type: op.into(),
        input: inputs.iter().map(|s| s.to_string()).collect(),
        output: outputs.iter().map(|s| s.to_string()).collect(),
        name: format!("{op}_{}", outputs[0]),
        ..Default::default()
    }
}

pub fn with_int(mut n: pb::NodeProto, name: &str, i: i64) -> pb::NodeProto {
    n.attribute.push(pb::AttributeProto {
        name: name.into(),
        r#type: 2,
        i,
        ..Default::default()
    });
    n
}

pub fn model(
    nodes: Vec<pb::NodeProto>,
    inits: Vec<pb::TensorProto>,
    inputs: Vec<pb::ValueInfoProto>,
    outputs: Vec<pb::ValueInfoProto>,
) -> pb::ModelProto {
    pb::ModelProto {
        ir_version: 8,
        opset_import: vec![pb::OperatorSetIdProto {
            domain: String::new(),
            version: 17,
        }],
        graph: Some(pb::GraphProto {
            node: nodes,
            initializer: inits,
            input: inputs,
            output: outputs,
            name: "g".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn bytes(m: &pb::ModelProto) -> Vec<u8> {
    m.encode_to_vec()
}

const H: i64 = HOP as i64;

/// Unsqueeze `x` at axis 1 and stack along it.
fn stack(nodes: &mut Vec<pb::NodeProto>, parts: &[&str], out: &str) {
    let mut us = Vec::new();
    for p in parts {
        let u = format!("{p}_u");
        nodes.push(node("Unsqueeze", &[p, "axes1"], &[&u]));
        us.push(u);
    }
    let refs: Vec<&str> = us.iter().map(String::as_str).collect();
    nodes.push(with_int(node("Concat", &refs, &[out]), "axis", 1));
}

/// The combined fake: stems are shares of the previous hop (state `hist`),
/// other the remainder. `misaligned`: other is taken from this hop instead,
/// so the stems sum to the undelayed input.
pub fn combined(misaligned: bool) -> pb::ModelProto {
    let mut nodes = vec![node("Identity", &["audio_chunk"], &["next_hist"])];
    let mut inits = vec![i64_init("axes1", &[1])];
    for (k, s) in SHARES.iter().enumerate() {
        inits.push(f32_init(&format!("c{k}"), &[*s], &[1]));
        nodes.push(node(
            "Mul",
            &["hist", &format!("c{k}")],
            &[&format!("a{k}")],
        ));
    }
    nodes.push(node("Add", &["a0", "a1"], &["a01"]));
    nodes.push(node("Add", &["a01", "a2"], &["a012"]));
    let base = if misaligned { "audio_chunk" } else { "hist" };
    nodes.push(node("Sub", &[base, "a012"], &["a3"]));
    stack(&mut nodes, &["a0", "a1", "a2", "a3"], "separated_chunk");
    model(
        nodes,
        inits,
        vec![vi("audio_chunk", &[1, 2, H]), vi("hist", &[1, 2, H])],
        vec![
            vi("separated_chunk", &[1, 4, 2, H]),
            vi("next_hist", &[1, 2, H]),
        ],
    )
}

/// A split specialist: `name` keeps its own `hist_<name>`, outputs its
/// share (and the delayed input for drums).
pub fn specialist(k: usize, name: &str) -> pb::ModelProto {
    share_specialist(name, SHARES[k], k == 0)
}

/// A split specialist taking `share` of the previous hop (and returning
/// it as `delayed` when `dry`).
fn share_specialist(name: &str, share: f32, dry: bool) -> pb::ModelProto {
    let st = format!("hist_{name}");
    let next = format!("next_{st}");
    let stem = format!("{name}_stem");
    let mut nodes = vec![node("Identity", &["audio_chunk"], &[&next])];
    let inits = vec![f32_init("c", &[share], &[1])];
    nodes.push(node("Mul", &[&st, "c"], &[&stem]));
    let mut outputs = vec![vi(&next, &[1, 2, H]), vi(&stem, &[1, 2, H])];
    if dry {
        nodes.push(node("Identity", &[&st], &["delayed"]));
        outputs.insert(1, vi("delayed", &[1, 2, H]));
    }
    model(
        nodes,
        inits,
        vec![vi("audio_chunk", &[1, 2, H]), vi(&st, &[1, 2, H])],
        outputs,
    )
}

pub fn merge() -> pb::ModelProto {
    let mut nodes = vec![
        node("Add", &["drums_stem", "bass_stem"], &["a01"]),
        node("Add", &["a01", "vocals_stem"], &["a012"]),
        node("Sub", &["delayed", "a012"], &["other"]),
    ];
    stack(
        &mut nodes,
        &["drums_stem", "bass_stem", "vocals_stem", "other"],
        "separated_chunk",
    );
    model(
        nodes,
        vec![i64_init("axes1", &[1])],
        ["delayed", "drums_stem", "bass_stem", "vocals_stem"]
            .iter()
            .map(|n| vi(n, &[1, 2, H]))
            .collect(),
        vec![vi("separated_chunk", &[1, 4, 2, H])],
    )
}

/// Fake six stems from the first stage alone: five share specialists
/// (drums, bass, vocals, guitar, piano take 0.1 to 0.5 of the previous
/// hop) and a residual merge over five, so it plays the six-stem layout
/// with no partition.
pub fn write_direct_six_package(dir: &Path) {
    const FIVE: [&str; 5] = ["drums", "bass", "vocals", "guitar", "piano"];
    let s = dir.join("split");
    std::fs::create_dir_all(&s).unwrap();
    let (mut states, mut frontier) = (serde_json::Map::new(), serde_json::Map::new());
    for (k, name) in FIVE.iter().enumerate() {
        let g = share_specialist(name, 0.1 * (k + 1) as f32, k == 0);
        std::fs::write(s.join(format!("{name}.onnx")), bytes(&g)).unwrap();
        states.insert(
            name.to_string(),
            serde_json::json!([format!("hist_{name}")]),
        );
        let mut f = vec![format!("{name}_stem")];
        if k == 0 {
            f.insert(0, "delayed".into());
        }
        frontier.insert(name.to_string(), serde_json::json!(f));
    }
    let stems: Vec<String> = FIVE.iter().map(|n| format!("{n}_stem")).collect();
    let mut nodes = vec![node("Add", &[&stems[0], &stems[1]], &["s1"])];
    for (k, x) in stems.iter().enumerate().skip(2) {
        nodes.push(node(
            "Add",
            &[&format!("s{}", k - 1), x],
            &[&format!("s{k}")],
        ));
    }
    nodes.push(node("Sub", &["delayed", "s4"], &["other"]));
    let mut parts: Vec<&str> = stems.iter().map(String::as_str).collect();
    parts.push("other");
    stack(&mut nodes, &parts, "separated_chunk");
    let mut inputs = vec!["delayed".to_string()];
    inputs.extend(stems.iter().cloned());
    let merge = model(
        nodes,
        vec![i64_init("axes1", &[1])],
        inputs.iter().map(|n| vi(n, &[1, 2, H])).collect(),
        vec![vi("separated_chunk", &[1, 6, 2, H])],
    );
    std::fs::write(s.join("merge.onnx"), bytes(&merge)).unwrap();
    let sj = serde_json::json!({
        "states": states,
        "frontier": frontier,
        "merge_inputs": inputs,
    });
    std::fs::write(s.join("split.json"), sj.to_string()).unwrap();
    let mut ind: serde_json::Value = serde_json::from_str(&independent_json(&["hist"])).unwrap();
    ind["host_contract"]["source_order"] =
        serde_json::json!(["drums", "bass", "vocals", "guitar", "piano", "other"]);
    std::fs::write(dir.join("independent.json"), ind.to_string()).unwrap();
}

/// Fake partition: constant masks 0.3 (guitar), 0.5 (piano), 0.2.
pub fn partition() -> pb::ModelProto {
    let mut nodes = vec![node("Identity", &["h"], &["next_h"])];
    let mut inits = vec![f32_init("zero", &[0.0], &[1]), i64_init("axes2", &[2])];
    nodes.push(node("Mul", &["mag", "zero"], &["z"]));
    let mut parts = Vec::new();
    for (j, v) in [0.3f32, 0.5, 0.2].iter().enumerate() {
        let c = format!("m{j}c");
        inits.push(f32_init(&c, &[*v], &[1]));
        let m = format!("m{j}");
        nodes.push(node("Add", &["z", &c], &[&m]));
        let u = format!("m{j}u");
        nodes.push(node("Unsqueeze", &[&m, "axes2"], &[&u]));
        parts.push(u);
    }
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    nodes.push(with_int(node("Concat", &refs, &["masks"]), "axis", 2));
    model(
        nodes,
        inits,
        vec![vi("mag", &[1, -1, 1025]), vi("h", &[2, 1, 384])],
        vec![vi("masks", &[1, -1, 3, 1025]), vi("next_h", &[2, 1, 384])],
    )
}

#[cfg(target_os = "wasi")]
fn fixture_process_id() -> u32 {
    0
}

#[cfg(not(target_os = "wasi"))]
fn fixture_process_id() -> u32 {
    std::process::id()
}

/// A temporary folder removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        // WASI's std `temp_dir` panics; the host provides `TMPDIR` or a
        // writable `/tmp` preopen.
        #[cfg(target_os = "wasi")]
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        #[cfg(not(target_os = "wasi"))]
        let base = std::env::temp_dir();
        let p = base.join(format!(
            "audivane-stems-{tag}-{}-{}",
            fixture_process_id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn independent_json(state_names: &[&str]) -> String {
    serde_json::json!({
        "schema": "audivane-stems-test-v1",
        "status": "Test model",
        "released_weights_used": false,
        "upstream": {"repository": "test/fake"},
        "host_contract": {
            "sample_rate": 44100,
            "hop_samples": HOP,
            "source_order": ["drums", "bass", "vocals", "other"],
            "residual": "other = previous_input_hop - ((drums + bass) + vocals)"
        },
        "interface": {
            "input_names": ["audio_chunk"],
            "output_names": ["separated_chunk"],
            "state_names": state_names,
        },
        "export_report": {"architecture": {"graph_alignment_samples": HOP}}
    })
    .to_string()
}

/// Write a fake package: `split` adds split/ graphs, `six` adds the
/// partition, `combined` the combined graph.
pub fn write_package(dir: &Path, combined_graph: bool, split: bool, six: bool, misaligned: bool) {
    std::fs::write(dir.join("independent.json"), independent_json(&["hist"])).unwrap();
    // Files a package may also hold, which the importer must ignore.
    std::fs::write(dir.join("stems.py"), "raise SystemExit('never run')\n").unwrap();
    std::fs::write(dir.join("best.pt"), b"\x80\x04not a pickle to load").unwrap();
    if combined_graph {
        std::fs::write(dir.join("independent.onnx"), bytes(&combined(misaligned))).unwrap();
    }
    if split {
        let s = dir.join("split");
        std::fs::create_dir_all(&s).unwrap();
        for (k, name) in ["drums", "bass", "vocals"].iter().enumerate() {
            std::fs::write(s.join(format!("{name}.onnx")), bytes(&specialist(k, name))).unwrap();
        }
        std::fs::write(s.join("merge.onnx"), bytes(&merge())).unwrap();
        let sj = serde_json::json!({
            "states": {"drums": ["hist_drums"], "bass": ["hist_bass"], "vocals": ["hist_vocals"]},
            "frontier": {"drums": ["delayed", "drums_stem"], "bass": ["bass_stem"], "vocals": ["vocals_stem"]},
            "merge_inputs": ["delayed", "drums_stem", "bass_stem", "vocals_stem"],
        });
        std::fs::write(s.join("split.json"), sj.to_string()).unwrap();
    }
    if six {
        std::fs::write(dir.join("partition.onnx"), bytes(&partition())).unwrap();
    }
}

pub fn lcg(seed: &mut u64) -> f32 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    (((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0) as f32
}

pub fn noise(frames: usize, seed: u64) -> Vec<f32> {
    let mut s = seed;
    (0..frames * 2).map(|_| 0.25 * lcg(&mut s)).collect()
}

/// Write `SHA256SUMS` (as `sha256sum` does) over the package's `.onnx` and
/// `.json` files, like the bundle the packages ship.
pub fn write_sums(dir: &Path) {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if e.path().is_dir() {
                walk(&e.path(), &rel, out);
            } else if name.ends_with(".onnx") || name.ends_with(".json") {
                use sha2::Digest;
                let digest = sha2::Sha256::digest(std::fs::read(e.path()).unwrap());
                let sum: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                out.push(format!("{sum}  {rel}\n"));
            }
        }
    }
    let mut lines = Vec::new();
    walk(dir, "", &mut lines);
    std::fs::write(dir.join("SHA256SUMS"), lines.concat()).unwrap();
}

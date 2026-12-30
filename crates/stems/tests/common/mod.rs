//! The fake graphs and packages (`src/fixtures.rs`).
#![allow(
    dead_code,
    unused_imports,
    reason = "shared test helpers and fixtures; each test binary uses part of them"
)]

#[path = "../../src/fixtures.rs"]
mod fixtures;
pub use fixtures::*;

/// Unpack the micro-R3 fixture (`tests/data/micro-r3`: the bundled
/// architecture with tiny widths and random weights) into `dir` as a
/// package folder (`independent.json`, `split/`, `SHA256SUMS`).
pub fn micro_r3(dir: &std::path::Path) -> std::path::PathBuf {
    use std::io::Read;
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/micro-r3");
    std::fs::create_dir_all(dir.join("split")).unwrap();
    for f in ["independent.json", "SHA256SUMS", "split/split.json"] {
        std::fs::copy(src.join(f), dir.join(f)).unwrap();
    }
    for g in ["drums", "bass", "vocals", "merge"] {
        let gz = std::fs::read(src.join(format!("split/{g}.onnx.gz"))).unwrap();
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_end(&mut out)
            .unwrap();
        std::fs::write(dir.join(format!("split/{g}.onnx")), out).unwrap();
    }
    dir.to_path_buf()
}

/// The micro-R3 graphs (drums, bass, vocals, merge), decoded.
pub fn micro_r3_graphs() -> Vec<tract_onnx::pb::ModelProto> {
    use prost::Message;
    use std::io::Read;
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/micro-r3/split");
    ["drums", "bass", "vocals", "merge"]
        .iter()
        .map(|g| {
            let gz = std::fs::read(src.join(format!("{g}.onnx.gz"))).unwrap();
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&gz[..])
                .read_to_end(&mut out)
                .unwrap();
            tract_onnx::pb::ModelProto::decode(&out[..]).unwrap()
        })
        .collect()
}

/// The micro-pair graph (`tests/data/micro-pair`: the R9 guitar and
/// piano pair with tiny widths and random weights), decoded.
pub fn micro_pair_graph() -> tractp::ModelProto {
    pair_graph("micro-pair")
}

/// The micro-pair-2048 graph (`tests/data/micro-pair-2048`: the R9 pair
/// as packaged, on the 2048-point carrier with the base context, tiny
/// widths and random weights), decoded.
pub fn micro_pair_2048_graph() -> tractp::ModelProto {
    pair_graph("micro-pair-2048")
}

fn pair_graph(fixture: &str) -> tractp::ModelProto {
    use prost::Message;
    use std::io::Read;
    let gz = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/data/{fixture}/pair.onnx.gz")),
    )
    .unwrap();
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut out)
        .unwrap();
    tractp::ModelProto::decode(&out[..]).unwrap()
}

use tract_onnx::pb as tractp;

/// `m`'s graph with every name `f` renames (inputs, outputs, nodes,
/// initializers).
fn rename(m: &mut tract_onnx::pb::ModelProto, f: &dyn Fn(&str) -> String) {
    let g = m.graph.as_mut().unwrap();
    let vs = g.input.iter_mut().chain(g.output.iter_mut());
    for v in vs.chain(g.value_info.iter_mut()) {
        v.name = f(&v.name);
    }
    for t in &mut g.initializer {
        t.name = f(&t.name);
    }
    for n in &mut g.node {
        n.name = f(&n.name);
        for x in n.input.iter_mut().chain(n.output.iter_mut()) {
            if !x.is_empty() {
                *x = f(x);
            }
        }
    }
}

/// Write a package of micro specialists into `dir`: one per `(stem,
/// source)`, in that order, then `other` from a generated residual merge
/// over every stem, `other = dry - ((s0 + s1) + ...)`. A `source` drums,
/// bass or vocals is that micro-R3 graph renamed for `stem` (its weights
/// reused); `pair` is the micro-pair graph making the stems `a+b` (as
/// `guitar+piano`; `split.json` lists them under the specialist `a_b`).
/// Exactly one source should be vocals (its graph returns the dry input).
/// The merge is the residual over every stem, or with `peel` the
/// residual of the stems before the pair's with the pair's then taken
/// away (R9 package-b's Other).
pub fn micro_n(dir: &std::path::Path, specs: &[(&str, &str)]) {
    micro_n_with(dir, specs, &micro_pair_graph());
}

/// [`micro_n`] with `pair` as the graph of the `pair` sources.
pub fn micro_n_with(dir: &std::path::Path, specs: &[(&str, &str)], pair: &tractp::ModelProto) {
    micro_n_merge(dir, specs, pair, false);
}

/// [`micro_n_with`], the merge as `peel` says.
pub fn micro_n_merge(
    dir: &std::path::Path,
    specs: &[(&str, &str)],
    pair: &tractp::ModelProto,
    peel: bool,
) {
    use fixtures::{i64_init, model, node, vi, with_int};
    let micro = micro_r3_graphs();
    let s = dir.join("split");
    std::fs::create_dir_all(&s).unwrap();
    let (mut states, mut frontier) = (serde_json::Map::new(), serde_json::Map::new());
    let (mut ins, mut stems3, mut stems4, mut dry) = (vec![], vec![], vec![], None);
    let (mut lists, mut nodes, mut inits) = (serde_json::Map::new(), Vec::new(), Vec::new());
    let mut contexts = serde_json::Map::new();
    let mut state_names = Vec::new();
    let mut peeled = Vec::new();
    for (stem, source) in specs {
        if *source == "pair" {
            let own: Vec<&str> = stem.split('+').collect();
            let key = own.join("_");
            let mut m = pair.clone();
            let out = format!("{key}:separated_chunk");
            rename(&mut m, &|x: &str| {
                if x == "separated_chunk" {
                    out.clone()
                } else {
                    x.to_string()
                }
            });
            let g = m.graph.as_ref().unwrap();
            // Its own states; the rest are context (the base's states).
            let (st, ctx): (Vec<String>, Vec<String>) = g.input[1..]
                .iter()
                .map(|i| i.name.clone())
                .partition(|n| n.starts_with("pair"));
            if !ctx.is_empty() {
                contexts.insert(key.clone(), serde_json::json!(ctx));
            }
            for j in 0..own.len() {
                let (o, idx) = (format!("{key}:g{j}"), format!("idx{j}"));
                if !inits.iter().any(|t: &tractp::TensorProto| t.name == idx) {
                    inits.push(tractp::TensorProto {
                        name: idx.clone(),
                        data_type: 7,
                        int64_data: vec![j as i64],
                        ..Default::default()
                    });
                }
                nodes.push(with_int(node("Gather", &[&out, &idx], &[&o]), "axis", 1));
                if peel {
                    peeled.push(o);
                } else {
                    stems3.push(o);
                }
            }
            stems4.push(out.clone());
            ins.push(vi(&out, &[1, own.len() as i64, 2, 128]));
            state_names.extend(st.iter().cloned());
            states.insert(key.clone(), serde_json::json!(st));
            frontier.insert(key.clone(), serde_json::json!([out]));
            lists.insert(key.clone(), serde_json::json!(own));
            std::fs::write(s.join(format!("{key}.onnx")), bytes(&m)).unwrap();
            continue;
        }
        let k = ["drums", "bass", "vocals"]
            .iter()
            .position(|x| x == source)
            .unwrap();
        let mut m = micro[k].clone();
        let g = m.graph.as_ref().unwrap();
        let n_states = g.input.len() - 1;
        let front: Vec<String> = g.output[n_states..]
            .iter()
            .map(|o| o.name.clone())
            .collect();
        // Own names follow the stem; the frontier gets the stem's prefix
        // so the merge inputs stay distinct.
        rename(&mut m, &|x: &str| {
            let x = x.replace(source, stem);
            if front.contains(&x) && !x.contains(stem) {
                format!("{stem}:{x}")
            } else {
                x
            }
        });
        let g = m.graph.as_ref().unwrap();
        let st: Vec<String> = g.input[1..].iter().map(|i| i.name.clone()).collect();
        let fr: Vec<String> = g.output[n_states..]
            .iter()
            .map(|o| o.name.clone())
            .collect();
        // The frontier is [stem, (dry), stem with its stem axis].
        stems3.push(fr[0].clone());
        stems4.push(fr[fr.len() - 1].clone());
        if fr.len() == 3 {
            dry.get_or_insert(fr[1].clone());
        }
        for (i, f) in fr.iter().enumerate() {
            let shape: &[i64] = if i == fr.len() - 1 {
                &[1, 1, 2, 128]
            } else {
                &[1, 2, 128]
            };
            ins.push(vi(f, shape));
        }
        state_names.extend(st.iter().cloned());
        states.insert(stem.to_string(), serde_json::json!(st));
        frontier.insert(stem.to_string(), serde_json::json!(fr));
        std::fs::write(s.join(format!("{stem}.onnx")), bytes(&m)).unwrap();
    }
    let n = stems3.len() + peeled.len();
    let mut sum = stems3[0].clone();
    for (i, x) in stems3.iter().enumerate().skip(1) {
        let o = format!("sum{i}");
        nodes.push(node("Add", &[&sum, x], &[&o]));
        sum = o;
    }
    let mut other = "other".to_string();
    if !peeled.is_empty() {
        other = "peel0".into();
    }
    nodes.push(node("Sub", &[dry.as_ref().unwrap(), &sum], &[&other]));
    for (i, x) in peeled.iter().enumerate() {
        let o = if i + 1 == peeled.len() {
            "other".to_string()
        } else {
            format!("peel{}", i + 1)
        };
        nodes.push(node("Sub", &[&other, x], &[&o]));
        other = o;
    }
    nodes.push(node("Unsqueeze", &["other", "axes1"], &["other4"]));
    let mut parts: Vec<&str> = stems4.iter().map(String::as_str).collect();
    parts.push("other4");
    nodes.push(with_int(
        node("Concat", &parts, &["separated_chunk"]),
        "axis",
        1,
    ));
    inits.push(i64_init("axes1", &[1]));
    let merge = model(
        nodes,
        inits,
        ins.clone(),
        vec![vi("separated_chunk", &[1, n as i64 + 1, 2, 128])],
    );
    std::fs::write(s.join("merge.onnx"), bytes(&merge)).unwrap();
    let merge_inputs: Vec<&str> = ins.iter().map(|v| v.name.as_str()).collect();
    let mut sj = serde_json::json!({
        "states": states,
        "frontier": frontier,
        "merge_inputs": merge_inputs,
    });
    if !lists.is_empty() {
        sj["stems"] = serde_json::Value::Object(lists);
    }
    if !contexts.is_empty() {
        sj["context"] = serde_json::Value::Object(contexts);
    }
    std::fs::write(s.join("split.json"), sj.to_string()).unwrap();
    let mut order: Vec<&str> = specs.iter().flat_map(|s| s.0.split('+')).collect();
    order.push("other");
    let ind = serde_json::json!({
        "schema": "audivane-stems-micro-n-v1",
        "status": "micro-R3 specialists, renamed",
        "released_weights_used": false,
        "upstream": {"repository": "sweetspotsoundsystem/StemgenRT-5.8"},
        "host_contract": {
            "sample_rate": 44100,
            "hop_samples": 128,
            "source_order": order,
            "residual": "other = previous_input_hop - sum",
        },
        "interface": {
            "input_names": ["audio_chunk"],
            "output_names": ["separated_chunk"],
            "state_names": state_names,
        },
        "export_report": {"architecture": {"graph_alignment_samples": 128}}
    });
    std::fs::write(dir.join("independent.json"), ind.to_string()).unwrap();
    write_sums(dir);
}

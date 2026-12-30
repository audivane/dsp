//! Checks on a model graph before the runtime builds it: size, domain and
//! opset, an operator allowlist, no external data, functions, subgraphs or
//! control flow, static `f32` interface shapes, and memory: every stored
//! tensor's declared size matches its data and stays within
//! [`MAX_TENSOR_BYTES`], and every tensor the graph computes has a
//! statically inferred, bounded size ([`crate::shape_check`]) before the
//! runtime analyses it. The runtime's own shapes are checked against the
//! same budgets again before it optimizes or runs the graph
//! ([`crate::backend`]).
//!
//! The allowlist is the set of operators verified on the tract backend with
//! the Round 3 and Round 5 graphs (`ops.txt` of the design spike). A model
//! that needs anything else is refused rather than tried.

use std::collections::BTreeMap;
use tract_onnx::pb;

/// Largest graph file (protobuf's limit without external data). Sizes
/// here are generous: an import's checks run in a helper process whose
/// memory cap is the real guard ([`crate::isolate`]).
pub const MAX_FILE_BYTES: u64 = 2 << 30;
/// Largest model (all graphs together).
pub const MAX_MODEL_BYTES: u64 = 4 << 30;
/// Largest total state per graph, `f32` values.
pub const MAX_STATE_VALUES: usize = 16 << 20;
/// Largest tensor anywhere in a graph (stored, constant or computed).
pub const MAX_TENSOR_BYTES: u64 = 1 << 30;
/// Longest `ints` or `floats` attribute.
pub const MAX_ATTR_VALUES: usize = 4096;
const OPSET_MIN: i64 = 13;
const OPSET_MAX: i64 = 21;

/// Operators the backend runs (verified set).
pub const ALLOWED_OPS: &[&str] = &[
    "Add",
    "AveragePool",
    "Cast",
    "Clip",
    "Concat",
    "Constant",
    "ConstantOfShape",
    "Conv",
    "DFT",
    "Div",
    "GRU",
    "Gather",
    "Gemm",
    "Greater",
    "Identity",
    "LayerNormalization",
    "Log",
    "MatMul",
    "Mul",
    "Pad",
    "ReduceMean",
    "Reshape",
    "Shape",
    "Sigmoid",
    "Slice",
    "Softmax",
    "Sqrt",
    "Squeeze",
    "Sub",
    "Tanh",
    "Transpose",
    "Unsqueeze",
    "Where",
];

const FLOAT: i32 = 1;

/// A checked graph's interface: inputs (not initializers) and outputs with
/// their concrete shapes, and the upper-bound bytes of its activations.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphInfo {
    pub inputs: Vec<(String, Vec<usize>)>,
    pub outputs: Vec<(String, Vec<usize>)>,
    pub activation_bytes: u64,
}

impl GraphInfo {
    pub fn input(&self, name: &str) -> Option<&[usize]> {
        self.inputs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| s.as_slice())
    }

    pub fn output(&self, name: &str) -> Option<&[usize]> {
        self.outputs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| s.as_slice())
    }
}

/// Decode `bytes` as an ONNX model and check it. `fixed` gives values for
/// named symbolic dimensions (the partition graph's `T` is fixed to 1);
/// any other symbolic dimension is refused.
pub fn check_graph(
    bytes: &[u8],
    where_: &str,
    fixed: &BTreeMap<String, usize>,
) -> Result<(pb::ModelProto, GraphInfo), String> {
    check_graph_with(bytes, where_, fixed, |_| Ok(()))
}

/// [`check_graph`] with a callback called with the encoding walk's decoded
/// cost after [`crate::wire::check`] passes and before the graph is decoded.
pub fn check_graph_with(
    bytes: &[u8],
    where_: &str,
    fixed: &BTreeMap<String, usize>,
    before_decode: impl FnOnce(u64) -> Result<(), String>,
) -> Result<(pb::ModelProto, GraphInfo), String> {
    use tract_onnx::prelude::Framework;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("{where_}: larger than {} MB", MAX_FILE_BYTES >> 20));
    }
    // Bound what decoding allocates before decoding, and report its cost.
    let cost = crate::wire::check(bytes).map_err(|e| format!("{where_}: {e}"))?;
    before_decode(cost)?;
    let proto = tract_onnx::onnx()
        .proto_model_for_read(&mut std::io::Cursor::new(bytes))
        .map_err(|e| format!("{where_}: not an ONNX model ({e})"))?;
    let info = check_proto(&proto, where_, fixed)?;
    Ok((proto, info))
}

pub fn check_proto(
    proto: &pb::ModelProto,
    where_: &str,
    fixed: &BTreeMap<String, usize>,
) -> Result<GraphInfo, String> {
    let err = |m: String| format!("{where_}: {m}");
    if proto.opset_import.is_empty() {
        return Err(err("no opset".into()));
    }
    for o in &proto.opset_import {
        if !matches!(o.domain.as_str(), "" | "ai.onnx") {
            return Err(err(format!("custom operator domain {:?}", o.domain)));
        }
        if !(OPSET_MIN..=OPSET_MAX).contains(&o.version) {
            return Err(err(format!(
                "opset {} outside {OPSET_MIN} to {OPSET_MAX}",
                o.version
            )));
        }
    }
    if !proto.functions.is_empty() {
        return Err(err("model-local functions are not supported".into()));
    }
    if !proto.training_info.is_empty() {
        return Err(err("training information is not supported".into()));
    }
    let g = proto.graph.as_ref().ok_or_else(|| err("no graph".into()))?;
    if !g.sparse_initializer.is_empty() {
        return Err(err("sparse initializers are not supported".into()));
    }
    for t in &g.initializer {
        check_tensor(t).map_err(err)?;
    }
    for n in &g.node {
        if !matches!(n.domain.as_str(), "" | "ai.onnx") {
            return Err(err(format!(
                "operator {} in custom domain {:?}",
                n.op_type, n.domain
            )));
        }
        if !ALLOWED_OPS.contains(&n.op_type.as_str()) {
            return Err(err(format!("operator {} is not supported", n.op_type)));
        }
        let mut names: Vec<&str> = n.attribute.iter().map(|a| a.name.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|w| w[0] == w[1]) {
            return Err(err(format!("{}: a repeated attribute", n.op_type)));
        }
        for a in &n.attribute {
            if a.ints.len() > MAX_ATTR_VALUES || a.floats.len() > MAX_ATTR_VALUES {
                return Err(err(format!("{}: an attribute list is too long", n.op_type)));
            }
            if a.g.is_some() || !a.graphs.is_empty() {
                return Err(err(format!("{}: subgraphs are not supported", n.op_type)));
            }
            if a.sparse_tensor.is_some() || !a.sparse_tensors.is_empty() {
                return Err(err(format!(
                    "{}: sparse tensors are not supported",
                    n.op_type
                )));
            }
            if let Some(t) = &a.t {
                check_tensor(t).map_err(err)?;
            }
            for t in &a.tensors {
                check_tensor(t).map_err(err)?;
            }
        }
    }
    let inits: std::collections::BTreeSet<&str> =
        g.initializer.iter().map(|t| t.name.as_str()).collect();
    let shape = |v: &pb::ValueInfoProto, what: &str| -> Result<Vec<usize>, String> {
        let Some(pb::type_proto::Value::TensorType(t)) =
            v.r#type.as_ref().and_then(|t| t.value.as_ref())
        else {
            return Err(err(format!("{what} {} is not a tensor", v.name)));
        };
        if t.elem_type != FLOAT {
            return Err(err(format!("{what} {} is not float32", v.name)));
        }
        let Some(s) = &t.shape else {
            return Err(err(format!("{what} {} has no shape", v.name)));
        };
        if s.dim.len() > crate::shape_check::MAX_RANK {
            return Err(err(format!("{what} {} has too many dimensions", v.name)));
        }
        let mut dims = Vec::with_capacity(s.dim.len());
        for d in &s.dim {
            use pb::tensor_shape_proto::dimension::Value;
            match &d.value {
                Some(Value::DimValue(v)) if *v > 0 => dims.push(*v as usize),
                Some(Value::DimParam(p)) if fixed.contains_key(p) => dims.push(fixed[p]),
                _ => {
                    return Err(err(format!(
                        "{what} {} has a dynamic or empty dimension",
                        v.name
                    )));
                }
            }
        }
        if dims
            .iter()
            .try_fold(1usize, |a, &d| a.checked_mul(d))
            .is_none_or(|n| n > MAX_STATE_VALUES)
        {
            return Err(err(format!("{what} {} is too large", v.name)));
        }
        Ok(dims)
    };
    let mut inputs = Vec::new();
    for i in g.input.iter().filter(|i| !inits.contains(i.name.as_str())) {
        inputs.push((i.name.clone(), shape(i, "input")?));
    }
    let mut outputs = Vec::new();
    for o in &g.output {
        outputs.push((o.name.clone(), shape(o, "output")?));
    }
    if inputs.is_empty() || outputs.is_empty() {
        return Err(err("no inputs or outputs".into()));
    }
    // Exactly one default-domain opset: the runtime reads the first one,
    // and the operators' semantics follow it.
    let defaults: Vec<i64> = proto
        .opset_import
        .iter()
        .filter(|o| matches!(o.domain.as_str(), "" | "ai.onnx"))
        .map(|o| o.version)
        .collect();
    let [opset] = defaults.as_slice() else {
        return Err(err("exactly one standard opset is required".into()));
    };
    let opset = *opset;
    let activation_bytes = crate::shape_check::check(g, &inputs, opset).map_err(err)?;
    Ok(GraphInfo {
        inputs,
        outputs,
        activation_bytes,
    })
}

/// Bytes per element of an ONNX data type (`None`: not a supported
/// numeric type).
fn elem_bytes(data_type: i32) -> Option<u64> {
    Some(match data_type {
        2 | 3 | 9 => 1,       // uint8, int8, bool
        4 | 5 | 10 | 16 => 2, // uint16, int16, float16, bfloat16
        1 | 6 | 12 => 4,      // float, int32, uint32
        7 | 11 | 13 => 8,     // int64, double, uint64
        _ => return None,
    })
}

fn check_tensor(t: &pb::TensorProto) -> Result<(), String> {
    if t.data_location == Some(1) || !t.external_data.is_empty() {
        return Err(format!("tensor {} uses external data", t.name));
    }
    if t.segment.is_some() {
        return Err(format!("tensor {} is segmented", t.name));
    }
    if t.dims.len() > crate::shape_check::MAX_RANK {
        return Err(format!("tensor {} has too many dimensions", t.name));
    }
    let size = elem_bytes(t.data_type)
        .ok_or_else(|| format!("tensor {}: unsupported data type {}", t.name, t.data_type))?;
    let count = t.dims.iter().try_fold(1u64, |a, &d| {
        u64::try_from(d).ok().and_then(|d| a.checked_mul(d))
    });
    let Some(count) = count.filter(|c| c.saturating_mul(size) <= MAX_TENSOR_BYTES) else {
        return Err(format!(
            "tensor {} is too large or has a negative size",
            t.name
        ));
    };
    // The declared size must be the data's: a small file cannot declare a
    // huge tensor for the runtime to allocate.
    let stored = if !t.raw_data.is_empty() {
        t.raw_data.len() as u64 / size
    } else {
        (t.float_data.len()
            + t.int32_data.len()
            + t.int64_data.len()
            + t.double_data.len()
            + t.uint64_data.len()) as u64
    };
    if (!t.raw_data.is_empty() && t.raw_data.len() as u64 != count * size) || stored != count {
        return Err(format!(
            "tensor {} declares {count} values but stores {stored}",
            t.name
        ));
    }
    Ok(())
}

//! Reading a checked graph for the native engine: its weights (from the
//! `ModelProto` that [`crate::onnx_check`] already parsed and checked),
//! its frontier outputs and its structural signature.
//!
//! The signature hashes every node in order but the frontier tails (see
//! [`Graph::frontier`]): operator, domain, where each input comes from (a
//! graph input, a node output, or an initializer), every attribute with
//! its value, constant tensors included, then the state outputs and the
//! stem. Learned weights count by rank and identity: a named weight by its
//! name past the specialist's own prefix (the loader reads it by name
//! under that prefix, so each role is bound to the node that consumes it,
//! whichever stem the specialist was trained for), an exporter-named one
//! by the order it is first used (the loader reads those through their
//! consuming node, found by its output name, which counts too: see
//! `loader_role`), so moving, sharing or renaming a weight or its node
//! changes the signature.
//! Fixed buffers (windows, the synthesis denominator) count by role (the
//! name past `.model.`, which the loader reads them by) and shape: their
//! values are parameters like the weights', so another window of the same
//! length (an asymmetric long window, say) is a weight change. A kind
//! whose fixed buffers are Constant nodes rather than named initializers
//! pins those nodes instead ([`Param`]): they count by role and shape,
//! and the loader reads them at the same node. The few shape constants
//! that carry the band width are checked to end in it and counted without
//! it, so a re-export with new weights, windows or widths of the same
//! code matches, and any other change does not.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tract_onnx::pb;

const FLOAT: i32 = 1;
const INT64: i32 = 7;
/// Largest dimension the native engine accepts anywhere.
const MAX_DIM: usize = 1 << 20;

/// A weight tensor read from a graph.
pub struct Tensor {
    pub dims: Vec<usize>,
    pub data: Vec<f32>,
}

/// The suffix of the band identity weight, whose prefix names the
/// specialist's weights: `<stem>.model.backbone.band_identity` in R3's
/// exports, `trunks.0.backbone.band_identity` in the R9 pair's.
const BAND_IDENTITY: &str = ".backbone.band_identity";
const MODEL: &str = ".model";

/// A fixed buffer a kind pins at a Constant node (counted without the
/// frontier tails): its value is a parameter, read there by the loader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Param {
    /// The carrier's analysis window, `[n]`.
    Analysis,
    /// The 4096-point long features' window.
    Long,
    /// The spectral synthesis window, `[2 · HOP]`.
    Synthesis,
    /// The overlap-add denominator, `[HOP]`.
    Denominator,
    /// `B²` of the heads' smooth bound `m / sqrt(1 + |m|² / B²)`, a scalar.
    Bound,
}

impl Param {
    fn role(self) -> &'static str {
        match self {
            Param::Analysis => "analysis",
            Param::Long => "long",
            Param::Synthesis => "synthesis",
            Param::Denominator => "denominator",
            Param::Bound => "bound",
        }
    }
}

/// What a specialist output the merge reads holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The stem, `[1, 2, HOP]`.
    Stem,
    /// The specialist's stems stacked on the stem axis, `[1, k, 2, HOP]`.
    Stems,
    /// The input one hop back, `[1, 2, HOP]`.
    Dry,
}

/// A specialist graph's outputs past its states (see [`Graph::frontier`]).
pub struct Frontier<'a> {
    /// What each frontier output holds, in output order.
    pub roles: Vec<Role>,
    /// Nodes that only make frontier outputs from the stem or the
    /// history (left out of the signature).
    pub tails: Vec<bool>,
    /// The tensors the signature ends with: the next states (in output
    /// order), then the stems.
    pub ends: Vec<&'a str>,
}

/// A checked graph's nodes and initializers by name.
pub struct Graph<'a> {
    pub proto: &'a pb::GraphProto,
    inits: HashMap<&'a str, &'a pb::TensorProto>,
    /// Constant nodes' tensors by output name.
    consts: HashMap<&'a str, &'a pb::TensorProto>,
    pub file: &'a str,
}

impl<'a> Graph<'a> {
    pub fn new(model: &'a pb::ModelProto, file: &'a str) -> Result<Graph<'a>, String> {
        let proto = model
            .graph
            .as_ref()
            .ok_or_else(|| format!("{file}: no graph"))?;
        let inits = proto
            .initializer
            .iter()
            .map(|t| (t.name.as_str(), t))
            .collect();
        let consts = proto
            .node
            .iter()
            .filter(|n| n.op_type == "Constant" && n.output.len() == 1)
            .filter_map(|n| match n.attribute.as_slice() {
                [a] if a.name == "value" => Some((n.output[0].as_str(), a.t.as_ref()?)),
                _ => None,
            })
            .collect();
        Ok(Graph {
            proto,
            inits,
            consts,
            file,
        })
    }

    /// The prefix the specialist's weights are named under (the stem it
    /// was exported for, or the trunk), from its one band identity
    /// weight: the name before `.model.backbone.band_identity` or else
    /// before `.backbone.band_identity`.
    pub fn prefix(&self) -> Result<&'a str, String> {
        let mut it = self
            .inits
            .keys()
            .filter_map(|k| k.strip_suffix(BAND_IDENTITY));
        match (it.next(), it.next()) {
            (Some(p), None) => Ok(p.strip_suffix(MODEL).unwrap_or(p)),
            _ => Err(self.err("no single band identity weight")),
        }
    }

    /// The values of an `int64` constant (a Constant node's or an
    /// initializer), with its shape.
    fn ints(&self, name: &str) -> Option<(Vec<i64>, &[i64])> {
        let t = self.consts.get(name).or_else(|| self.inits.get(name))?;
        Some((int64_values(t)?, &t.dims))
    }

    /// Whether `name` is the `int64` constant `want` (a vector).
    fn is_vector(&self, name: &str, want: &[i64]) -> bool {
        self.ints(name)
            .is_some_and(|(v, d)| d.len() == 1 && v == want)
    }

    /// The outputs other than the next states `states` (the frontier the
    /// merge reads), in output order. Each is the stems (the
    /// specialist's own output, stacked on axis 1), the first stem
    /// without its stem axis (`Gather` index 0 on axis 1 of the stems),
    /// or the input one hop back (`Slice` of the last `hop` samples of
    /// the audio history, the first state). Those last two are tails:
    /// where a split puts them does not change the specialist, so they
    /// stay out of the signature, and only the one stems output counts.
    pub fn frontier(&self, states: &[&str], hop: usize) -> Result<Frontier<'a>, String> {
        let g = self.proto;
        let is_state = |o: &pb::ValueInfoProto| states.contains(&o.name.as_str());
        let outs: Vec<&pb::ValueInfoProto> = g.output.iter().filter(|o| !is_state(o)).collect();
        if outs.is_empty() || g.output.len() != outs.len() + states.len() || g.input.len() < 2 {
            return Err(self.err("no frontier outputs"));
        }
        let made_by: HashMap<&str, usize> = g
            .node
            .iter()
            .enumerate()
            .flat_map(|(k, n)| n.output.iter().map(move |o| (o.as_str(), k)))
            .collect();
        let history = g.input[1].name.as_str();
        let mut tails = vec![false; g.node.len()];
        let mut roles = Vec::with_capacity(outs.len());
        let mut stem: Option<&str> = None;
        let mut gathered: Vec<&str> = Vec::new();
        let mut set_stem = |s: &'a str| -> Result<(), String> {
            match stem {
                Some(t) if t != s => Err(self.err("two stems")),
                _ => {
                    stem = Some(s);
                    Ok(())
                }
            }
        };
        for o in outs {
            let k = *made_by
                .get(o.name.as_str())
                .ok_or_else(|| self.err("an output no node returns"))?;
            let n = &g.node[k];
            let attr = |name: &str| match n.attribute.as_slice() {
                [] => Some(0),
                [a] if a.name == name && a.r#type == 2 => Some(a.i),
                _ => None,
            };
            let role = if n.op_type == "Gather"
                && n.input.len() == 2
                && attr("axis") == Some(1)
                && self
                    .ints(&n.input[1])
                    .is_some_and(|(v, d)| d.is_empty() && v == [0])
            {
                gathered.push(n.input[0].as_str());
                Role::Stem
            } else if n.op_type == "Slice"
                && n.attribute.is_empty()
                && (4..=5).contains(&n.input.len())
                && n.input[0] == history
                && self.is_vector(&n.input[1], &[-(hop as i64)])
                && self.is_vector(&n.input[2], &[i64::MAX])
                && self.is_vector(&n.input[3], &[2])
                && n.input.get(4).is_none_or(|s| self.is_vector(s, &[1]))
            {
                Role::Dry
            } else {
                set_stem(o.name.as_str())?;
                roles.push(Role::Stems);
                continue;
            };
            tails[k] = true;
            roles.push(role);
        }
        for s in gathered {
            set_stem(s)?;
        }
        let stem = stem.ok_or_else(|| self.err("no stem output"))?;
        // A tail's own Constant inputs go with it; nothing else may read
        // a tail.
        for (k, n) in g.node.iter().enumerate() {
            if tails[k] {
                for i in &n.input {
                    if let Some(&c) = made_by.get(i.as_str())
                        && g.node[c].op_type == "Constant"
                        && g.node
                            .iter()
                            .enumerate()
                            .all(|(j, m)| tails[j] || j == c || !m.input.iter().any(|x| x == i))
                    {
                        tails[c] = true;
                    }
                }
            }
        }
        for (k, n) in g.node.iter().enumerate() {
            if !tails[k]
                && n.input
                    .iter()
                    .any(|i| made_by.get(i.as_str()).is_some_and(|&p| tails[p]))
            {
                return Err(self.err("a frontier output feeds the graph"));
            }
        }
        let mut ends: Vec<&str> = g
            .output
            .iter()
            .filter(|o| is_state(o))
            .map(|o| o.name.as_str())
            .collect();
        ends.push(stem);
        Ok(Frontier { roles, tails, ends })
    }

    fn err(&self, m: impl std::fmt::Display) -> String {
        format!("{}: {m}", self.file)
    }

    /// The one initializer whose name ends with `suffix`.
    pub fn get(&self, suffix: &str) -> Result<Tensor, String> {
        let mut it = self.inits.iter().filter(|(k, _)| k.ends_with(suffix));
        let (_, t) = it
            .next()
            .ok_or_else(|| self.err(format!("no weight *{suffix}")))?;
        if it.next().is_some() {
            return Err(self.err(format!("ambiguous weight *{suffix}")));
        }
        self.tensor(t)
    }

    pub fn has(&self, suffix: &str) -> bool {
        self.inits.keys().any(|k| k.ends_with(suffix))
    }

    /// Whether a node returns an output ending with `suffix`.
    pub fn has_node(&self, out_suffix: &str) -> bool {
        self.proto
            .node
            .iter()
            .any(|n| n.output.iter().any(|o| o.ends_with(out_suffix)))
    }

    /// The weight (second input, an initializer) of the one node whose
    /// output ends with `out_suffix`.
    pub fn node_weight(&self, out_suffix: &str) -> Result<Tensor, String> {
        let mut it = self
            .proto
            .node
            .iter()
            .filter(|n| n.output.iter().any(|o| o.ends_with(out_suffix)));
        let n = it
            .next()
            .ok_or_else(|| self.err(format!("no node *{out_suffix}")))?;
        if it.next().is_some() {
            return Err(self.err(format!("ambiguous node *{out_suffix}")));
        }
        let w = n
            .input
            .get(1)
            .and_then(|i| self.inits.get(i.as_str()))
            .ok_or_else(|| self.err(format!("*{out_suffix}: no weight")))?;
        self.tensor(w)
    }

    /// The float tensor of the Constant node `k` (counted without `f`'s
    /// tails), a [`Param`] the kind pins there.
    pub fn param(&self, f: &Frontier, k: usize) -> Result<Tensor, String> {
        let n = self
            .proto
            .node
            .iter()
            .enumerate()
            .filter(|(j, _)| !f.tails[*j])
            .nth(k)
            .map(|(_, n)| n)
            .ok_or_else(|| self.err(format!("node {k}: missing")))?;
        match (n.op_type.as_str(), n.attribute.as_slice()) {
            ("Constant", [a]) if a.name == "value" => {
                self.tensor(a.t.as_ref().ok_or_else(|| self.err("Constant value"))?)
            }
            _ => Err(self.err(format!("node {k}: not a constant"))),
        }
    }

    fn tensor(&self, t: &pb::TensorProto) -> Result<Tensor, String> {
        let e = |m: &str| self.err(format!("weight {}: {m}", t.name));
        if t.data_type != FLOAT {
            return Err(e("not f32"));
        }
        let mut dims = Vec::with_capacity(t.dims.len());
        for &d in &t.dims {
            let d = usize::try_from(d).map_err(|_| e("negative dimension"))?;
            if d == 0 || d > MAX_DIM {
                return Err(e("dimension out of range"));
            }
            dims.push(d);
        }
        let count = dims
            .iter()
            .try_fold(1usize, |a, &d| a.checked_mul(d))
            .ok_or_else(|| e("too large"))?;
        let data: Vec<f32> = if !t.raw_data.is_empty() {
            if t.raw_data.len() != count * 4 {
                return Err(e("size differs from its shape"));
            }
            t.raw_data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect()
        } else {
            if t.float_data.len() != count {
                return Err(e("size differs from its shape"));
            }
            t.float_data.clone()
        };
        if !data.iter().all(|v| v.is_finite()) {
            return Err(e("not finite"));
        }
        Ok(Tensor { dims, data })
    }

    /// The nodes the signature counts (all but `f`'s tails), numbered
    /// as it numbers them, whose constant is a vector of two or more
    /// ending in `width`: the candidates for `width_nodes` when pinning a
    /// new kind (from an export whose band width no other shape shares).
    pub fn width_candidates(&self, width: usize, f: &Frontier) -> Vec<usize> {
        self.proto
            .node
            .iter()
            .enumerate()
            .filter(|(k, _)| !f.tails[*k])
            .map(|(_, n)| n)
            .enumerate()
            .filter(|(_, n)| {
                n.attribute.iter().any(|a| {
                    a.t.as_ref().is_some_and(|t| {
                        t.dims.len() == 1
                            && int64_values(t)
                                .is_some_and(|v| v.len() > 1 && v.last() == Some(&(width as i64)))
                    })
                })
            })
            .map(|(k, _)| k)
            .collect()
    }

    /// The structural signature (see the module documentation) of a
    /// specialist whose weights are named under `prefix`, with frontier
    /// `f`. `width` is the band width; `width_nodes` the nodes (counted
    /// without the tails) whose constant ends in it; `params` the
    /// Constant nodes (counted the same way) whose float value is a
    /// parameter.
    pub fn signature(
        &self,
        prefix: &str,
        f: &Frontier,
        width: usize,
        width_nodes: &[usize],
        params: &[(usize, Param)],
    ) -> Result<String, String> {
        let g = self.proto;
        let mut ids: HashMap<&str, String> = HashMap::new();
        for (i, x) in g.input.iter().enumerate() {
            ids.insert(x.name.as_str(), format!("in{i}"));
        }
        let mut anon: HashMap<&str, usize> = HashMap::new();
        let mut h = Sha256::new();
        let tail_roles = g.node.iter().enumerate().filter(|(k, _)| f.tails[*k]);
        if tail_roles
            .flat_map(|(_, n)| &n.output)
            .any(|o| loader_role(o).is_some())
        {
            return Err(self.err("a frontier tail named like a weight's node"));
        }
        let kept = g.node.iter().enumerate().filter(|(k, _)| !f.tails[*k]);
        for (k, (_, n)) in kept.enumerate() {
            let mut line = format!("{}|{}|", n.op_type, n.domain);
            for x in &n.input {
                if x.is_empty() {
                    line.push_str("-,");
                } else if let Some(id) = ids.get(x.as_str()) {
                    line.push_str(id);
                    line.push(',');
                } else if let Some(t) = self.inits.get(x.as_str()) {
                    if x.ends_with("window") || x.ends_with("denominator") {
                        let role = x.rsplit_once(".model.").map_or(x.as_str(), |(_, r)| r);
                        line.push_str(&format!("f{:?}:{role},", t.dims));
                    } else if x.starts_with("onnx::") {
                        let next = anon.len();
                        let i = *anon.entry(x.as_str()).or_insert(next);
                        line.push_str(&format!("a{}#{i},", t.dims.len()));
                    } else {
                        let own = x
                            .strip_prefix(prefix)
                            .filter(|r| r.starts_with(".model.") || r.starts_with(".backbone."));
                        match own {
                            Some(r) => line.push_str(&format!("w{}:${r},", t.dims.len())),
                            // `$` marks an own weight's role: a literal
                            // name may not take that form.
                            None if x.starts_with('$') => {
                                return Err(self.err(format!("weight {x}: reserved name")));
                            }
                            None => line.push_str(&format!("w{}:{x},", t.dims.len())),
                        }
                    }
                } else {
                    return Err(self.err(format!("node {k}: unknown input")));
                }
            }
            line.push('|');
            for a in &n.attribute {
                line.push_str(&format!(
                    "{}:{}:{}:{}:{:?}:{:?}:{:?}:{};",
                    a.name,
                    a.r#type,
                    a.f.to_bits(),
                    a.i,
                    a.s,
                    a.ints,
                    a.floats.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                    a.strings.len() + a.tensors.len() + a.graphs.len()
                ));
                if let Some(t) = &a.t {
                    if let Some((_, p)) = params.iter().find(|(j, _)| *j == k) {
                        if n.op_type != "Constant" || t.data_type != FLOAT {
                            return Err(self.err(format!("node {k}: not a float constant")));
                        }
                        line.push_str(&format!("p{}{:?};", p.role(), t.dims));
                    } else if width_nodes.contains(&k) {
                        let v = int64_values(t)
                            .filter(|v| t.dims.len() == 1 && v.last() == Some(&(width as i64)))
                            .ok_or_else(|| {
                                self.err(format!("node {k}: a shape without the band width"))
                            })?;
                        line.push_str(&format!("t{:?}H;", &v[..v.len() - 1]));
                    } else {
                        line.push_str(&format!("t{};", tensor_digest(t)));
                    }
                }
            }
            line.push('|');
            for o in &n.output {
                if let Some(r) = loader_role(o) {
                    line.push_str(&format!("r{r};"));
                }
            }
            line.push_str(&format!("|{}\n", n.output.len()));
            h.update(line.as_bytes());
            for (j, o) in n.output.iter().enumerate() {
                ids.insert(o.as_str(), format!("n{k}.{j}"));
            }
        }
        h.update(b"out|");
        for o in &f.ends {
            let id = ids
                .get(o)
                .ok_or_else(|| self.err("an output no node returns"))?;
            h.update(id.as_bytes());
            h.update(b",");
        }
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }
}

/// The name the loader finds a node's weight by ([`Graph::node_weight`],
/// [`Graph::has_node`]: suffixes ending in `/MatMul_output_0`), without its
/// first path segment (the stem the graph was exported for) when it has
/// three or more (R3's `/<stem>/backbone/encoders.0/MatMul_output_0`; the
/// pair's `/encoders.0/MatMul_output_0` is whole). Counted in the
/// signature at its node, so each role the loader reads is bound to the
/// node the kind has there, and a renamed or moved one is another
/// structure.
fn loader_role(name: &str) -> Option<&str> {
    if !name.ends_with("/MatMul_output_0") {
        return None;
    }
    let rest = name
        .strip_prefix('/')
        .and_then(|r| r.find('/').map(|i| &r[i..]))
        .filter(|r| r[1..].contains('/'));
    Some(rest.unwrap_or(name))
}

pub(super) fn int64_values(t: &pb::TensorProto) -> Option<Vec<i64>> {
    if t.data_type != INT64 {
        return None;
    }
    if !t.raw_data.is_empty() {
        if !t.raw_data.len().is_multiple_of(8) {
            return None;
        }
        return Some(
            t.raw_data
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| i64::from_le_bytes(*c))
                .collect(),
        );
    }
    Some(t.int64_data.clone())
}

/// Type, shape and value of a stored tensor, whichever field holds it.
fn tensor_digest(t: &pb::TensorProto) -> String {
    let mut h = Sha256::new();
    h.update(t.data_type.to_le_bytes());
    for d in &t.dims {
        h.update(d.to_le_bytes());
    }
    if !t.raw_data.is_empty() {
        h.update(&t.raw_data);
    } else {
        for v in &t.float_data {
            h.update(v.to_le_bytes());
        }
        for v in &t.int64_data {
            h.update(v.to_le_bytes());
        }
        for v in &t.int32_data {
            h.update(v.to_le_bytes());
        }
        for v in &t.double_data {
            h.update(v.to_le_bytes());
        }
    }
    h.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

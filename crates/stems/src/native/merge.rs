//! The merge after the specialists: what it is ([`MergeKind`]), how the
//! engine applies it, and recognising it in a merge graph.
//!
//! Recognition evaluates the graph symbolically: each specialist output
//! the merge reads is a stem, a specialist's stems stacked, or the dry
//! input (from the specialist's frontier, [`super::graph::Frontier`]),
//! and the operators it may use
//! (`Constant`, `Identity`, `Add`, `Sub`, `Unsqueeze`, `Squeeze`,
//! `Gather`, `Concat`) only move whole stems or add and subtract them.
//! The stems output must then be exactly the specialists' stems in
//! order, then the merge's own stem as a kind defines it, so a graph the
//! engine would compute differently is not recognised.

use super::graph::int64_values;
use std::collections::HashMap;
use tract_onnx::pb;

/// How the stems after the specialists' are made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeKind {
    /// One residual stem, `dry − (((s₀ + s₁) + s₂) + …)` over the
    /// specialists' stems in order (a specialist with two head sets
    /// adds two): the stems sum to the input one hop back.
    Residual,
    /// The residual of the first `k` stems with each later stem then
    /// taken away in order, `((dry − (((s₀ + s₁) + …) + s_{k−1})) − s_k)
    /// − …` (the R9 package's Other: the base's Other minus guitar, then
    /// piano). The same sum as [`Self::Residual`] in another order.
    Peeled(usize),
}

/// What a merge input holds, by stem index (over all the specialists'
/// stems in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// Stem `k`, `[1, 2, HOP]`.
    Stem(usize),
    /// Stems `k..k + n` stacked on axis 1, `[1, n, 2, HOP]`.
    Stems(usize, usize),
    /// The input one hop back.
    Dry,
}

impl MergeKind {
    pub fn name(self) -> &'static str {
        match self {
            MergeKind::Residual => "residual",
            MergeKind::Peeled(_) => "peeled residual",
        }
    }

    /// `out` holds the specialists' `n` stems, `[n + 1][2 · HOP]`: write
    /// the merge's after them (in place; `dry` is the input one hop
    /// back).
    pub fn apply(self, out: &mut [f32], dry: &[f32], n: usize) {
        match self {
            MergeKind::Residual => {
                let hop = dry.len();
                let (stems, res) = out.split_at_mut(n * hop);
                for (i, (r, d)) in res[..hop].iter_mut().zip(dry).enumerate() {
                    let mut acc = stems[i];
                    for k in 1..n {
                        acc += stems[k * hop + i];
                    }
                    *r = d - acc;
                }
            }
            MergeKind::Peeled(k) => {
                let hop = dry.len();
                let (stems, res) = out.split_at_mut(n * hop);
                for (i, (r, d)) in res[..hop].iter_mut().zip(dry).enumerate() {
                    let mut acc = stems[i];
                    for j in 1..k {
                        acc += stems[j * hop + i];
                    }
                    let mut v = d - acc;
                    for j in k..n {
                        v -= stems[j * hop + i];
                    }
                    *r = v;
                }
            }
        }
    }
}

/// A `[1, 2, HOP]` value of the merge, as one of the few forms a
/// recognised merge can use (a fixed-size symbol, so shared
/// intermediates cost nothing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sym {
    /// Specialist `k`'s stem.
    Stem(usize),
    Dry,
    /// `((s₀ + s₁) + …) + s_{k−1}`, `k ≥ 2` (each sum in either order:
    /// `+` is exactly commutative, so the engine's order gives the same
    /// samples).
    Fold(usize),
    /// `dry − Fold(k)` (or `dry − s₀` for `k = 1`).
    Residual(usize),
    /// `(Residual(k) − s_k) − … − s_{j−1}`, `j > k`.
    Peeled(usize, usize),
    /// Anything else.
    Other,
}

impl Sym {
    /// The stems a fold holds, if it is one (`s₀` alone is a fold of 1).
    fn fold_len(self) -> Option<usize> {
        match self {
            Sym::Stem(0) => Some(1),
            Sym::Fold(k) => Some(k),
            _ => None,
        }
    }

    fn add(self, b: Sym) -> Sym {
        let grow = |f: Sym, s: Sym| match (f.fold_len(), s) {
            (Some(k), Sym::Stem(j)) if j == k => Some(Sym::Fold(k + 1)),
            _ => None,
        };
        grow(self, b)
            .or_else(|| grow(b, self))
            .unwrap_or(Sym::Other)
    }

    fn sub(self, b: Sym) -> Sym {
        match (self, b, b.fold_len()) {
            (Sym::Dry, _, Some(k)) => Sym::Residual(k),
            (Sym::Residual(k), Sym::Stem(j), _) if j == k => Sym::Peeled(k, k + 1),
            (Sym::Peeled(k, j), Sym::Stem(i), _) if i == j => Sym::Peeled(k, j + 1),
            _ => Sym::Other,
        }
    }
}

#[derive(Clone, Debug)]
enum Val {
    /// `[1, 2, HOP]`.
    Hop(Sym),
    /// `[1, k, 2, HOP]`: stems stacked on axis 1 (at most the output's).
    Stack(Vec<Sym>),
    /// An `int64` constant and its rank.
    Ints(Vec<i64>, usize),
}

/// Constants a merge uses (axes, an index): `int64`, a few values.
fn small_ints(t: &pb::TensorProto) -> Result<Val, String> {
    match int64_values(t) {
        Some(v) if v.len() <= 4 => Ok(Val::Ints(v, t.dims.len())),
        Some(_) => Err("a large constant".into()),
        None => Err("a weight".into()),
    }
}

/// The only attribute of `node`, `name` as an int (`None`: absent;
/// `Err`: any other attribute).
fn int_attr(node: &pb::NodeProto, name: &str) -> Result<Option<i64>, String> {
    match node.attribute.as_slice() {
        [] => Ok(None),
        [a] if a.name == name && a.r#type == 2 => Ok(Some(a.i)),
        _ => Err(format!("{} attributes", node.op_type)),
    }
}

/// The merge kind of `model`, the merge graph: `inputs` names each
/// specialist output it reads and what it holds, `out` the stems output,
/// `n` the specialists' stems.
pub fn recognize(
    model: &pb::ModelProto,
    inputs: &[(&str, Input)],
    out: &str,
    n: usize,
) -> Result<MergeKind, String> {
    let g = model.graph.as_ref().ok_or("no graph")?;
    let mut vals: HashMap<&str, Val> = HashMap::new();
    for &(name, input) in inputs {
        let v = match input {
            Input::Stem(k) => Val::Hop(Sym::Stem(k)),
            Input::Stems(k, c) if k + c <= n => Val::Stack((k..k + c).map(Sym::Stem).collect()),
            Input::Stems(..) => return Err("more stems than the output".into()),
            Input::Dry => Val::Hop(Sym::Dry),
        };
        vals.insert(name, v);
    }
    for t in &g.initializer {
        vals.insert(t.name.as_str(), small_ints(t)?);
    }
    for node in &g.node {
        let arg = |i: usize| -> Result<&Val, String> {
            node.input
                .get(i)
                .and_then(|x| vals.get(x.as_str()))
                .ok_or_else(|| format!("{} input", node.op_type))
        };
        let hop = |i: usize| match arg(i)? {
            Val::Hop(e) => Ok(*e),
            _ => Err(format!("{} of a non-stem", node.op_type)),
        };
        let stack_axis = |a: Option<i64>| matches!(a, Some(1 | -3));
        let v = match node.op_type.as_str() {
            "Constant" => match node.attribute.as_slice() {
                [a] if a.name == "value" => small_ints(a.t.as_ref().ok_or("Constant value")?)?,
                _ => return Err("Constant attributes".into()),
            },
            "Identity" if node.attribute.is_empty() && node.input.len() == 1 => arg(0)?.clone(),
            "Add" | "Sub" if node.attribute.is_empty() && node.input.len() == 2 => {
                let (a, b) = (hop(0)?, hop(1)?);
                Val::Hop(match node.op_type.as_str() {
                    "Add" => a.add(b),
                    _ => a.sub(b),
                })
            }
            "Unsqueeze" | "Squeeze" => {
                let axes = match (node.input.len(), node.attribute.as_slice()) {
                    (2, []) => match arg(1)? {
                        Val::Ints(v, 1) => v.clone(),
                        _ => return Err(format!("{} axes", node.op_type)),
                    },
                    (1, [a]) if a.name == "axes" && a.r#type == 7 => a.ints.clone(),
                    _ => return Err(format!("{} form", node.op_type)),
                };
                if !matches!(axes.as_slice(), [a] if stack_axis(Some(*a))) {
                    return Err(format!("{} axes", node.op_type));
                }
                match (node.op_type.as_str(), arg(0)?) {
                    ("Unsqueeze", Val::Hop(e)) => Val::Stack(vec![*e]),
                    ("Squeeze", Val::Stack(v)) if v.len() == 1 => Val::Hop(v[0]),
                    _ => return Err(format!("{} of a non-stem", node.op_type)),
                }
            }
            "Gather" if node.input.len() == 2 => {
                if !stack_axis(int_attr(node, "axis")?) {
                    return Err("Gather axis".into());
                }
                match (arg(0)?, arg(1)?) {
                    (Val::Stack(v), Val::Ints(j, 0)) if j.len() == 1 => {
                        let j = usize::try_from(j[0])
                            .ok()
                            .filter(|&j| j < v.len())
                            .ok_or("Gather index")?;
                        Val::Hop(v[j])
                    }
                    _ => return Err("Gather form".into()),
                }
            }
            "Concat" => {
                if !stack_axis(int_attr(node, "axis")?) {
                    return Err("Concat axis".into());
                }
                let mut all = Vec::new();
                for i in 0..node.input.len() {
                    match arg(i)? {
                        Val::Stack(v) if all.len() + v.len() <= n + 1 => all.extend(v),
                        Val::Stack(_) => return Err("more stems than the output".into()),
                        _ => return Err("Concat of a non-stem".into()),
                    }
                }
                Val::Stack(all)
            }
            op => return Err(format!("operator {op}")),
        };
        let [o] = node.output.as_slice() else {
            return Err(format!("{} outputs", node.op_type));
        };
        vals.insert(o.as_str(), v);
    }
    if g.output.len() != 1 || g.output[0].name != out {
        return Err("outputs".into());
    }
    let Some(Val::Stack(stems)) = vals.get(out) else {
        return Err("the stems are not stacked stems".into());
    };
    if stems.len() != n + 1 || (0..n).any(|k| stems[k] != Sym::Stem(k)) {
        return Err("the stems are not the specialists' in order".into());
    }
    match stems[n] {
        Sym::Residual(k) if k == n => Ok(MergeKind::Residual),
        Sym::Peeled(k, j) if j == n => Ok(MergeKind::Peeled(k)),
        _ => Err("the last stem is not the residual".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(op: &str, inputs: &[&str], output: &str) -> pb::NodeProto {
        pb::NodeProto {
            op_type: op.into(),
            input: inputs.iter().map(|s| s.to_string()).collect(),
            output: vec![output.into()],
            ..Default::default()
        }
    }

    /// Shared intermediates stay one symbol each: a stem added to itself
    /// sixty-four times over is evaluated at once and is not the
    /// residual.
    #[test]
    fn shared_intermediates_are_bounded() {
        let mut nodes = vec![node("Add", &["s0", "s0"], "x0")];
        for i in 1..64 {
            let (a, o) = (format!("x{}", i - 1), format!("x{i}"));
            nodes.push(node("Add", &[&a, &a], &o));
        }
        nodes.push(node("Sub", &["dry", "x63"], "res"));
        nodes.push(node("Unsqueeze", &["res", "axes"], "res4"));
        let mut cat = node("Concat", &["s04", "res4"], "out");
        cat.attribute.push(pb::AttributeProto {
            name: "axis".into(),
            r#type: 2,
            i: 1,
            ..Default::default()
        });
        nodes.push(cat);
        let model = pb::ModelProto {
            graph: Some(pb::GraphProto {
                node: nodes,
                initializer: vec![pb::TensorProto {
                    name: "axes".into(),
                    dims: vec![1],
                    data_type: 7,
                    int64_data: vec![1],
                    ..Default::default()
                }],
                output: vec![pb::ValueInfoProto {
                    name: "out".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let inputs = [
            ("s0", Input::Stem(0)),
            ("s04", Input::Stems(0, 1)),
            ("dry", Input::Dry),
        ];
        let e = recognize(&model, &inputs, "out", 1).unwrap_err();
        assert!(e.contains("residual"), "{e}");
        // Without the doubling it is the residual of one stem.
        let g = model.graph.as_ref().unwrap();
        let mut ok = model.clone();
        let og = ok.graph.as_mut().unwrap();
        og.node = g.node[64..].to_vec();
        og.node[0].input[1] = "s0".into();
        assert_eq!(recognize(&ok, &inputs, "out", 1), Ok(MergeKind::Residual));
    }
}

//! Static shapes of every tensor a graph computes, before the runtime sees
//! it. The runtime folds constants while it analyses a graph and allocates
//! the result before it can refuse it, so a small file could ask for an
//! arbitrary allocation (a `ConstantOfShape` of a computed shape, an outer
//! product of two constants, a broadcast). Here each allowlisted operator's
//! output shape is inferred from the interface and the stored tensors (with
//! the values of small integer tensors, for shape arithmetic), and every
//! tensor must stay within [`MAX_TENSOR_BYTES`] (what a graph needs in
//! total is bounded by the import helper's memory cap). A shape that cannot
//! be inferred is refused. Sizes count 8 bytes per value whatever the type (an upper
//! bound).

use crate::onnx_check::MAX_TENSOR_BYTES;
use std::collections::BTreeMap;
use tract_onnx::pb;

/// Most dimensions of any tensor.
pub const MAX_RANK: usize = 8;
/// Largest single dimension.
pub const MAX_DIM: u64 = 1 << 31;
/// Longest GRU sequence.
const MAX_SEQUENCE: u64 = 1 << 16;
/// Integer tensors up to this many values keep their values.
const MAX_TRACKED_VALUES: u64 = 64;
const BYTES_PER_VALUE: u64 = 8;

#[derive(Clone, Debug)]
struct Fact {
    shape: Vec<u64>,
    /// The values of a small integer tensor, if known.
    value: Option<Vec<i64>>,
}

impl Fact {
    fn shape(shape: Vec<u64>) -> Fact {
        Fact { shape, value: None }
    }
    fn count(&self) -> Option<u64> {
        self.shape.iter().try_fold(1u64, |a, &d| a.checked_mul(d))
    }
}

type R<T> = Result<T, String>;

fn attr<'a>(n: &'a pb::NodeProto, name: &str) -> Option<&'a pb::AttributeProto> {
    n.attribute.iter().find(|a| a.name == name)
}
fn attr_i(n: &pb::NodeProto, name: &str, default: i64) -> i64 {
    attr(n, name).map_or(default, |a| a.i)
}
fn attr_ints(n: &pb::NodeProto, name: &str) -> Option<Vec<i64>> {
    attr(n, name).map(|a| a.ints.clone())
}
fn attr_s(n: &pb::NodeProto, name: &str) -> String {
    attr(n, name).map_or_else(String::new, |a| String::from_utf8_lossy(&a.s).into_owned())
}

fn axis(a: i64, rank: usize) -> R<usize> {
    let r = rank as i64;
    let v = if a < 0 { a + r } else { a };
    if (0..r).contains(&v) {
        Ok(v as usize)
    } else {
        Err(format!("axis {a} out of range for rank {rank}"))
    }
}

fn dim(v: i64) -> R<u64> {
    u64::try_from(v).map_err(|_| format!("negative size {v}"))
}

/// Rank and every dimension within bounds (so the arithmetic below cannot
/// overflow).
fn bounded(f: &Fact) -> R<()> {
    if f.shape.len() > MAX_RANK {
        return Err(format!("more than {MAX_RANK} dimensions"));
    }
    if f.shape.iter().any(|&d| d > MAX_DIM) {
        return Err("a dimension is too large".into());
    }
    Ok(())
}

fn tensor_fact(t: &pb::TensorProto) -> R<Fact> {
    if t.dims.len() > MAX_RANK {
        return Err(format!(
            "tensor {}: more than {MAX_RANK} dimensions",
            t.name
        ));
    }
    let shape = t.dims.iter().map(|&d| dim(d)).collect::<R<Vec<_>>>()?;
    let mut f = Fact::shape(shape);
    if f.count().is_some_and(|c| c <= MAX_TRACKED_VALUES) {
        f.value = int_values(t);
    }
    Ok(f)
}

fn int_values(t: &pb::TensorProto) -> Option<Vec<i64>> {
    match t.data_type {
        7 if !t.raw_data.is_empty() => Some(
            t.raw_data
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| i64::from_le_bytes(*c))
                .collect(),
        ),
        7 => Some(t.int64_data.clone()),
        6 if !t.raw_data.is_empty() => Some(
            t.raw_data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| i64::from(i32::from_le_bytes(*c)))
                .collect(),
        ),
        6 => Some(t.int32_data.iter().map(|&v| i64::from(v)).collect()),
        _ => None,
    }
}

/// Values of a tensor read at `index(out_multi_index) -> in_offset` for
/// every position of `out` (row-major).
fn remap(out: &[u64], index: impl Fn(&[u64]) -> Option<usize>, v: &[i64]) -> Option<Vec<i64>> {
    let count: u64 = out.iter().product();
    let mut idx = vec![0u64; out.len()];
    let mut res = Vec::with_capacity(count as usize);
    for _ in 0..count {
        res.push(*v.get(index(&idx)?)?);
        for a in (0..out.len()).rev() {
            idx[a] += 1;
            if idx[a] < out[a] {
                break;
            }
            idx[a] = 0;
        }
    }
    Some(res)
}

/// Row-major strides of `shape`.
fn strides(shape: &[u64]) -> Vec<u64> {
    let mut s = vec![1u64; shape.len()];
    for a in (0..shape.len().saturating_sub(1)).rev() {
        s[a] = s[a + 1] * shape[a + 1];
    }
    s
}

/// Numpy broadcasting of shapes.
fn broadcast(shapes: &[&[u64]]) -> R<Vec<u64>> {
    let rank = shapes.iter().map(|s| s.len()).max().unwrap_or(0);
    let mut out = vec![1u64; rank];
    for s in shapes {
        let off = rank - s.len();
        for (i, &d) in s.iter().enumerate() {
            let o = &mut out[off + i];
            if *o == 1 {
                *o = d;
            } else if d != 1 && d != *o {
                return Err(format!("shapes {shapes:?} do not broadcast"));
            }
        }
    }
    Ok(out)
}

/// Elementwise integer arithmetic on known values (same length or a
/// scalar).
fn int_op(a: &[i64], b: &[i64], f: impl Fn(i64, i64) -> Option<i64>) -> Option<Vec<i64>> {
    let n = a.len().max(b.len());
    if !(a.len() == n || a.len() == 1) || !(b.len() == n || b.len() == 1) {
        return None;
    }
    (0..n)
        .map(|i| {
            f(
                a[if a.len() == 1 { 0 } else { i }],
                b[if b.len() == 1 { 0 } else { i }],
            )
        })
        .collect()
}

/// Window output size (Conv, AveragePool).
fn windows(n: &pb::NodeProto, spatial: &[u64], kernel: &[u64]) -> R<Vec<u64>> {
    let k = spatial.len();
    if kernel.len() != k {
        return Err("kernel rank does not match the input".into());
    }
    let strides = attr_ints(n, "strides").unwrap_or_else(|| vec![1; k]);
    let dil = attr_ints(n, "dilations").unwrap_or_else(|| vec![1; k]);
    let pads = attr_ints(n, "pads").unwrap_or_else(|| vec![0; 2 * k]);
    let auto = attr_s(n, "auto_pad");
    let ceil = attr_i(n, "ceil_mode", 0) != 0;
    if strides.len() != k || dil.len() != k || pads.len() != 2 * k {
        return Err("window attributes do not match the input".into());
    }
    (0..k)
        .map(|i| {
            let s = dim(strides[i])?.max(1);
            let d = dim(dil[i])?.max(1);
            let x = spatial[i];
            let eff = d
                .checked_mul(kernel[i].max(1) - 1)
                .and_then(|v| v.checked_add(1))
                .ok_or("window too large")?;
            Ok(match auto.as_str() {
                "SAME_UPPER" | "SAME_LOWER" => x.div_ceil(s),
                "VALID" => (x.saturating_sub(eff)) / s + 1,
                _ => {
                    let padded = x
                        .checked_add(dim(pads[i])?)
                        .and_then(|v| v.checked_add(dim(pads[i + k]).ok()?))
                        .ok_or("padding too large")?;
                    if padded < eff {
                        return Err("window larger than its input".into());
                    }
                    let span = padded - eff;
                    (if ceil { span.div_ceil(s) } else { span / s }) + 1
                }
            })
        })
        .collect()
}

fn reduce(shape: &[u64], axes: Option<Vec<i64>>, keep: bool, noop_empty: bool) -> R<Vec<u64>> {
    if axes.as_ref().is_some_and(|a| a.len() > MAX_RANK) {
        return Err("too many axes".into());
    }
    let axes = match axes {
        Some(a) if !a.is_empty() => a
            .iter()
            .map(|&x| axis(x, shape.len()))
            .collect::<R<Vec<_>>>()?,
        _ if noop_empty => return Ok(shape.to_vec()),
        _ => (0..shape.len()).collect(),
    };
    Ok(shape
        .iter()
        .enumerate()
        .filter_map(|(i, &d)| match (axes.contains(&i), keep) {
            (true, true) => Some(1),
            (true, false) => None,
            _ => Some(d),
        })
        .collect())
}

/// One node's output facts.
/// One node's output facts and the values of any scratch tensor the
/// runtime allocates for it (Conv's unfolded input).
fn infer(n: &pb::NodeProto, ins: &[Option<&Fact>], opset: i64) -> R<(Vec<Fact>, u64)> {
    let mut scratch = 0u64;
    let need = |i: usize| -> R<&Fact> {
        ins.get(i)
            .copied()
            .flatten()
            .ok_or_else(|| format!("input {i} missing"))
    };
    let value = |i: usize, what: &str| -> R<Vec<i64>> {
        need(i)?
            .value
            .clone()
            .ok_or_else(|| format!("the {what} is not known before running"))
    };
    let opt_value = |i: usize| -> R<Option<Vec<i64>>> {
        match ins.get(i).copied().flatten() {
            None => Ok(None),
            Some(f) => f
                .value
                .clone()
                .map(Some)
                .ok_or_else(|| format!("input {i} is not known before running")),
        }
    };
    let x = || need(0);
    let same = |f: &Fact| Fact::shape(f.shape.clone());
    let out = match n.op_type.as_str() {
        "Constant" => {
            // Exactly one value: the runtime and this check must read the
            // same one.
            let [a] = n.attribute.as_slice() else {
                return Err("a constant needs exactly one value attribute".into());
            };
            let f = match a.name.as_str() {
                "value" => tensor_fact(a.t.as_ref().ok_or("no tensor")?)?,
                "value_int" => Fact {
                    shape: vec![],
                    value: Some(vec![a.i]),
                },
                "value_float" => Fact::shape(vec![]),
                "value_ints" => Fact {
                    shape: vec![a.ints.len() as u64],
                    value: Some(a.ints.clone()),
                },
                "value_floats" => Fact::shape(vec![a.floats.len() as u64]),
                other => return Err(format!("unsupported constant {other}")),
            };
            vec![f]
        }
        "Identity" => vec![x()?.clone()],
        "Cast" => {
            let to = attr_i(n, "to", 0);
            if to == 8 {
                return Err("casts to text are not supported".into());
            }
            // Only value-preserving integer casts keep the values (bool or
            // narrowing casts change them).
            let d = x()?;
            let keep = d.value.as_ref().is_some_and(|v| {
                to == 7 || (to == 6 && v.iter().all(|&x| i32::try_from(x).is_ok()))
            });
            vec![Fact {
                shape: d.shape.clone(),
                value: if keep { d.value.clone() } else { None },
            }]
        }
        "Sigmoid" | "Tanh" | "Log" | "Sqrt" | "Softmax" | "Clip" => {
            // Extra inputs (Clip's bounds) must not broadcast the output.
            unchanged_by_extras(x()?, ins)?;
            vec![same(x()?)]
        }
        "Add" | "Sub" | "Mul" | "Div" | "Greater" | "Where" => {
            let shapes: Vec<&[u64]> = (0..n.input.len())
                .map(|i| need(i).map(|f| f.shape.as_slice()))
                .collect::<R<_>>()?;
            let mut f = Fact::shape(broadcast(&shapes)?);
            if let (Some(a), Some(b)) = (
                ins.first()
                    .copied()
                    .flatten()
                    .and_then(|f| f.value.as_ref()),
                ins.get(1).copied().flatten().and_then(|f| f.value.as_ref()),
            ) {
                f.value = match n.op_type.as_str() {
                    "Add" => int_op(a, b, i64::checked_add),
                    "Sub" => int_op(a, b, i64::checked_sub),
                    "Mul" => int_op(a, b, i64::checked_mul),
                    "Div" => int_op(a, b, |p, q| p.checked_div(q)),
                    _ => None,
                };
            }
            vec![f]
        }
        "LayerNormalization" => {
            unchanged_by_extras(x()?, ins)?;
            let s = &x()?.shape;
            let ax = axis(attr_i(n, "axis", -1), s.len())?;
            let stat: Vec<u64> = s
                .iter()
                .enumerate()
                .map(|(i, &d)| if i < ax { d } else { 1 })
                .collect();
            vec![
                Fact::shape(s.clone()),
                Fact::shape(stat.clone()),
                Fact::shape(stat),
            ]
        }
        "Shape" => {
            let s = &x()?.shape;
            let r = s.len() as i64;
            let clampi = |v: i64| (if v < 0 { v + r } else { v }).clamp(0, r) as usize;
            let start = clampi(attr_i(n, "start", 0));
            let end = clampi(attr(n, "end").map_or(r, |a| a.i));
            let v: Vec<i64> = s[start..end.max(start)].iter().map(|&d| d as i64).collect();
            vec![Fact {
                shape: vec![v.len() as u64],
                value: Some(v),
            }]
        }
        "ConstantOfShape" => {
            let v = match ins.first().copied().flatten() {
                None => vec![],
                Some(_) => value(0, "shape")?,
            };
            let mut f = Fact::shape(v.iter().map(|&d| dim(d)).collect::<R<_>>()?);
            let fill = attr(n, "value")
                .and_then(|a| a.t.as_ref())
                .map_or(Some(vec![0]), int_values);
            if let (Some(fill), Some(c)) = (fill, f.count())
                && c <= MAX_TRACKED_VALUES
                && fill.len() == 1
            {
                f.value = Some(vec![fill[0]; c as usize]);
            }
            vec![f]
        }
        "Gather" => {
            let data = x()?;
            let idx = need(1)?;
            let ax = axis(attr_i(n, "axis", 0), data.shape.len())?;
            let mut s = data.shape[..ax].to_vec();
            s.extend_from_slice(&idx.shape);
            s.extend_from_slice(&data.shape[ax + 1..]);
            let mut f = Fact::shape(s);
            if let (Some(d), Some(i)) = (&data.value, &idx.value)
                && data.shape.len() == 1
            {
                let len = d.len() as i64;
                f.value = i
                    .iter()
                    .map(|&k| {
                        let k = if k < 0 { k + len } else { k };
                        d.get(usize::try_from(k).ok()?).copied()
                    })
                    .collect();
            }
            vec![f]
        }
        "Concat" => {
            let parts: Vec<&Fact> = (0..n.input.len()).map(&need).collect::<R<_>>()?;
            let first = &parts.first().ok_or("Concat without inputs")?.shape;
            let ax = axis(attr_i(n, "axis", 0), first.len())?;
            let mut s = first.clone();
            s[ax] = 0;
            for p in &parts {
                if p.shape.len() != first.len() {
                    return Err("Concat of different ranks".into());
                }
                s[ax] = s[ax].checked_add(p.shape[ax]).ok_or("too large")?;
            }
            let mut f = Fact::shape(s);
            if first.len() == 1 {
                f.value = parts
                    .iter()
                    .map(|p| p.value.clone())
                    .collect::<Option<Vec<_>>>()
                    .map(|v| v.concat());
            }
            vec![f]
        }
        "Unsqueeze" | "Squeeze" => {
            let d = x()?;
            let axes = if opset >= 13 {
                opt_value(1)?
            } else {
                attr_ints(n, "axes")
            };
            if axes.as_ref().is_some_and(|a| a.len() > MAX_RANK) {
                return Err("too many axes".into());
            }
            let s = if n.op_type == "Unsqueeze" {
                let axes = axes.ok_or("Unsqueeze without axes")?;
                let rank = d.shape.len() + axes.len();
                let ax = axes.iter().map(|&a| axis(a, rank)).collect::<R<Vec<_>>>()?;
                let mut it = d.shape.iter();
                (0..rank)
                    .map(|i| {
                        if ax.contains(&i) {
                            Ok(1)
                        } else {
                            it.next().copied().ok_or_else(|| "bad axes".to_string())
                        }
                    })
                    .collect::<R<Vec<_>>>()?
            } else {
                let ax = match axes {
                    Some(a) => a
                        .iter()
                        .map(|&v| axis(v, d.shape.len()))
                        .collect::<R<Vec<_>>>()?,
                    None => (0..d.shape.len()).filter(|&i| d.shape[i] == 1).collect(),
                };
                d.shape
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !ax.contains(i))
                    .map(|(_, &v)| v)
                    .collect()
            };
            vec![Fact {
                shape: s,
                value: d.value.clone(),
            }]
        }
        "Reshape" => {
            let d = x()?;
            let target = value(1, "target shape")?;
            let allow_zero = attr_i(n, "allowzero", 0) != 0;
            if target.len() > MAX_RANK {
                return Err(format!("more than {MAX_RANK} dimensions"));
            }
            let total = d.count().ok_or("too large")?;
            let mut s = Vec::with_capacity(target.len());
            let mut infer_at = None;
            for (i, &t) in target.iter().enumerate() {
                match t {
                    -1 if infer_at.is_none() => {
                        infer_at = Some(i);
                        s.push(1);
                    }
                    0 if !allow_zero => s.push(*d.shape.get(i).ok_or("bad reshape")?),
                    t => s.push(dim(t)?),
                }
            }
            let known = s
                .iter()
                .try_fold(1u64, |a, &d| a.checked_mul(d))
                .ok_or("reshape too large")?;
            if let Some(i) = infer_at {
                if known == 0 || total % known != 0 {
                    return Err("bad reshape".into());
                }
                s[i] = total / known;
            } else if known != total {
                return Err("reshape changes the size".into());
            }
            vec![Fact {
                shape: s,
                value: d.value.clone(),
            }]
        }
        "Slice" => {
            let d = x()?;
            let starts = value(1, "slice start")?;
            let ends = value(2, "slice end")?;
            let axes = opt_value(3)?.unwrap_or_else(|| (0..starts.len() as i64).collect());
            let steps = opt_value(4)?.unwrap_or_else(|| vec![1; starts.len()]);
            if ends.len() != starts.len()
                || axes.len() != starts.len()
                || steps.len() != starts.len()
            {
                return Err("slice parameters differ in length".into());
            }
            let mut s = d.shape.clone();
            let mut ranges: Vec<(i64, i64, i64)> =
                d.shape.iter().map(|&n| (0, n as i64, 1)).collect();
            for k in 0..starts.len() {
                let a = axis(axes[k], s.len())?;
                let len = d.shape[a] as i64;
                let step = steps[k];
                if step == 0 {
                    return Err("slice step 0".into());
                }
                let fix = |v: i64| if v < 0 { v.saturating_add(len) } else { v };
                let (st, en) = if step > 0 {
                    (fix(starts[k]).clamp(0, len), fix(ends[k]).clamp(0, len))
                } else {
                    (
                        fix(starts[k]).clamp(0, len - 1),
                        fix(ends[k]).clamp(-1, len - 1),
                    )
                };
                let (st128, en128, step128) = (i128::from(st), i128::from(en), i128::from(step));
                let n = if step > 0 {
                    ((en128 - st128).max(0) + step128 - 1) / step128
                } else {
                    ((st128 - en128).max(0) - step128 - 1) / (-step128)
                };
                s[a] = u64::try_from(n).map_err(|_| "bad slice")?;
                ranges[a] = (st, en, step);
            }
            let mut f = Fact::shape(s);
            if let Some(v) = &d.value {
                let st = strides(&d.shape);
                f.value = remap(
                    &f.shape,
                    |i| {
                        let mut off = 0i128;
                        for (a, &k) in i.iter().enumerate() {
                            let (start, _, step) = ranges[a];
                            off += (i128::from(start) + i128::from(k) * i128::from(step))
                                * i128::from(st[a]);
                        }
                        usize::try_from(off).ok()
                    },
                    v,
                );
            }
            vec![f]
        }
        "Transpose" => {
            let s = &x()?.shape;
            let perm = attr_ints(n, "perm").unwrap_or_else(|| (0..s.len() as i64).rev().collect());
            if perm.len() != s.len() {
                return Err("bad permutation".into());
            }
            let perm = perm
                .iter()
                .map(|&p| axis(p, s.len()))
                .collect::<R<Vec<_>>>()?;
            let mut f = Fact::shape(perm.iter().map(|&a| s[a]).collect());
            if let Some(v) = &x()?.value {
                let st = strides(s);
                f.value = remap(
                    &f.shape,
                    |i| {
                        let off: u64 = i.iter().zip(&perm).map(|(&k, &a)| k * st[a]).sum();
                        usize::try_from(off).ok()
                    },
                    v,
                );
            }
            vec![f]
        }
        "Pad" => {
            let s = &x()?.shape;
            let pads = if opset >= 11 {
                value(1, "padding")?
            } else {
                attr_ints(n, "pads").ok_or("no pads")?
            };
            let axes = opt_value(3)?
                .map(|a| a.iter().map(|&v| axis(v, s.len())).collect::<R<Vec<_>>>())
                .transpose()?
                .unwrap_or_else(|| (0..s.len()).collect());
            let k = axes.len();
            if pads.len() != 2 * k {
                return Err("padding does not match the axes".into());
            }
            let mut out = s.clone();
            for (j, &a) in axes.iter().enumerate() {
                let v = i128::from(s[a]) + i128::from(pads[j]) + i128::from(pads[j + k]);
                out[a] = u64::try_from(v).map_err(|_| "negative padded size")?;
            }
            vec![Fact::shape(out)]
        }
        "ReduceMean" => {
            let s = &x()?.shape;
            let axes = if opset >= 18 {
                opt_value(1)?
            } else {
                attr_ints(n, "axes")
            };
            let keep = attr_i(n, "keepdims", 1) != 0;
            let noop = attr_i(n, "noop_with_empty_axes", 0) != 0;
            vec![Fact::shape(reduce(s, axes, keep, noop)?)]
        }
        "MatMul" => {
            let (a, b) = (&x()?.shape, &need(1)?.shape);
            if a.is_empty() || b.is_empty() {
                return Err("MatMul of a scalar".into());
            }
            let a2: Vec<u64> = if a.len() == 1 {
                vec![1, a[0]]
            } else {
                a.clone()
            };
            let b2: Vec<u64> = if b.len() == 1 {
                vec![b[0], 1]
            } else {
                b.clone()
            };
            let (m, ka) = (a2[a2.len() - 2], a2[a2.len() - 1]);
            let (kb, nn) = (b2[b2.len() - 2], b2[b2.len() - 1]);
            if ka != kb {
                return Err("MatMul inner sizes differ".into());
            }
            let mut s = broadcast(&[&a2[..a2.len() - 2], &b2[..b2.len() - 2]])?;
            if a.len() > 1 {
                s.push(m);
            }
            if b.len() > 1 {
                s.push(nn);
            }
            vec![Fact::shape(s)]
        }
        "Gemm" => {
            let (a, b) = (&x()?.shape, &need(1)?.shape);
            if a.len() != 2 || b.len() != 2 {
                return Err("Gemm needs matrices".into());
            }
            let m = if attr_i(n, "transA", 0) != 0 {
                a[1]
            } else {
                a[0]
            };
            let nn = if attr_i(n, "transB", 0) != 0 {
                b[0]
            } else {
                b[1]
            };
            // The runtime broadcasts C into the output: it must not grow it.
            if let Some(c) = ins.get(2).copied().flatten()
                && broadcast(&[&[m, nn], &c.shape])? != [m, nn]
            {
                return Err("C would enlarge the output".into());
            }
            vec![Fact::shape(vec![m, nn])]
        }
        "Conv" => {
            let (xs, w) = (&x()?.shape, &need(1)?.shape);
            if xs.len() < 3 || w.len() != xs.len() {
                return Err("Conv ranks".into());
            }
            let kernel = w[2..].to_vec();
            // The runtime takes the kernel from the weights: an attribute
            // that says otherwise is refused rather than trusted.
            if let Some(k) = attr_ints(n, "kernel_shape")
                && k.iter().map(|&v| dim(v)).collect::<R<Vec<_>>>()? != kernel
            {
                return Err("kernel_shape does not match the weights".into());
            }
            let group = dim(attr_i(n, "group", 1))?.max(1);
            if w[1].checked_mul(group) != Some(xs[1]) || w[0] % group != 0 {
                return Err("channels and groups do not match the weights".into());
            }
            let spatial = windows(n, &xs[2..], &kernel)?;
            // The runtime unfolds the input (batch × group × the kernel's
            // inputs × output positions) before it multiplies.
            scratch = [xs[0], group, w[1]]
                .iter()
                .chain(&kernel)
                .chain(&spatial)
                .try_fold(1u64, |a, &d| a.checked_mul(d))
                .ok_or("Conv scratch too large")?;
            let mut s = vec![xs[0], w[0]];
            s.extend(spatial);
            vec![Fact::shape(s)]
        }
        "AveragePool" => {
            let xs = &x()?.shape;
            if xs.len() < 3 {
                return Err("AveragePool rank".into());
            }
            let kernel = attr_ints(n, "kernel_shape")
                .ok_or("no kernel")?
                .iter()
                .map(|&v| dim(v))
                .collect::<R<Vec<_>>>()?;
            let mut s = xs[..2].to_vec();
            s.extend(windows(n, &xs[2..], &kernel)?);
            vec![Fact::shape(s)]
        }
        "GRU" => {
            let (xs, w, r) = (&x()?.shape, &need(1)?.shape, &need(2)?.shape);
            if xs.len() != 3 || w.len() != 3 || r.len() != 3 {
                return Err("GRU ranks".into());
            }
            // The runtime takes the hidden size from R: the attribute and
            // the other weights must agree with it.
            let hidden = r[2];
            let gates = hidden.checked_mul(3).ok_or("GRU too large")?;
            if attr(n, "hidden_size").is_some_and(|a| dim(a.i).ok() != Some(hidden))
                || r[1] != gates
                || w[1] != gates
                || w[0] != r[0]
                || xs[2] != w[2]
            {
                return Err("hidden_size and the weights disagree".into());
            }
            let dirs = w[0];
            let batch_first = attr_i(n, "layout", 0) != 0;
            let (seq, batch) = if batch_first {
                (xs[1], xs[0])
            } else {
                (xs[0], xs[1])
            };
            if seq > MAX_SEQUENCE {
                return Err("GRU sequence too long".into());
            }
            let (y, yh) = if batch_first {
                (vec![batch, seq, dirs, hidden], vec![batch, dirs, hidden])
            } else {
                (vec![seq, dirs, batch, hidden], vec![dirs, batch, hidden])
            };
            vec![Fact::shape(y), Fact::shape(yh)]
        }
        "DFT" => {
            let s = &x()?.shape;
            let len = opt_value(1)?.and_then(|v| v.first().copied());
            let ax = if opset >= 20 {
                opt_value(2)?.and_then(|v| v.first().copied()).unwrap_or(-2)
            } else {
                attr_i(n, "axis", 1)
            };
            let a = axis(ax, s.len())?;
            let mut out = s.clone();
            let nlen = match len {
                Some(l) => dim(l)?,
                None => s[a],
            };
            if attr_i(n, "onesided", 0) != 0 && attr_i(n, "inverse", 0) != 0 {
                return Err("an inverse one-sided DFT is not supported".into());
            }
            out[a] = if attr_i(n, "onesided", 0) != 0 {
                nlen / 2 + 1
            } else {
                nlen
            };
            *out.last_mut().ok_or("DFT rank")? = 2;
            vec![Fact::shape(out)]
        }
        other => return Err(format!("no shape rule for {other}")),
    };
    Ok((out, scratch))
}

/// Inputs after the first must broadcast into it unchanged (the runtime
/// broadcasts them, so a larger one would enlarge the output).
fn unchanged_by_extras(x: &Fact, ins: &[Option<&Fact>]) -> R<()> {
    for f in ins.iter().skip(1).flatten() {
        if broadcast(&[&x.shape, &f.shape])? != x.shape {
            return Err("an input would enlarge the output".into());
        }
    }
    Ok(())
}

/// Infer every tensor's shape in `g` from the interface `inputs` and the
/// stored tensors, and check the budgets. Returns the upper-bound bytes of
/// every non-initializer tensor the graph computes or holds as an input
/// (including scratch), for the loaded-model memory check.
pub fn check(g: &pb::GraphProto, inputs: &[(String, Vec<usize>)], opset: i64) -> R<u64> {
    let mut facts: BTreeMap<&str, Fact> = BTreeMap::new();
    let mut activation_bytes = 0u64;
    let bytes_of = |what: &str, f: &Fact| -> R<u64> {
        f.count()
            .and_then(|c| c.checked_mul(BYTES_PER_VALUE))
            .filter(|b| *b <= MAX_TENSOR_BYTES)
            .ok_or_else(|| format!("{what}: a tensor is too large"))
    };
    for t in &g.initializer {
        let f = tensor_fact(t)?;
        bounded(&f).map_err(|e| format!("{}: {e}", t.name))?;
        bytes_of(&t.name, &f)?;
        facts.insert(t.name.as_str(), f);
    }
    for (name, s) in inputs {
        let f = Fact::shape(s.iter().map(|&d| d as u64).collect());
        bounded(&f).map_err(|e| format!("{name}: {e}"))?;
        activation_bytes = activation_bytes.saturating_add(bytes_of(name, &f)?);
        facts.insert(name.as_str(), f);
    }
    for n in &g.node {
        let ins: Vec<Option<&Fact>> = n
            .input
            .iter()
            .map(|i| {
                if i.is_empty() {
                    Ok(None)
                } else {
                    facts.get(i.as_str()).map(Some).ok_or_else(|| {
                        format!("{}: input {i} is not computed before it", n.op_type)
                    })
                }
            })
            .collect::<R<_>>()?;
        let (outs, scratch) =
            infer(n, &ins, opset).map_err(|e| format!("{} ({}): {e}", n.op_type, n.name))?;
        if scratch > 0 {
            let bytes = bytes_of("scratch", &Fact::shape(vec![scratch]))
                .map_err(|e| format!("{} ({}): {e}", n.op_type, n.name))?;
            activation_bytes = activation_bytes.saturating_add(bytes);
        }
        for (name, mut f) in n.output.iter().zip(outs) {
            if name.is_empty() {
                continue;
            }
            if f.count().is_none_or(|c| c > MAX_TRACKED_VALUES) {
                f.value = None;
            }
            bounded(&f).map_err(|e| format!("{} ({}): {e}", n.op_type, n.name))?;
            let bytes =
                bytes_of(name, &f).map_err(|e| format!("{} ({}): {e}", n.op_type, n.name))?;
            activation_bytes = activation_bytes.saturating_add(bytes);
            facts.insert(name.as_str(), f);
        }
    }
    Ok(activation_bytes)
}

//! The runtime behind the separation: [`StemBackend`] runs one graph call,
//! [`TractGraph`] is the tract (pure Rust) implementation. Another runtime
//! (ONNX Runtime in a helper process) can implement the trait later.

use crate::onnx_check::{GraphInfo, MAX_TENSOR_BYTES};
use std::sync::Arc;
use tract_onnx::pb;
use tract_onnx::prelude::*;

/// One graph's call: inputs in the order given at build, outputs in the
/// order asked for.
pub trait StemBackend: Send {
    fn run(&mut self, inputs: &[&[f32]]) -> Result<Vec<Vec<f32>>, String>;
    /// Input shapes, in call order.
    fn input_shapes(&self) -> &[Vec<usize>];
}

/// A graph built by tract with fixed input shapes.
pub struct TractGraph {
    plan: Arc<TypedRunnableModel>,
    shapes: Vec<Vec<usize>>,
    /// For each requested output, its index in the graph's outputs.
    outputs: Vec<usize>,
    where_: String,
}

impl TractGraph {
    /// Build `proto` (already checked, `info` its interface) to take
    /// `inputs` in this order and return `outputs` in this order.
    pub fn build(
        proto: &pb::ModelProto,
        info: &GraphInfo,
        inputs: &[&str],
        outputs: &[&str],
        where_: &str,
    ) -> Result<TractGraph, String> {
        let e = |m: String| format!("{where_}: {m}");
        if inputs.len() != info.inputs.len() {
            return Err(e(format!(
                "{} inputs, the model declares {}",
                info.inputs.len(),
                inputs.len()
            )));
        }
        let mut shapes = Vec::with_capacity(inputs.len());
        for name in inputs {
            shapes.push(
                info.input(name)
                    .ok_or_else(|| e(format!("no input {name}")))?
                    .to_vec(),
            );
        }
        let out_idx = outputs
            .iter()
            .map(|o| {
                info.outputs
                    .iter()
                    .position(|(n, _)| n == o)
                    .ok_or_else(|| e(format!("no output {o}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let typed = || -> TractResult<TypedModel> {
            let mut m = tract_onnx::onnx().model_for_proto_model(proto)?;
            m.set_input_names(inputs.iter().copied())?;
            for (i, s) in shapes.iter().enumerate() {
                m.set_input_fact(i, f32::fact(s).into())?;
            }
            m.into_typed()
        };
        let typed = contain(typed, where_)?;
        // Every tensor the graph computes has a known, bounded size before
        // the runtime optimizes or runs it.
        check_memory(&typed).map_err(e)?;
        let plan = contain(|| typed.into_optimized()?.into_runnable(), where_)?;
        Ok(TractGraph {
            plan,
            shapes,
            outputs: out_idx,
            where_: where_.to_string(),
        })
    }
}

/// Run a runtime step; a malformed graph can panic inside it: contain it.
fn contain<T>(f: impl FnOnce() -> TractResult<T>, where_: &str) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| format!("{where_}: the runtime failed on this graph"))?
        .map_err(|err| format!("{where_}: cannot build ({err})"))
}

/// Each computed tensor's size must be concrete and within
/// [`MAX_TENSOR_BYTES`].
pub fn check_memory(m: &TypedModel) -> Result<(), String> {
    for node in &m.nodes {
        for o in &node.outputs {
            let Some(shape) = o.fact.shape.as_concrete() else {
                return Err(format!("{}: a tensor of unknown size", node.name));
            };
            shape
                .iter()
                .try_fold(o.fact.datum_type.size_of() as u64, |a, &d| {
                    a.checked_mul(d as u64)
                })
                .filter(|b| *b <= MAX_TENSOR_BYTES)
                .ok_or_else(|| format!("{}: a tensor is too large", node.name))?;
        }
    }
    Ok(())
}

impl StemBackend for TractGraph {
    fn run(&mut self, inputs: &[&[f32]]) -> Result<Vec<Vec<f32>>, String> {
        let mut tv: TVec<TValue> = TVec::with_capacity(inputs.len());
        for (v, s) in inputs.iter().zip(&self.shapes) {
            let t = Tensor::from_shape(s, v)
                .map_err(|err| format!("{}: input shape ({err})", self.where_))?;
            tv.push(t.into());
        }
        let outs = self
            .plan
            .run(tv)
            .map_err(|err| format!("{}: run failed ({err})", self.where_))?;
        let mut res = Vec::with_capacity(self.outputs.len());
        for &i in &self.outputs {
            let o = outs
                .get(i)
                .ok_or_else(|| format!("{}: missing output", self.where_))?;
            let s = o
                .try_as_plain_ram()
                .and_then(|p| p.as_slice::<f32>())
                .map_err(|err| format!("{}: output type ({err})", self.where_))?;
            res.push(s.to_vec());
        }
        Ok(res)
    }

    fn input_shapes(&self) -> &[Vec<usize>] {
        &self.shapes
    }
}

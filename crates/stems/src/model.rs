//! Loading a model folder and running it at the model rate.
//!
//! [`check_model`] reads the native bundle or checks every ONNX graph ([`crate::onnx_check`])
//! and its interface against the manifest (audio shapes, exact state
//! pairs, merge wiring, the partition's `mag → masks`), then builds the
//! graphs. [`Separator`] streams stereo frames through them in hops: split
//! first stages run their specialists on helper threads (one graph each),
//! the merge on the caller's thread, then the optional STFT partition
//! ([`crate::partition`]). Its output frame `n` holds the stems of input
//! frame `n`: the model's own delay is taken out, so the stems are aligned
//! with the input and only lag it in time.

use crate::backend::{StemBackend, TractGraph};
use crate::manifest::{Manifest, PART_BINS, PART_DELAY, PART_MASKS, Stage1, StatePair};
use crate::onnx_check::{self, GraphInfo, MAX_MODEL_BYTES};
use crate::partition::Partition;
use audivane_protocol::ipc::StemsLayout;
use audivane_protocol::ipc::{StemsEngineKind, StemsPrecision};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc;

/// Set flush-to-zero and denormals-are-zero on this thread (recurrent
/// state decaying into denormals is slow on x86).
pub fn ftz_daz() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: only the FTZ and DAZ bits of this thread's MXCSR change.
    #[allow(deprecated)]
    unsafe {
        use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
        _mm_setcsr(_mm_getcsr() | 0x8040);
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// A graph read, hash-checked and checked, not built yet.
pub struct CheckedGraph {
    pub proto: tract_onnx::pb::ModelProto,
    pub info: GraphInfo,
    pub file: String,
}

/// Read `file` from `dir`, check size and hash against the manifest and
/// check the graph. The bundled model's graphs are not hashed: they are
/// ours, pinned at packaging, and a changed one still has to pass the
/// graph checks and the native engine's recognition and sanity run.
pub fn read_graph(
    dir: &Path,
    m: &Manifest,
    file: &str,
    fix_t: bool,
) -> Result<CheckedGraph, String> {
    read_graph_with(dir, m, file, fix_t, |_| Ok(()))
}

/// [`read_graph`] with a callback called with the graph's wire-decoded cost
/// after its encoding is walked and before it is decoded.
fn read_graph_with(
    dir: &Path,
    m: &Manifest,
    file: &str,
    fix_t: bool,
    before_decode: impl FnOnce(u64) -> Result<(), String>,
) -> Result<CheckedGraph, String> {
    let entry = m
        .files
        .get(file)
        .ok_or_else(|| format!("{file}: not in the manifest"))?;
    let bytes = crate::safe_fs::read(dir, file, onnx_check::MAX_FILE_BYTES)?;
    if bytes.len() as u64 != entry.bytes {
        return Err(format!("{file}: size changed"));
    }
    if !crate::bundled::is_bundled_id(&m.id) && sha256_hex(&bytes) != entry.sha256 {
        return Err(format!("{file}: contents changed (hash mismatch)"));
    }
    let mut fixed = BTreeMap::new();
    if fix_t {
        fixed.insert("T".to_string(), 1);
    }
    let (proto, info) = onnx_check::check_graph_with(&bytes, file, &fixed, before_decode)?;
    Ok(CheckedGraph {
        proto,
        info,
        file: file.to_string(),
    })
}

fn want_shape(got: Option<&[usize]>, want: &[usize], what: &str) -> Result<(), String> {
    match got {
        Some(s) if s == want => Ok(()),
        Some(s) => Err(format!("{what}: shape {s:?}, expected {want:?}")),
        None => Err(format!("{what}: missing")),
    }
}

/// `g`'s inputs are the audio, `states` and the `context` inputs (each
/// with the shape of the state it takes), with matching state outputs.
fn check_states(
    g: &CheckedGraph,
    states: &[StatePair],
    audio_in: &str,
    context: &[(&str, &[usize])],
) -> Result<usize, String> {
    let mut values = 0usize;
    // Context buffers are held per graph too, so they count toward the cap.
    let mut held = 0usize;
    let mut expected: Vec<&str> = vec![audio_in];
    for &(c, shape) in context {
        want_shape(g.info.input(c), shape, &format!("{}: context {c}", g.file))?;
        held += shape.iter().product::<usize>();
        expected.push(c);
    }
    for s in states {
        want_shape(
            g.info.input(&s.input),
            &s.shape,
            &format!("{}: state {}", g.file, s.input),
        )?;
        want_shape(
            g.info.output(&s.output),
            &s.shape,
            &format!("{}: next state {}", g.file, s.output),
        )?;
        values += s.shape.iter().product::<usize>();
        expected.push(&s.input);
    }
    let mut declared: Vec<&str> = g.info.inputs.iter().map(|(n, _)| n.as_str()).collect();
    declared.sort_unstable();
    expected.sort_unstable();
    if declared != expected {
        return Err(format!(
            "{}: inputs {declared:?} do not match the audio input and states",
            g.file
        ));
    }
    if values + held > onnx_check::MAX_STATE_VALUES {
        return Err(format!("{}: state too large", g.file));
    }
    Ok(values)
}

/// Checked ONNX graphs or a hash-checked native tensor pair, ready to build.
pub struct CheckedModel {
    native_bundle: Option<crate::bundled::NativeBundle>,
    pub manifest: Manifest,
    pub stage1: Vec<CheckedGraph>,
    pub merge: Option<CheckedGraph>,
    pub stage2: Option<CheckedGraph>,
}

impl CheckedModel {
    /// Upper-bound bytes of the graphs' activations (all non-initializer
    /// tensors and scratch the shape check inferred).
    pub fn activation_bytes(&self) -> u64 {
        let stage1: u64 = self.stage1.iter().map(|g| g.info.activation_bytes).sum();
        let merge = self.merge.as_ref().map_or(0, |g| g.info.activation_bytes);
        let stage2 = self.stage2.as_ref().map_or(0, |g| g.info.activation_bytes);
        stage1.saturating_add(merge).saturating_add(stage2)
    }
}

/// Check a model folder against its manifest (hashes, graphs,
/// interface). `layout` six also needs and checks the partition.
pub fn check_model(dir: &Path, m: &Manifest, with_stage2: bool) -> Result<CheckedModel, String> {
    check_model_with(dir, m, with_stage2, |_, _| Ok(()))
}

/// [`check_model`] with a callback called before each graph is decoded,
/// with its file name and the wire-computed decoded size (an import's memory
/// check).
pub fn check_model_with(
    dir: &Path,
    m: &Manifest,
    with_stage2: bool,
    mut before_graph: impl FnMut(&str, u64) -> Result<(), String>,
) -> Result<CheckedModel, String> {
    m.check()?;
    if m.total_bytes() > MAX_MODEL_BYTES {
        return Err(format!("model larger than {} MB", MAX_MODEL_BYTES >> 20));
    }
    let hop = m.hop as usize;
    let k = m.stems.len();
    let audio_in_shape = [1, 2, hop];
    let audio_out_shape = [1, k, 2, hop];
    let mut out = CheckedModel {
        native_bundle: None,
        manifest: m.clone(),
        stage1: Vec::new(),
        merge: None,
        stage2: None,
    };
    match &m.stage1 {
        Stage1::R45 | Stage1::R48 => out.native_bundle = Some(crate::bundled::read_native(dir, m)?),
        Stage1::Combined { file, states } => {
            let g = read_graph_with(dir, m, file, false, |cost| before_graph(file, cost))?;
            want_shape(
                g.info.input(&m.audio_in),
                &audio_in_shape,
                &format!("{file}: audio input"),
            )?;
            want_shape(
                g.info.output(&m.audio_out),
                &audio_out_shape,
                &format!("{file}: stems output"),
            )?;
            check_states(&g, states, &m.audio_in, &[])?;
            out.stage1.push(g);
        }
        Stage1::Split {
            specialists,
            merge,
            merge_inputs,
        } => {
            let mut produced: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for sp in specialists {
                let g =
                    read_graph_with(dir, m, &sp.file, false, |cost| before_graph(&sp.file, cost))?;
                want_shape(
                    g.info.input(&m.audio_in),
                    &audio_in_shape,
                    &format!("{}: audio input", sp.file),
                )?;
                let context = sp
                    .context
                    .iter()
                    .map(|c| {
                        crate::manifest::context_source(specialists, c)
                            .map(|(_, s)| (c.as_str(), s.shape.as_slice()))
                            .ok_or_else(|| format!("{}: context {c}", sp.file))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                check_states(&g, &sp.states, &m.audio_in, &context)?;
                for o in &sp.outputs {
                    let s = g
                        .info
                        .output(o)
                        .ok_or_else(|| format!("{}: no output {o}", sp.file))?;
                    produced.insert(o.clone(), s.to_vec());
                }
                out.stage1.push(g);
            }
            let g = read_graph_with(dir, m, merge, false, |cost| before_graph(merge, cost))?;
            let mut declared: Vec<&str> = g.info.inputs.iter().map(|(n, _)| n.as_str()).collect();
            let mut wanted: Vec<&str> = merge_inputs.iter().map(String::as_str).collect();
            declared.sort_unstable();
            wanted.sort_unstable();
            if declared != wanted {
                return Err(format!(
                    "{merge}: inputs do not match the specialists' outputs"
                ));
            }
            for i in merge_inputs {
                want_shape(
                    g.info.input(i),
                    &produced[i],
                    &format!("{merge}: input {i}"),
                )?;
            }
            want_shape(
                g.info.output(&m.audio_out),
                &audio_out_shape,
                &format!("{merge}: stems output"),
            )?;
            out.merge = Some(g);
        }
    }
    if with_stage2 {
        let p = m
            .stage2
            .as_ref()
            .ok_or("six stems need a model with a partition stage")?;
        let g = read_graph_with(dir, m, &p.file, true, |cost| before_graph(&p.file, cost))?;
        want_shape(
            g.info.input("mag"),
            &[1, 1, PART_BINS],
            &format!("{}: mag", p.file),
        )?;
        want_shape(g.info.input("h"), &p.state_shape, &format!("{}: h", p.file))?;
        want_shape(
            g.info.output("masks"),
            &[1, 1, PART_MASKS, PART_BINS],
            &format!("{}: masks", p.file),
        )?;
        want_shape(
            g.info.output("next_h"),
            &p.state_shape,
            &format!("{}: next_h", p.file),
        )?;
        if g.info.inputs.len() != 2 {
            return Err(format!("{}: inputs other than mag and h", p.file));
        }
        out.stage2 = Some(g);
    }
    Ok(out)
}

/// A first-stage graph with its states.
struct Stateful {
    graph: Box<dyn StemBackend>,
    states: Vec<Vec<f32>>,
    /// Outputs after the next states (the stems, or a specialist's merge
    /// inputs).
    extra: usize,
    /// Context inputs after the states.
    context: usize,
    /// States other specialists take as context: each hop returns their
    /// next values after the extra outputs.
    exports: Vec<usize>,
}

impl Stateful {
    fn build(
        g: &CheckedGraph,
        audio_in: &str,
        states: &[StatePair],
        context: &[String],
        extra: &[&str],
    ) -> Result<Self, String> {
        let mut ins: Vec<&str> = vec![audio_in];
        ins.extend(states.iter().map(|s| s.input.as_str()));
        ins.extend(context.iter().map(String::as_str));
        let mut outs: Vec<&str> = states.iter().map(|s| s.output.as_str()).collect();
        outs.extend_from_slice(extra);
        let graph = TractGraph::build(&g.proto, &g.info, &ins, &outs, &g.file)?;
        Ok(Stateful {
            graph: Box::new(graph),
            states: states
                .iter()
                .map(|s| vec![0.0; s.shape.iter().product()])
                .collect(),
            extra: extra.len(),
            context: context.len(),
            exports: Vec::new(),
        })
    }

    fn reset(&mut self) {
        for s in &mut self.states {
            s.fill(0.0);
        }
    }

    /// One hop with the context inputs `ctx`: returns the extra outputs,
    /// then the exported next states.
    fn step(&mut self, chunk: &[f32], ctx: &[Vec<f32>]) -> Result<Vec<Vec<f32>>, String> {
        if ctx.len() != self.context {
            return Err("unexpected context count".into());
        }
        let mut ins: Vec<&[f32]> = Vec::with_capacity(1 + self.states.len() + ctx.len());
        ins.push(chunk);
        ins.extend(self.states.iter().map(Vec::as_slice));
        ins.extend(ctx.iter().map(Vec::as_slice));
        let mut outs = self.graph.run(&ins)?;
        let n = self.states.len();
        if outs.len() != n + self.extra {
            return Err("unexpected output count".into());
        }
        let mut extra = outs.split_off(n);
        for (s, o) in self.states.iter_mut().zip(outs) {
            if s.len() != o.len() || !o.iter().all(|v| v.is_finite()) {
                return Err("invalid next state".into());
            }
            *s = o;
        }
        extra.extend(self.exports.iter().map(|&i| self.states[i].clone()));
        Ok(extra)
    }
}

enum Job {
    /// The hop's audio and context inputs.
    Hop(Vec<f32>, Vec<Vec<f32>>),
    Reset,
}

/// A specialist on its own thread.
struct Helper {
    jobs: mpsc::Sender<Job>,
    results: mpsc::Receiver<Result<Vec<Vec<f32>>, String>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Helper {
    fn spawn(mut s: Stateful, name: String) -> Result<Helper, String> {
        let (jtx, jrx) = mpsc::channel::<Job>();
        let (rtx, rrx) = mpsc::channel();
        let thread = crate::worker::thread_builder(format!("stems-{name}"))
            .spawn(move || {
                ftz_daz();
                crate::worker::raise_priority();
                while let Ok(job) = jrx.recv() {
                    match job {
                        Job::Reset => s.reset(),
                        Job::Hop(chunk, ctx) => {
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                s.step(&chunk, &ctx)
                            }))
                            .unwrap_or_else(|_| Err("a specialist panicked".into()));
                            if rtx.send(r).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("cannot start a worker thread ({e})"))?;
        Ok(Helper {
            jobs: jtx,
            results: rrx,
            thread: Some(thread),
        })
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let (tx, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.jobs, tx));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Where a specialist runs.
#[derive(Clone, Copy)]
enum Place {
    Local(usize),
    Helper(usize),
}

/// Bound scratch space even when a custom first stage is attached.
pub(crate) const MAX_BATCH: usize = 8;

/// The first stage behind one interface: tract ([`TractStage`]) or the
/// native engine ([`crate::native::NativeEngine`]). Both give the same
/// alignment and hop, so the stage's delay does not depend on which runs.
pub trait Stage1Engine: Send {
    /// One hop of planar `[2][hop]` input into `out`, `[stem][2][hop]`.
    fn step(&mut self, planar: &[f32], out: &mut [f32]) -> Result<(), String>;
    /// Select the direct outputs once at construction. ONNX first stages
    /// have a fixed output set and any partition happens downstream.
    fn configure_layout(&mut self, _layout: StemsLayout) -> Result<(), String> {
        Ok(())
    }
    /// Maximum number of already complete hops that can share a call.
    fn max_batch(&self) -> usize {
        1
    }
    /// Hop-major batches of planar inputs and stem outputs, in stream order.
    fn step_batch(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String> {
        self.step(input, out)
    }
    /// Back to zero state.
    fn reset(&mut self);
    /// Threads it runs on (the caller's included).
    fn threads(&self) -> usize;
    fn describe(&self) -> EngineInfo;
}

/// What runs a first stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineInfo {
    pub kind: StemsEngineKind,
    /// Full or Efficient (tract is always Full).
    pub precision: StemsPrecision,
    pub threads: usize,
}

/// How to build a first stage: the engine (tract, or native at a
/// precision) and its threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub kind: StemsEngineKind,
    pub precision: StemsPrecision,
    pub threads: Threads,
}

impl Plan {
    pub fn tract(threads: Threads) -> Plan {
        Plan {
            kind: StemsEngineKind::Tract,
            precision: StemsPrecision::Full,
            threads,
        }
    }

    pub fn native(precision: StemsPrecision, threads: Threads) -> Plan {
        Plan {
            kind: StemsEngineKind::Native,
            precision,
            threads,
        }
    }
}

impl From<Threads> for Plan {
    fn from(t: Threads) -> Plan {
        Plan::tract(t)
    }
}

/// Build the first stage of `checked` as `plan` says.
pub fn build_stage1(checked: &CheckedModel, plan: Plan) -> Result<Box<dyn Stage1Engine>, String> {
    if let Some(bundle) = &checked.native_bundle {
        if plan != Plan::native(StemsPrecision::Full, Threads::One) {
            return Err("native tensor bundles require one thread at full precision".into());
        }
        let net = crate::tensor::TensorEngine::load(&bundle.directory, &bundle.payload)?;
        if net.alignment() != checked.manifest.alignment as usize {
            return Err("native tensor alignment disagrees with the manifest".into());
        }
        return Ok(Box::new(net));
    }
    match plan.kind {
        StemsEngineKind::Tract => tract_stage(checked, plan.threads),
        StemsEngineKind::Native => Ok(Box::new(crate::native::NativeEngine::build(
            checked,
            plan.precision,
            plan.threads,
        )?)),
    }
}

/// The tract first stage of `checked`.
pub fn tract_stage(
    checked: &CheckedModel,
    threads: Threads,
) -> Result<Box<dyn Stage1Engine>, String> {
    Ok(Box::new(TractStage::build(checked, threads)?))
}

/// The first stage on tract: the combined graph, or the specialists
/// (helper threads when split) and the merge graph.
pub struct TractStage {
    run: Stage1Run,
}

impl TractStage {
    pub fn build(checked: &CheckedModel, threads: Threads) -> Result<TractStage, String> {
        let m = &checked.manifest;
        let audio_out = m.audio_out.as_str();
        let run = match &m.stage1 {
            Stage1::R45 | Stage1::R48 => {
                return Err("native tensor bundles cannot run on tract".into());
            }
            Stage1::Combined { states, .. } => Stage1Run::Combined(Stateful::build(
                &checked.stage1[0],
                &m.audio_in,
                states,
                &[],
                &[audio_out],
            )?),
            Stage1::Split {
                specialists,
                merge_inputs,
                ..
            } => {
                let mg = checked.merge.as_ref().ok_or("no merge graph")?;
                let ins: Vec<&str> = merge_inputs.iter().map(String::as_str).collect();
                let merge = TractGraph::build(&mg.proto, &mg.info, &ins, &[audio_out], &mg.file)?;
                let wiring = merge_inputs
                    .iter()
                    .map(|i| {
                        specialists
                            .iter()
                            .enumerate()
                            .find_map(|(s, sp)| {
                                sp.outputs.iter().position(|o| o == i).map(|p| (s, p))
                            })
                            .ok_or_else(|| format!("merge input {i} has no specialist"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let mut local = Vec::new();
                let mut helpers = Vec::new();
                let mut places = Vec::new();
                let mut built = Vec::with_capacity(specialists.len());
                for (sp, g) in specialists.iter().zip(&checked.stage1) {
                    let extra: Vec<&str> = sp.outputs.iter().map(String::as_str).collect();
                    built.push(Stateful::build(
                        g,
                        &m.audio_in,
                        &sp.states,
                        &sp.context,
                        &extra,
                    )?);
                }
                // Each context input: the source's exported state.
                let mut context = Vec::with_capacity(specialists.len());
                let mut ctx = Vec::with_capacity(specialists.len());
                for sp in specialists {
                    let mut wires = Vec::with_capacity(sp.context.len());
                    let mut vals = Vec::with_capacity(sp.context.len());
                    for c in &sp.context {
                        let (src, st) = crate::manifest::context_source(specialists, c)
                            .ok_or_else(|| format!("context {c} has no specialist"))?;
                        let j = specialists[src]
                            .states
                            .iter()
                            .position(|s| s.input == *c)
                            .ok_or("context state")?;
                        let e = &mut built[src].exports;
                        let at = e.iter().position(|&x| x == j).unwrap_or_else(|| {
                            e.push(j);
                            e.len() - 1
                        });
                        wires.push((src, built[src].extra + at));
                        vals.push(vec![0.0; st.shape.iter().product()]);
                    }
                    context.push(wires);
                    ctx.push(vals);
                }
                for (n, (sp, s)) in specialists.iter().zip(built).enumerate() {
                    if threads == Threads::Split && n > 0 {
                        places.push(Place::Helper(helpers.len()));
                        helpers.push(Helper::spawn(s, sp.name.clone())?);
                    } else {
                        places.push(Place::Local(local.len()));
                        local.push(s);
                    }
                }
                Stage1Run::Split {
                    local,
                    helpers,
                    places,
                    merge: Box::new(merge),
                    wiring,
                    context,
                    ctx,
                }
            }
        };
        Ok(TractStage { run })
    }
}

impl Stage1Engine for TractStage {
    fn step(&mut self, planar: &[f32], out: &mut [f32]) -> Result<(), String> {
        let stems = self.run.step(planar)?;
        if stems.len() != out.len() {
            return Err("the model returned invalid stems".into());
        }
        out.copy_from_slice(&stems);
        Ok(())
    }

    fn reset(&mut self) {
        self.run.reset();
    }

    fn threads(&self) -> usize {
        match &self.run {
            Stage1Run::Combined(_) => 1,
            Stage1Run::Split { helpers, .. } => 1 + helpers.len(),
        }
    }

    fn describe(&self) -> EngineInfo {
        EngineInfo {
            kind: StemsEngineKind::Tract,
            precision: StemsPrecision::Full,
            threads: self.threads(),
        }
    }
}

enum Stage1Run {
    Combined(Stateful),
    Split {
        local: Vec<Stateful>,
        helpers: Vec<Helper>,
        /// Specialist `i` runs at `places[i]`.
        places: Vec<Place>,
        merge: Box<dyn StemBackend>,
        /// For each merge input, (specialist index, its extra output index).
        wiring: Vec<(usize, usize)>,
        /// For each specialist, where each context input comes from:
        /// (specialist index, its extra output index).
        context: Vec<Vec<(usize, usize)>>,
        /// Each specialist's context inputs for the next hop: its
        /// sources' states as they enter it (zeros after a reset).
        ctx: Vec<Vec<Vec<f32>>>,
    },
}

impl Stage1Run {
    fn reset(&mut self) {
        match self {
            Stage1Run::Combined(s) => s.reset(),
            Stage1Run::Split {
                local,
                helpers,
                ctx,
                ..
            } => {
                local.iter_mut().for_each(Stateful::reset);
                ctx.iter_mut().flatten().for_each(|c| c.fill(0.0));
                for h in helpers.iter() {
                    let _ = h.jobs.send(Job::Reset);
                }
            }
        }
    }

    /// One hop of planar `[2][hop]` input: the stems, `[stem][2][hop]`.
    fn step(&mut self, chunk: &[f32]) -> Result<Vec<f32>, String> {
        match self {
            Stage1Run::Combined(s) => Ok(s.step(chunk, &[])?.swap_remove(0)),
            Stage1Run::Split {
                local,
                helpers,
                places,
                merge,
                wiring,
                context,
                ctx,
            } => {
                for (n, p) in places.iter().enumerate() {
                    if let Place::Helper(i) = *p {
                        helpers[i]
                            .jobs
                            .send(Job::Hop(chunk.to_vec(), ctx[n].clone()))
                            .map_err(|_| "a worker thread stopped".to_string())?;
                    }
                }
                let mut local_out = Vec::with_capacity(local.len());
                let mut first_err = None;
                let local_ctx = places
                    .iter()
                    .zip(ctx.iter())
                    .filter(|(p, _)| matches!(p, Place::Local(_)))
                    .map(|(_, c)| c);
                for (s, c) in local.iter_mut().zip(local_ctx) {
                    match s.step(chunk, c) {
                        Ok(o) => local_out.push(o),
                        Err(e) => {
                            first_err.get_or_insert(e);
                            local_out.push(Vec::new());
                        }
                    }
                }
                let mut helper_out = Vec::with_capacity(helpers.len());
                for h in helpers.iter() {
                    match h.results.recv() {
                        Ok(Ok(o)) => helper_out.push(o),
                        Ok(Err(e)) => {
                            first_err.get_or_insert(e);
                            helper_out.push(Vec::new());
                        }
                        Err(_) => {
                            first_err.get_or_insert("a worker thread stopped".into());
                            helper_out.push(Vec::new());
                        }
                    }
                }
                if let Some(e) = first_err {
                    return Err(e);
                }
                let out_of = |(s, o): (usize, usize)| match places[s] {
                    Place::Local(i) => local_out[i][o].as_slice(),
                    Place::Helper(i) => helper_out[i][o].as_slice(),
                };
                for (c, wires) in ctx.iter_mut().zip(context.iter()) {
                    for (v, &w) in c.iter_mut().zip(wires) {
                        v.copy_from_slice(out_of(w));
                    }
                }
                let ins: Vec<&[f32]> = wiring.iter().map(|&w| out_of(w)).collect();
                Ok(merge.run(&ins)?.swap_remove(0))
            }
        }
    }
}

/// How to run the first stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Threads {
    /// Split models on one thread per specialist (the caller runs one).
    Split,
    /// Everything on the caller's thread (split graphs one after another,
    /// or the combined graph).
    One,
}

/// The largest stem sample a model may return: far above any music (the
/// stems sum to the input), so more means its output blew up.
pub const BLOWUP_LEVEL: f32 = 32.0;
const BLOWN_UP: &str = "the model returned non-finite or runaway output";

/// Every sample is finite and within [`BLOWUP_LEVEL`].
fn sane(x: &[f32]) -> bool {
    x.iter().all(|v| v.abs() <= BLOWUP_LEVEL)
}

/// A model built and ready to stream at its rate.
pub struct Separator {
    hop: usize,
    k1: usize,
    stage1: Box<dyn Stage1Engine>,
    /// Worker output, `[batch][stem][2][hop]`.
    stems: Vec<f32>,
    /// Reusable interleaved first-stage hop.
    interleaved: Vec<f32>,
    part: Option<Partition>,
    /// Raw output frames still to discard (the model's own delay).
    skip: usize,
    /// Planar `[batch][2][hop]` input. Only a partial hop carries to the next call.
    acc: Vec<f32>,
    filled: usize,
    /// Output frames, `[frame][stem][channel]`.
    out: Vec<f32>,
    stems_out: usize,
    alignment: usize,
    /// Hop times, seconds (the latest few hundred).
    pub hop_times: Vec<f32>,
    hops: u64,
}

impl Separator {
    /// Build `checked` for `layout`, its first stage as `plan` says (or
    /// on tract with the given [`Threads`]).
    pub fn build(
        checked: &CheckedModel,
        layout: StemsLayout,
        plan: impl Into<Plan>,
    ) -> Result<Separator, String> {
        let stage1 = build_stage1(checked, plan.into())?;
        Self::with_stage1(checked, layout, stage1)
    }

    /// Build `checked` for `layout` around a first stage built already.
    pub fn with_stage1(
        checked: &CheckedModel,
        layout: StemsLayout,
        mut stage1: Box<dyn Stage1Engine>,
    ) -> Result<Separator, String> {
        let m = &checked.manifest;
        let hop = m.hop as usize;
        let k1 = if m.stage1.is_native_bundle() {
            layout.stems().len()
        } else {
            m.stems.len()
        };
        if !m.layouts().contains(&layout) {
            return Err(format!("this model does not play the {layout:?} layout"));
        }
        stage1.configure_layout(layout)?;
        let part = if m.uses_partition(layout) {
            let g = checked
                .stage2
                .as_ref()
                .ok_or("six stems need a model with a partition stage")?;
            let p = m.stage2.as_ref().ok_or("no partition stage")?;
            let input = m
                .stems
                .iter()
                .position(|s| *s == p.input)
                .ok_or("partition input")?;
            Some(Partition::build(g, p, k1, input, hop)?)
        } else {
            None
        };
        let stems_out = if part.is_some() {
            k1 + PART_MASKS - 1
        } else {
            k1
        };
        let alignment = m.alignment as usize + if part.is_some() { PART_DELAY } else { 0 };
        let batch = stage1.max_batch();
        if !(1..=MAX_BATCH).contains(&batch) {
            return Err("invalid first stage batch size".into());
        }
        Ok(Separator {
            hop,
            k1,
            stage1,
            stems: vec![0.0; k1 * 2 * hop * batch],
            interleaved: vec![0.0; k1 * 2 * hop],
            part,
            skip: alignment,
            acc: vec![0.0; 2 * hop * batch],
            filled: 0,
            out: Vec::new(),
            stems_out,
            alignment,
            hop_times: Vec::new(),
            hops: 0,
        })
    }

    /// Stems per output frame.
    pub fn stems(&self) -> usize {
        self.stems_out
    }

    pub fn hop(&self) -> usize {
        self.hop
    }

    /// The model's delay at its rate (first stage plus partition), frames.
    pub fn alignment(&self) -> usize {
        self.alignment
    }

    /// Input frames it holds before a whole hop (or partition block) can
    /// run: the most by which output can lag beyond [`Self::alignment`].
    /// What runs the first stage.
    pub fn engine(&self) -> EngineInfo {
        self.stage1.describe()
    }

    pub fn granularity(&self) -> usize {
        if self.part.is_some() {
            crate::manifest::PART_HOP
        } else {
            self.hop
        }
    }

    /// Back to zero state (a new stream).
    pub fn reset(&mut self) {
        self.stage1.reset();
        if let Some(p) = &mut self.part {
            p.reset();
        }
        self.skip = self.alignment;
        self.filled = 0;
        self.acc.fill(0.0);
        self.out.clear();
    }

    /// Stream interleaved stereo frames in; whole hops run as they fill.
    pub fn push(&mut self, frames: &[f32]) -> Result<(), String> {
        let hop = self.hop;
        let n = frames.len() / 2;
        let mut i = 0;
        let capacity = self.acc.len() / (2 * hop);
        while i < n {
            let mut batch = 0;
            while i < n && batch < capacity {
                let take = (hop - self.filled).min(n - i);
                let start = batch * 2 * hop + self.filled;
                for t in 0..take {
                    self.acc[start + t] = frames[(i + t) * 2];
                    self.acc[start + hop + t] = frames[(i + t) * 2 + 1];
                }
                self.filled += take;
                i += take;
                if self.filled < hop {
                    return Ok(());
                }
                self.filled = 0;
                batch += 1;
                // Submit every complete hop now, never wait for future audio.
                if n - i < hop {
                    break;
                }
            }
            self.run_batch(batch)?;
        }
        Ok(())
    }

    fn run_batch(&mut self, batch: usize) -> Result<(), String> {
        let t0 = std::time::Instant::now();
        let hop = self.hop;
        let k1 = self.k1;
        let stems = &mut self.stems[..batch * k1 * 2 * hop];
        self.stage1
            .step_batch(&self.acc[..batch * 2 * hop], stems)?;
        if !sane(stems) {
            return Err(BLOWN_UP.into());
        }
        for stems in stems.chunks_exact(k1 * 2 * hop) {
            // [stem][ch][hop] → [frame][stem][ch]
            let frames = &mut self.interleaved;
            for k in 0..k1 {
                for c in 0..2 {
                    let src = &stems[(k * 2 + c) * hop..(k * 2 + c + 1) * hop];
                    for (t, v) in src.iter().enumerate() {
                        frames[(t * k1 + k) * 2 + c] = *v;
                    }
                }
            }
            let partitioned;
            let produced = if let Some(p) = &mut self.part {
                partitioned = p.push(frames)?;
                if !sane(&partitioned) {
                    return Err(BLOWN_UP.into());
                }
                debug_assert_eq!(p.stems(), self.stems_out);
                &partitioned
            } else {
                &*frames
            };
            let stride = self.stems_out * 2;
            let n = produced.len() / stride;
            let drop = self.skip.min(n);
            self.skip -= drop;
            self.out.extend_from_slice(&produced[drop * stride..]);
        }
        // Charge the batch's elapsed time evenly to its constituent hops.
        let dt = t0.elapsed().as_secs_f32() / batch as f32;
        for _ in 0..batch {
            if self.hop_times.len() >= 512 {
                self.hop_times.remove(0);
            }
            self.hop_times.push(dt);
            self.hops += 1;
        }
        Ok(())
    }

    /// Frames ready (aligned with the input), `[frame][stem][channel]`.
    pub fn ready(&self) -> &[f32] {
        &self.out
    }

    /// Drop the first `frames` ready frames.
    pub fn consume(&mut self, frames: usize) {
        let n = (frames * self.stems_out * 2).min(self.out.len());
        self.out.drain(..n);
    }
}

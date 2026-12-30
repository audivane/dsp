//! The native first stage ([`NativeEngine`]): our own forward pass of the
//! split architecture the bundled model has (R3-type specialists, one per
//! stem, then the merge), next to tract behind [`Stage1Engine`].
//!
//! A model runs natively when [`recognize`] matches its graphs: every
//! specialist is one of the pinned specialist kinds ([`KINDS`]: R3's
//! three and the R9 guitar and piano pair on a 1024- or 2048-point
//! carrier, the latter with the base context; the structure of the graph,
//! whatever stems it was trained for, with its weights, windows, band
//! width, global width and waveform basis as parameters; see [`graph`]),
//! and the merge is one the engine implements ([`MergeKind`]). The stems
//! are the specialists' in manifest order (a pair makes two), then the
//! merge's. A specialist with context inputs takes its sources' last
//! global GRU states as they entered the hop: each hop's are kept when it
//! ends and handed over when the next starts, so no specialist waits on
//! another. There is no check before it plays: the worker stops the
//! stage if its output is ever non-finite or runs away. [`check`]
//! measures its output against tract's ([`PARITY_DB`] for Full); only the
//! tests run it, the release tests on the real model. Weights come from
//! the graphs already parsed and checked, converted at load: transposed,
//! and for Efficient stored as `i8` with one scale per output column. Any
//! other model, or a target without the kernels (x86-64 needs AVX2 and FMA,
//! wasm32 needs SIMD128), runs on tract.

mod graph;
pub mod kernels;
mod merge;
mod specialist;
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm;
#[cfg(target_arch = "x86_64")]
mod x86;

use crate::manifest::Stage1;
use crate::model::{CheckedModel, EngineInfo, Stage1Engine, Threads};
use audivane_protocol::ipc::{StemName, StemsEngineKind, StemsPrecision};
pub use graph::Param;
use graph::{Graph, Role};
pub use kernels::Kernels;
pub use merge::MergeKind;
use specialist::{Fixed, Names, Specialist};
pub use specialist::{HOP, quantize};
use std::sync::{Arc, Condvar, Mutex};

/// The least per-stem SNR against tract (Full) the native engine must
/// reach in [`check`], dB.
pub const PARITY_DB: f64 = 80.0;
/// The least per-stem SNR against tract Efficient must reach in
/// [`check`], dB (the measured bundle is about 40).
pub const EFFICIENT_DB: f64 = 25.0;

/// The native engine against tract on one model ([`check`]).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct EngineCheck {
    /// Recognised, and Full matched tract within [`PARITY_DB`].
    pub native: bool,
    /// Efficient stayed within [`EFFICIENT_DB`].
    pub efficient: bool,
    /// Why not, if so.
    pub reason: Option<String>,
    /// The worst stem's SNR against tract, dB.
    pub full_db: Option<f64>,
    pub efficient_db: Option<f64>,
}
/// Hops the parity check runs per test signal.
const PARITY_HOPS: usize = 200;

/// A pinned specialist kind: its name, signature, the nodes (counted
/// without the frontier tails) whose shape constant ends in the band
/// width, the stems it makes, where its weights are named and the
/// Constant nodes that hold its fixed buffers (none: they are named
/// initializers, as in R3).
pub struct Kind {
    pub name: &'static str,
    pub signature: &'static str,
    pub width_nodes: &'static [usize],
    /// Head sets: the stems it makes, stacked in its stems output.
    pub stems: usize,
    /// The backbone's initializers past the prefix
    /// ([`graph::Graph::prefix`]) and its weights' node path.
    pub backbone: &'static str,
    pub nodes: &'static str,
    pub params: &'static [(usize, Param)],
    /// Context inputs after its states: other specialists' global GRU
    /// states as they enter the hop (the R9 pair's base context), whose
    /// last layers, concatenated, go through a learned projection added
    /// to every band's encoding.
    pub context: usize,
}

/// The graph input of every kind that takes its global GRU state
/// (`[2, 1, G]`: audio, audio history, band GRU state, global GRU state,
/// ...), fixed by the kinds' signatures: the state a context input takes.
const GLOBAL_INPUT: usize = 3;

/// The specialist kinds the engine runs: R3's three and the R9 pair (the
/// 1024-point export, and package-b's 2048-point one with context).
/// Each fixes the operators, wiring, attributes, constants (the band
/// layout, the transform and window lengths, the head sets) and which
/// optional paths it has (the 4096-point long features, the waveform
/// branch, the mask bound, the context); the weights, window values, the bound's
/// `B`, band width, global width and waveform basis are parameters, and
/// any stems may use any kind that makes as many. Pin a new kind from an
/// export with [`signatures`].
pub const KINDS: [Kind; 5] = [
    Kind {
        // R3 drums: the 1024-point features and the gated waveform branch.
        name: "waveform",
        signature: "3bb260ce4a50bf5a5515537f88a0bfb1d0764964a558615f904f90508c26d36c",
        width_nodes: &[208, 209, 269, 270, 363, 364],
        stems: 1,
        backbone: ".model.backbone",
        nodes: "/backbone/",
        params: &[],
        context: 0,
    },
    Kind {
        // R3 bass: the bass band layout and the 4096-point long path.
        name: "long",
        signature: "3ca930c45e4242ce5f14c497d7aba902fcc1024de256fe76bd0f0fc6115305e3",
        width_nodes: &[515, 516, 576, 577, 670, 671],
        stems: 1,
        backbone: ".model.backbone",
        nodes: "/backbone/",
        params: &[],
        context: 0,
    },
    Kind {
        // R3 vocals: the band model on the 1024-point features.
        name: "band",
        signature: "a29034caa13fa344116226b04657895b290f5024abb6a6af62a9ca1d37e5be9c",
        width_nodes: &[211, 212, 272, 273, 366, 367],
        stems: 1,
        backbone: ".model.backbone",
        nodes: "/backbone/",
        params: &[],
        context: 0,
    },
    Kind {
        // The R9 guitar and piano pair (`r9b_export.py`, design (b)): R3
        // bass blocks on a 1024-point asymmetric carrier (its features
        // too) and the 4096-point long path, one joint trunk with two
        // complex head sets, each mask bounded by m / sqrt(1 + |m|²/B²).
        name: "pair",
        signature: "38f11fb05e5a645cfbdce67c535c72bb5acd43e13dd3a2fef756655f332bc30f",
        width_nodes: &[521, 522, 582, 583, 676, 677],
        stems: 2,
        backbone: ".backbone",
        nodes: "/",
        params: &[
            (9, Param::Analysis),
            (49, Param::Long),
            (1011, Param::Bound),
            (1055, Param::Synthesis),
            (1063, Param::Denominator),
        ],
        context: 0,
    },
    PAIR_2048,
];

/// The R9 design (b) pair as packaged (`stems-r9` package-b): the `pair`
/// structure on a 2048-point asymmetric carrier (1025 bins, band edges
/// doubled, the 4096-point long path, 3968 samples of history) with the
/// base context: drums, bass and vocals global GRU states.
const PAIR_2048: Kind = Kind {
    name: "pair-2048",
    signature: "c9daafd514b272f05051e6a718257b31e4e56286f0636fcc320130569df31e40",
    width_nodes: &[532, 533, 593, 594, 687, 688],
    stems: 2,
    backbone: ".backbone",
    nodes: "/",
    params: &[
        (10, Param::Analysis),
        (50, Param::Long),
        (1022, Param::Bound),
        (1066, Param::Synthesis),
        (1074, Param::Denominator),
    ],
    context: 3,
};

/// The kernels the native engine would use on this CPU, or why it cannot
/// run here.
pub fn kernels() -> Result<&'static Kernels, String> {
    kernels::best().ok_or_else(|| {
        "the native engine needs AVX2 and FMA (x86-64) or SIMD128 (wasm32); this one runs on tract"
            .to_string()
    })
}

/// The band width, from the one band identity weight.
fn width(g: &Graph) -> Result<usize, String> {
    let t = g.get(".backbone.band_identity")?;
    match t.dims.as_slice() {
        [_, w] => Ok(*w),
        _ => Err(format!("{}: band identity shape", g.file)),
    }
}

/// One specialist graph as recognition reads it.
struct Read<'a> {
    graph: Graph<'a>,
    prefix: &'a str,
    width: usize,
    frontier: graph::Frontier<'a>,
}

fn read<'a>(
    g: &'a crate::model::CheckedGraph,
    sp: &crate::manifest::Specialist,
) -> Result<Read<'a>, String> {
    let graph = Graph::new(&g.proto, &g.file)?;
    let prefix = graph.prefix()?;
    let width = width(&graph)?;
    let states: Vec<&str> = sp.states.iter().map(|s| s.output.as_str()).collect();
    let frontier = graph.frontier(&states, HOP)?;
    Ok(Read {
        graph,
        prefix,
        width,
        frontier,
    })
}

/// A specialist graph's signature (see [`signatures`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// The pinned kind it matches, if any.
    pub kind: Option<&'static str>,
    /// The signature: the kind's, or with the width nodes below.
    pub signature: String,
    /// The kind's width nodes, or the candidates found by value.
    pub width_nodes: Vec<usize>,
}

/// The kind `r` matches, if any.
fn kind_of(r: &Read) -> Option<&'static Kind> {
    // A graph too short for a kind's width or param nodes is not that kind.
    KINDS.iter().find(|k| {
        r.graph
            .signature(r.prefix, &r.frontier, r.width, k.width_nodes, k.params)
            .is_ok_and(|sig| sig == k.signature)
    })
}

fn signature_of(r: &Read) -> Result<Signature, String> {
    if let Some(k) = kind_of(r) {
        return Ok(Signature {
            kind: Some(k.name),
            signature: k.signature.into(),
            width_nodes: k.width_nodes.to_vec(),
        });
    }
    let width_nodes = r.graph.width_candidates(r.width, &r.frontier);
    Ok(Signature {
        kind: None,
        signature: r
            .graph
            .signature(r.prefix, &r.frontier, r.width, &width_nodes, &[])?,
        width_nodes,
    })
}

/// The signatures of `checked`'s specialist graphs in manifest order (for
/// pinning a new kind: run it on an export whose band width no other
/// shape constant shares, then pin its fixed buffers' Constant nodes as
/// [`Param`]s if they are not named initializers; `Err` if it is not
/// split like ours).
pub fn signatures(checked: &CheckedModel) -> Result<Vec<Signature>, String> {
    let Stage1::Split { specialists, .. } = &checked.manifest.stage1 else {
        return Err("one combined graph".into());
    };
    specialists
        .iter()
        .zip(&checked.stage1)
        .map(|(sp, g)| signature_of(&read(g, sp)?))
        .collect()
}

/// What [`recognize`] found: the native engine runs this model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recognized {
    /// Each specialist's stems and kind, in run order (manifest order).
    pub specialists: Vec<(Vec<StemName>, &'static str)>,
    /// Each specialist's context sources (specialist indices, in its
    /// context inputs' order).
    pub context: Vec<Vec<usize>>,
    /// The stem the merge makes.
    pub residual: StemName,
    pub merge: MergeKind,
}

impl Recognized {
    /// The stems in output order: the specialists', then the merge's.
    pub fn stems(&self) -> Vec<StemName> {
        let mut v: Vec<StemName> = self.specialists.iter().flat_map(|s| s.0.clone()).collect();
        v.push(self.residual);
        v
    }
}

impl std::fmt::Display for Recognized {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let n = self.specialists.len();
        write!(f, "{n} specialist{} (", if n == 1 { "" } else { "s" })?;
        for (i, (s, k)) in self.specialists.iter().enumerate() {
            let sep = if i == 0 { "" } else { ", " };
            let names: Vec<&str> = s.iter().map(|s| s.as_str()).collect();
            write!(f, "{sep}{} {k}", names.join(" and "))?;
        }
        write!(f, "), {} {}", self.residual.as_str(), self.merge.name())
    }
}

/// Whether `checked` is an architecture the native engine runs: the
/// manifest's interface, each specialist's kind and the merge. `Err`
/// says why not.
pub fn recognize(checked: &CheckedModel) -> Result<Recognized, String> {
    const NOT: &str = "the native engine does not support this model's architecture";
    let m = &checked.manifest;
    let Stage1::Split {
        specialists,
        merge_inputs,
        ..
    } = &m.stage1
    else {
        return Err(format!("{NOT} (one combined graph)"));
    };
    if m.sample_rate != 44_100
        || m.channels != 2
        || m.hop as usize != HOP
        || m.alignment as usize != HOP
    {
        return Err(format!("{NOT} (rate, channels, hop or alignment)"));
    }
    if specialists.is_empty() || checked.stage1.len() != specialists.len() {
        return Err(format!("{NOT} (specialists)"));
    }
    let mut stems = Vec::with_capacity(m.stems.len());
    let mut each = Vec::with_capacity(specialists.len());
    for sp in specialists {
        let own = sp
            .stem_names()
            .ok_or_else(|| format!("{NOT} (specialist {:?} is not a stem)", sp.name))?;
        for &s in &own {
            if stems.contains(&s) || s == m.residual {
                return Err(format!("{NOT} (stem {} twice)", s.as_str()));
            }
            stems.push(s);
        }
        each.push(own);
    }
    let mut want = stems.clone();
    want.push(m.residual);
    if m.stems != want {
        return Err(format!(
            "{NOT} (the stems are not the specialists' in order, then the residual)"
        ));
    }
    // Each specialist returns its states and the merge inputs it makes
    // (in the manifest's order).
    let mut found = Vec::with_capacity(specialists.len());
    let mut context = Vec::with_capacity(specialists.len());
    let mut inputs: Vec<(&str, merge::Input)> = Vec::new();
    let mut first = 0;
    for ((sp, g), own) in specialists.iter().zip(&checked.stage1).zip(each) {
        let outs: Vec<&str> = g
            .info
            .outputs
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| !sp.states.iter().any(|s| s.output == *n))
            .collect();
        if g.info.outputs.len() != sp.states.len() + sp.outputs.len()
            || outs != sp.outputs.iter().map(String::as_str).collect::<Vec<_>>()
        {
            return Err(format!("{NOT} ({} outputs)", sp.name));
        }
        state_wiring(g, sp, &m.audio_in).map_err(|e| format!("{NOT} ({e})"))?;
        let r = read(g, sp).map_err(|e| format!("{NOT} ({e})"))?;
        let kind = kind_of(&r)
            .ok_or_else(|| format!("{NOT} ({} is not a known specialist kind)", sp.name))?;
        if kind.stems != own.len() {
            return Err(format!(
                "{NOT} ({}: a {} specialist makes {} stems, the manifest lists {})",
                sp.name,
                kind.name,
                kind.stems,
                own.len()
            ));
        }
        for (o, role) in sp.outputs.iter().zip(&r.frontier.roles) {
            let input = match role {
                Role::Stem => merge::Input::Stem(first),
                Role::Stems => merge::Input::Stems(first, own.len()),
                Role::Dry => merge::Input::Dry,
            };
            inputs.push((o.as_str(), input));
        }
        if kind.context != sp.context.len() {
            return Err(format!(
                "{NOT} ({}: a {} specialist takes {} context inputs, the manifest lists {})",
                sp.name,
                kind.name,
                kind.context,
                sp.context.len()
            ));
        }
        // Each context input is another native specialist's global GRU
        // state, two layers deep.
        let mut sources = Vec::with_capacity(sp.context.len());
        for c in &sp.context {
            let (src, st) = crate::manifest::context_source(specialists, c)
                .ok_or_else(|| format!("{NOT} ({}: context {c})", sp.name))?;
            let sg = checked.stage1[src].proto.graph.as_ref().ok_or("no graph")?;
            if sg.input.get(GLOBAL_INPUT).is_none_or(|i| i.name != *c)
                || !matches!(st.shape.as_slice(), [2, 1, _])
            {
                return Err(format!(
                    "{NOT} ({}: context {c} is not a global GRU state)",
                    sp.name
                ));
            }
            sources.push(src);
        }
        context.push(sources);
        first += own.len();
        found.push((own, kind.name));
    }
    let mg = checked.merge.as_ref().ok_or("no merge graph")?;
    let declared: Vec<&str> = mg.info.inputs.iter().map(|(n, _)| n.as_str()).collect();
    if merge_inputs.iter().map(String::as_str).collect::<Vec<_>>() != declared {
        return Err(format!("{NOT} (merge wiring)"));
    }
    let kind = merge::recognize(&mg.proto, &inputs, &m.audio_out, stems.len())
        .map_err(|e| format!("{NOT} (merge: {e})"))?;
    Ok(Recognized {
        specialists: found,
        context,
        residual: m.residual,
        merge: kind,
    })
}

/// The manifest feeds `sp`'s graph `g` as its signature fixes: the audio
/// as input 0, each state's input `j + 1` back from the `j`th state
/// output in output order (the pairs in any order, each position once),
/// then the context inputs in the manifest's order. The engine keeps
/// each state on its own path whatever the manifest names, so a pairing
/// tract would run differently is refused.
fn state_wiring(
    g: &crate::model::CheckedGraph,
    sp: &crate::manifest::Specialist,
    audio_in: &str,
) -> Result<(), String> {
    let gp = g.proto.graph.as_ref().ok_or("no graph")?;
    let err = || format!("{}: state wiring", sp.name);
    let ns = sp.states.len();
    if gp.input.len() != ns + 1 + sp.context.len()
        || gp.input[0].name != audio_in
        || gp.input[ns + 1..]
            .iter()
            .zip(&sp.context)
            .any(|(i, c)| i.name != *c)
    {
        return Err(err());
    }
    let state_outs: Vec<&str> = gp
        .output
        .iter()
        .map(|o| o.name.as_str())
        .filter(|o| sp.states.iter().any(|s| s.output == *o))
        .collect();
    if state_outs.len() != sp.states.len() {
        return Err(err());
    }
    let mut used = vec![false; sp.states.len()];
    for st in &sp.states {
        let j = gp.input[1..=ns]
            .iter()
            .position(|x| x.name == st.input)
            .ok_or_else(err)?;
        if state_outs[j] != st.output || std::mem::replace(&mut used[j], true) {
            return Err(err());
        }
    }
    Ok(())
}

/// Read specialist `sp`'s graph `g` (recognised) for the engine.
fn load_one(
    g: &crate::model::CheckedGraph,
    sp: &crate::manifest::Specialist,
    prec: StemsPrecision,
) -> Result<Specialist, String> {
    let r = read(g, sp)?;
    let kind = kind_of(&r).ok_or("not a known specialist kind")?;
    let gr = &r.graph;
    let backbone = format!("{}{}", r.prefix, kind.backbone);
    let model = format!("{}.model", r.prefix);
    let names = Names {
        backbone: &backbone,
        model: &model,
        nodes: kind.nodes,
    };
    let fixed = if kind.params.is_empty() {
        // R3: named initializers.
        let has_long = gr.has_node(&format!("{}long_encoders.0/MatMul_output_0", kind.nodes));
        Fixed {
            analysis: gr.get("model.analysis_window")?.data,
            long: if has_long {
                Some(gr.get(&format!("{model}.long_analysis_window"))?.data)
            } else {
                None
            },
            synthesis: gr.get("synthesis.spectral_window")?.data,
            denominator: gr.get("synthesis.spectral_denominator")?.data,
            bound: None,
        }
    } else {
        let mut f = Fixed {
            analysis: Vec::new(),
            long: None,
            synthesis: Vec::new(),
            denominator: Vec::new(),
            bound: None,
        };
        for &(k, p) in kind.params {
            let t = gr.param(&r.frontier, k)?;
            match p {
                Param::Analysis => f.analysis = t.data,
                Param::Long => f.long = Some(t.data),
                Param::Synthesis => f.synthesis = t.data,
                Param::Denominator => f.denominator = t.data,
                Param::Bound => match t.data[..] {
                    [b] => f.bound = Some(b),
                    _ => return Err("the mask bound is not a scalar".into()),
                },
            }
        }
        f
    };
    Specialist::load(
        gr,
        &names,
        r.width,
        kind.stems,
        kind.context > 0,
        fixed,
        prec,
    )
}

fn load(checked: &CheckedModel, prec: StemsPrecision) -> Result<Vec<Specialist>, String> {
    let Stage1::Split { specialists, .. } = &checked.manifest.stage1 else {
        return Err("one combined graph".into());
    };
    let mut v = Vec::with_capacity(checked.stage1.len());
    for (sp, g) in specialists.iter().zip(&checked.stage1) {
        v.push(load_one(g, sp, prec).map_err(|e| format!("{}: {e}", g.file))?);
    }
    Ok(v)
}

enum Phase {
    Idle,
    Hop,
    Reset,
    Done,
    Quit,
}

struct Slot {
    phase: Phase,
    /// The hop in, `[2][HOP]`, then its context inputs.
    input: Vec<f32>,
    /// The stems out, `[stems][2][HOP]`, then its last global GRU state
    /// if it is a context source.
    output: Vec<f32>,
    err: Option<String>,
}

/// A specialist on its own thread, one hop outstanding at most. Waits on
/// a condition variable (no spinning); nothing allocates per hop.
struct Helper {
    shared: Arc<(Mutex<Slot>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Stem values out per hop.
    len: usize,
}

impl Helper {
    /// `ctx`: context values in per hop; `export`: return the global GRU
    /// state after the stems.
    fn spawn(
        mut s: Specialist,
        k: &'static Kernels,
        name: &str,
        ctx: usize,
        export: bool,
    ) -> Result<Helper, String> {
        let len = s.out.len();
        let out_len = len + if export { s.global_last().len() } else { 0 };
        let shared = Arc::new((
            Mutex::new(Slot {
                phase: Phase::Idle,
                input: vec![0.0; 2 * HOP + ctx],
                output: vec![0.0; out_len],
                err: None,
            }),
            Condvar::new(),
        ));
        let sh = Arc::clone(&shared);
        let thread = crate::worker::thread_builder(format!("stems-{name}"))
            .spawn(move || {
                crate::model::ftz_daz();
                crate::worker::raise_priority();
                let mut input = vec![0.0f32; 2 * HOP + ctx];
                let (lock, cv) = &*sh;
                loop {
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while matches!(g.phase, Phase::Idle | Phase::Done) {
                        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                    match g.phase {
                        Phase::Quit => return,
                        Phase::Reset => {
                            s.reset();
                            g.phase = Phase::Idle;
                            cv.notify_all();
                        }
                        _ => {
                            std::mem::swap(&mut input, &mut g.input);
                            drop(g);
                            let (chunk, c) = input.split_at(2 * HOP);
                            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                s.step(k, chunk, c)
                            }))
                            .unwrap_or_else(|_| Err("a specialist panicked".into()));
                            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if matches!(g.phase, Phase::Quit) {
                                // Dropped while it ran: nobody waits for it.
                                return;
                            }
                            let (o, e) = g.output.split_at_mut(len);
                            o.copy_from_slice(&s.out);
                            e.copy_from_slice(&s.global_last()[..e.len()]);
                            g.err = r.err();
                            g.phase = Phase::Done;
                            cv.notify_all();
                        }
                    }
                }
            })
            .map_err(|e| format!("cannot start a worker thread ({e})"))?;
        Ok(Helper {
            shared,
            thread: Some(thread),
            len,
        })
    }

    fn start(&self, chunk: &[f32], ctx: &[f32]) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (a, c) = g.input.split_at_mut(chunk.len());
        a.copy_from_slice(chunk);
        c.copy_from_slice(ctx);
        g.err = None;
        g.phase = Phase::Hop;
        cv.notify_all();
    }

    /// Wait for the hop and copy the stems into `out`, the exported
    /// global GRU state into `export`.
    fn finish(&self, out: &mut [f32], export: &mut [f32]) -> Result<(), String> {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !matches!(g.phase, Phase::Done) {
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.phase = Phase::Idle;
        let (o, e) = g.output.split_at(out.len());
        out.copy_from_slice(o);
        export.copy_from_slice(e);
        match g.err.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn reset(&self) {
        let (lock, cv) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.phase = Phase::Reset;
        cv.notify_all();
        while !matches!(g.phase, Phase::Idle) {
            g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.phase = Phase::Quit;
            cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Run {
    /// Every specialist on the caller's thread.
    One(Vec<Specialist>),
    /// The first specialist on the caller's thread, each other on a
    /// helper of its own.
    Split {
        first: Box<Specialist>,
        helpers: Vec<Helper>,
    },
}

/// The native first stage: N recognised specialists and the merge,
/// `[stem][2][HOP]` per hop in [`Recognized::stems`] order.
pub struct NativeEngine {
    run: Run,
    k: &'static Kernels,
    precision: StemsPrecision,
    merge: MergeKind,
    /// The specialists' stems.
    n: usize,
    weight_bytes: usize,
    /// Each specialist's context sources (see [`Recognized::context`]).
    sources: Vec<Vec<usize>>,
    /// Each specialist's last global GRU state after the latest hop, if
    /// it is a context source (else empty).
    exported: Vec<Vec<f32>>,
    /// Each specialist's context inputs for the next hop: its sources'
    /// exported states, concatenated (zeros after a reset). Taken before
    /// any specialist runs the hop, so none waits on another.
    ctx: Vec<Vec<f32>>,
}

impl NativeEngine {
    /// Build `checked` (recognized) at `precision` on `threads`, with the
    /// best kernels of this CPU.
    pub fn build(
        checked: &CheckedModel,
        precision: StemsPrecision,
        threads: Threads,
    ) -> Result<NativeEngine, String> {
        Self::build_with(checked, precision, threads, kernels()?)
    }

    /// [`Self::build`] with given kernels (tests compare the scalar ones).
    pub fn build_with(
        checked: &CheckedModel,
        precision: StemsPrecision,
        threads: Threads,
        k: &'static Kernels,
    ) -> Result<NativeEngine, String> {
        let precision = match precision {
            StemsPrecision::Efficient => StemsPrecision::Efficient,
            _ => StemsPrecision::Full,
        };
        let r = recognize(checked)?;
        let specs =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(checked, precision)))
                .map_err(|_| "the native engine failed to load this model".to_string())??;
        let n = specs.iter().map(Specialist::heads).sum();
        let weight_bytes = specs.iter().map(|s| s.weight_bytes).sum();
        let mut exported: Vec<Vec<f32>> = vec![Vec::new(); specs.len()];
        for &src in r.context.iter().flatten() {
            exported[src] = vec![0.0; specs[src].global_last().len()];
        }
        let mut ctx = Vec::with_capacity(specs.len());
        for (s, src) in specs.iter().zip(&r.context) {
            let len: usize = src.iter().map(|&j| exported[j].len()).sum();
            if s.context_len() != len {
                return Err(format!(
                    "the native engine does not support this model's architecture \
                     (context of {len} values, the projection takes {})",
                    s.context_len()
                ));
            }
            ctx.push(vec![0.0; len]);
        }
        let run = match threads {
            Threads::One => Run::One(specs),
            Threads::Split => {
                let mut it = specs.into_iter().zip(&r.specialists).enumerate();
                let first = Box::new(it.next().ok_or("no specialists")?.1.0);
                let mut helpers = Vec::with_capacity(r.specialists.len() - 1);
                for (i, (s, (stems, _))) in it {
                    let name: Vec<&str> = stems.iter().map(|s| s.as_str()).collect();
                    let c = ctx[i].len();
                    let e = !exported[i].is_empty();
                    helpers.push(Helper::spawn(s, k, &name.join("-"), c, e)?);
                }
                Run::Split { first, helpers }
            }
        };
        Ok(NativeEngine {
            run,
            k,
            precision,
            merge: r.merge,
            n,
            weight_bytes,
            sources: r.context,
            exported,
            ctx,
        })
    }

    /// Assemble the next hop's context inputs from the exported states.
    fn gather_context(&mut self) {
        for (c, src) in self.ctx.iter_mut().zip(&self.sources) {
            let mut at = 0;
            for &j in src {
                let e = &self.exported[j];
                c[at..at + e.len()].copy_from_slice(e);
                at += e.len();
            }
        }
    }

    /// Bytes of weights the specialists keep (after conversion).
    pub fn weight_bytes(&self) -> usize {
        self.weight_bytes
    }

    /// Stems per hop (the specialists' and the merge's).
    pub fn stems(&self) -> usize {
        self.n + 1
    }
}

impl Stage1Engine for NativeEngine {
    fn step(&mut self, planar: &[f32], out: &mut [f32]) -> Result<(), String> {
        let hop = 2 * HOP;
        if planar.len() != hop || out.len() != self.stems() * hop {
            return Err("native engine: wrong buffer lengths".into());
        }
        let k = self.k;
        let (ctx, exported) = (&self.ctx, &mut self.exported);
        let dry = match &mut self.run {
            Run::One(s) => {
                let mut rest = &mut out[..];
                for (sp, c) in s.iter_mut().zip(ctx) {
                    sp.step(k, planar, c)?;
                    let (o, r) = rest.split_at_mut(sp.out.len());
                    o.copy_from_slice(&sp.out);
                    rest = r;
                }
                for (sp, e) in s.iter().zip(exported.iter_mut()) {
                    let n = e.len();
                    e.copy_from_slice(&sp.global_last()[..n]);
                }
                &s[0].dry
            }
            Run::Split { first, helpers } => {
                for (h, c) in helpers.iter().zip(&ctx[1..]) {
                    h.start(planar, c);
                }
                // The helpers' hops are collected whatever the first
                // specialist does, so none is left outstanding (a panic
                // here would otherwise skip them).
                let local = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    first.step(k, planar, &ctx[0])
                }))
                .unwrap_or_else(|_| Err("a specialist panicked".into()));
                let mut first_err = local.err();
                let (o0, mut rest) = out.split_at_mut(first.out.len());
                for (h, e) in helpers.iter().zip(exported[1..].iter_mut()) {
                    let (o, r) = std::mem::take(&mut rest).split_at_mut(h.len);
                    if let Err(e) = h.finish(o, e) {
                        first_err.get_or_insert(e);
                    }
                    rest = r;
                }
                if let Some(e) = first_err {
                    return Err(e);
                }
                o0.copy_from_slice(&first.out);
                let n = exported[0].len();
                exported[0].copy_from_slice(&first.global_last()[..n]);
                &first.dry
            }
        };
        self.merge.apply(out, dry, self.n);
        self.gather_context();
        Ok(())
    }

    fn reset(&mut self) {
        match &mut self.run {
            Run::One(s) => s.iter_mut().for_each(Specialist::reset),
            Run::Split { first, helpers } => {
                first.reset();
                helpers.iter().for_each(Helper::reset);
            }
        }
        self.exported.iter_mut().for_each(|e| e.fill(0.0));
        self.ctx.iter_mut().for_each(|c| c.fill(0.0));
    }

    fn threads(&self) -> usize {
        match &self.run {
            Run::One(_) => 1,
            Run::Split { helpers, .. } => 1 + helpers.len(),
        }
    }

    fn describe(&self) -> EngineInfo {
        EngineInfo {
            kind: StemsEngineKind::Native,
            precision: self.precision,
            threads: self.threads(),
        }
    }
}

/// Per-stem SNR of `got` against `want` (both `[stem][2][HOP]` hops,
/// concatenated), dB; the worst stem.
pub fn worst_snr_db(want: &[f32], got: &[f32], stems: usize) -> f64 {
    let hop = 2 * HOP;
    (0..stems)
        .map(|s| {
            let (mut sig, mut err) = (0.0f64, 0.0f64);
            for (w, g) in want
                .chunks_exact(hop)
                .zip(got.chunks_exact(hop))
                .skip(s)
                .step_by(stems)
            {
                for (a, b) in w.iter().zip(g) {
                    sig += f64::from(*a) * f64::from(*a);
                    err += (f64::from(*a) - f64::from(*b)).powi(2);
                }
            }
            if err == 0.0 {
                300.0
            } else {
                10.0 * (sig.max(1e-30) / err).log10()
            }
        })
        .fold(f64::INFINITY, f64::min)
}

/// Run `engine` (`stems` per hop) over the tone and noise test signals
/// ([`PARITY_HOPS`] hops each, from a reset): every hop's stems,
/// concatenated.
pub fn render(engine: &mut dyn Stage1Engine, stems: usize) -> Result<Vec<f32>, String> {
    let sig = crate::import::test_signals();
    let mut all = Vec::with_capacity(2 * PARITY_HOPS * stems * 2 * HOP);
    let mut planar = vec![0.0f32; 2 * HOP];
    let mut out = vec![0.0f32; stems * 2 * HOP];
    for x in &sig[1..] {
        engine.reset();
        for hop in x.as_chunks::<{ 2 * HOP }>().0.iter().take(PARITY_HOPS) {
            for t in 0..HOP {
                planar[t] = hop[2 * t];
                planar[HOP + t] = hop[2 * t + 1];
            }
            engine.step(&planar, &mut out)?;
            if !out.iter().all(|v| v.is_finite()) {
                return Err("non-finite output".into());
            }
            all.extend_from_slice(&out);
        }
    }
    Ok(all)
}

/// The parity check of `checked` (tests only; nothing runs it before a
/// model plays): recognition, then the native engine against tract (Full
/// and Efficient). Never fails: the reason is kept.
pub fn check(checked: &CheckedModel) -> EngineCheck {
    let mut c = EngineCheck::default();
    let r = (|| -> Result<(), String> {
        kernels()?;
        let stems = recognize(checked)?.stems().len();
        let mut tract = crate::model::tract_stage(checked, Threads::One)?;
        let want = render(tract.as_mut(), stems)?;
        let mut full = NativeEngine::build(checked, StemsPrecision::Full, Threads::One)?;
        let db = worst_snr_db(&want, &render(&mut full, stems)?, stems);
        c.full_db = Some(db);
        if db < PARITY_DB {
            return Err(format!(
                "the native engine differs from the reference on this model ({db:.0} dB)"
            ));
        }
        let mut eff = NativeEngine::build(checked, StemsPrecision::Efficient, Threads::One)?;
        let edb = worst_snr_db(&want, &render(&mut eff, stems)?, stems);
        c.efficient_db = Some(edb);
        c.efficient = edb >= EFFICIENT_DB;
        Ok(())
    })();
    match r {
        Ok(()) => c.native = true,
        Err(e) => c.reason = Some(e),
    }
    log::info!(
        "stems: native engine check: native {}, Full {:?} dB, Efficient {:?} dB{}",
        c.native,
        c.full_db.map(|d| d.round()),
        c.efficient_db.map(|d| d.round()),
        c.reason
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    );
    c
}

//! One specialist of the bundled architecture for one 128-frame hop:
//! the carrier STFT (1024 or 2048 points; its length is the analysis
//! window's), plus a 4096-point log-magnitude path when the graph has
//! long encoders, band encoders (plus a projection of other specialists'
//! global GRU states when the graph takes them), two layers of band GRU and global
//! GRU, mask heads with one or more head sets (one stem each, the R9
//! guitar and piano pair has two), an optional smooth magnitude bound on
//! each complex mask, complex mask and inverse STFT overlap-add per stem,
//! plus the gated waveform branch when the graph has one. `f32` math
//! throughout; the weights read once per hop are stored as [`Mat`]
//! (`f32` or `i8`). No allocation per hop.

use super::graph::{Graph, Tensor};
use super::kernels::{self, Kernels};
use audivane_protocol::ipc::StemsPrecision;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

pub const HOP: usize = 128;
const NL: usize = 4096;
const NBL: usize = NL / 2 + 1;
/// Largest band or global width accepted.
const MAX_WIDTH: usize = 1024;
const MAX_BANDS: usize = 256;
const MAX_BASIS: usize = 4096;
/// Most head sets (stems) one specialist makes.
pub const MAX_HEADS: usize = 4;

/// Where a kind's weights are named: `backbone` the initializer prefix
/// of the backbone (`drums.model.backbone`, `trunks.0.backbone`), `model`
/// that of the rest (R3's waveform branch), `nodes` the path of the
/// weights' consuming nodes (`/backbone/` in R3, `/` in the pair).
pub struct Names<'a> {
    pub backbone: &'a str,
    pub model: &'a str,
    pub nodes: &'a str,
}

/// The fixed buffers and constants a specialist applies as its graph
/// does, read by the caller (by name or at the nodes its kind pins).
pub struct Fixed {
    /// The carrier's analysis window: its length is the carrier's.
    pub analysis: Vec<f32>,
    /// The long features' window (`[4096]`) when the graph has them.
    pub long: Option<Vec<f32>>,
    pub synthesis: Vec<f32>,
    pub denominator: Vec<f32>,
    /// `B²` of the smooth bound `m / sqrt(1 + |m|² / B²)` on each complex
    /// mask, if the heads have one.
    pub bound: Option<f32>,
}

/// A weight matrix, row-major `[blocks · rows][n]`: `f32`, or `i8` with
/// one scale per output column and block (per band where the weights are
/// per band).
pub enum Mat {
    F32(Vec<f32>),
    I8 {
        w: Vec<i8>,
        scales: Vec<f32>,
        rows: usize,
    },
}

/// Symmetric per-column `i8`: scale `max |w| / 127` (1 for a zero
/// column), rounded and clamped to ±127.
pub fn quantize(w: &[f32], n: usize, rows: usize) -> (Vec<i8>, Vec<f32>) {
    let blocks = w.len() / (rows * n);
    let mut scales = vec![0f32; blocks * n];
    let mut q = vec![0i8; w.len()];
    for b in 0..blocks {
        let blk = &w[b * rows * n..(b + 1) * rows * n];
        for j in 0..n {
            let m = (0..rows).map(|i| blk[i * n + j].abs()).fold(0f32, f32::max);
            let s = if m > 0.0 { m / 127.0 } else { 1.0 };
            scales[b * n + j] = s;
            for i in 0..rows {
                q[b * rows * n + i * n + j] =
                    (blk[i * n + j] / s).round().clamp(-127.0, 127.0) as i8;
            }
        }
    }
    (q, scales)
}

impl Mat {
    /// `w` holds blocks of `rows` input rows by `n` outputs. Efficient
    /// stores `i8` when `n` is a multiple of 8 (odd heads stay `f32`).
    fn new(w: Vec<f32>, n: usize, rows: usize, prec: StemsPrecision) -> Result<Mat, String> {
        if n == 0 || rows == 0 || !w.len().is_multiple_of(rows * n) {
            return Err("weight shape".into());
        }
        if prec == StemsPrecision::Efficient && n.is_multiple_of(8) {
            let (w, scales) = quantize(&w, n, rows);
            return Ok(Mat::I8 { w, scales, rows });
        }
        Ok(Mat::F32(w))
    }

    /// `out = b + x · W[at..]` over the `x.len()` rows starting at row
    /// offset `at` (in values).
    #[inline]
    fn mv(&self, k: &Kernels, at: usize, x: &[f32], b: Option<&[f32]>, out: &mut [f32]) {
        let len = x.len() * out.len();
        match self {
            Mat::F32(w) => (k.mv)(x, &w[at..at + len], b, out),
            Mat::I8 { w, scales, rows } => {
                let n = out.len();
                let blk = at / (rows * n);
                (k.mv_i8)(x, &w[at..at + len], &scales[blk * n..(blk + 1) * n], b, out)
            }
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Mat::F32(w) => w.len() * 4,
            Mat::I8 { w, scales, .. } => w.len() + scales.len() * 4,
        }
    }
}

fn transpose(t: &Tensor) -> Result<Vec<f32>, String> {
    if t.dims.len() != 2 {
        return Err("expected a matrix".into());
    }
    let (r, c) = (t.dims[0], t.dims[1]);
    let mut o = vec![0f32; r * c];
    for i in 0..r {
        for j in 0..c {
            o[j * r + i] = t.data[i * c + j];
        }
    }
    Ok(o)
}

fn want(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("unexpected shape: {what}"))
    }
}

fn vector(t: Tensor, len: usize, what: &str) -> Result<Vec<f32>, String> {
    want(t.dims.iter().product::<usize>() == len, what)?;
    Ok(t.data)
}

/// The band GRU (batched over bands, `f32`): weights transposed to
/// `[in][3H]`.
struct LocalGru {
    wi: Vec<f32>,
    bi: Vec<f32>,
    wh: Vec<f32>,
    bh: Vec<f32>,
    h: usize,
}

impl LocalGru {
    fn load(g: &Graph, p: &str, h: usize) -> Result<LocalGru, String> {
        let wi = g.get(&format!("{p}.weight_ih_l0"))?;
        let wh = g.get(&format!("{p}.weight_hh_l0"))?;
        want(wi.dims == [3 * h, h] && wh.dims == [3 * h, h], "band GRU")?;
        Ok(LocalGru {
            h,
            wi: transpose(&wi)?,
            bi: vector(g.get(&format!("{p}.bias_ih_l0"))?, 3 * h, "band GRU bias")?,
            wh: transpose(&wh)?,
            bh: vector(g.get(&format!("{p}.bias_hh_l0"))?, 3 * h, "band GRU bias")?,
        })
    }

    fn step(
        &self,
        k: &Kernels,
        x: &[f32],
        h: &mut [f32],
        m: usize,
        gi: &mut [f32],
        gh: &mut [f32],
    ) {
        let w = self.h;
        let (gi, gh) = (&mut gi[..3 * w * m], &mut gh[..3 * w * m]);
        (k.mm)(x, m, &self.wi, &self.bi, gi);
        (k.mm)(h, m, &self.wh, &self.bh, gh);
        for ((gi, gh), h) in gi
            .chunks_exact(3 * w)
            .zip(gh.chunks_exact(3 * w))
            .zip(h.chunks_exact_mut(w))
        {
            (k.gates)(gi, gh, h);
        }
    }
}

/// The global GRU (one row; weights read once per hop).
struct GlobalGru {
    wi: Mat,
    bi: Vec<f32>,
    wh: Mat,
    bh: Vec<f32>,
    h: usize,
}

impl GlobalGru {
    fn load(g: &Graph, p: &str, gw: usize, prec: StemsPrecision) -> Result<GlobalGru, String> {
        let wi = g.get(&format!("{p}.weight_ih_l0"))?;
        let wh = g.get(&format!("{p}.weight_hh_l0"))?;
        want(
            wi.dims == [3 * gw, gw] && wh.dims == [3 * gw, gw],
            "global GRU",
        )?;
        Ok(GlobalGru {
            h: gw,
            wi: Mat::new(transpose(&wi)?, 3 * gw, gw, prec)?,
            bi: vector(
                g.get(&format!("{p}.bias_ih_l0"))?,
                3 * gw,
                "global GRU bias",
            )?,
            wh: Mat::new(transpose(&wh)?, 3 * gw, gw, prec)?,
            bh: vector(
                g.get(&format!("{p}.bias_hh_l0"))?,
                3 * gw,
                "global GRU bias",
            )?,
        })
    }

    fn step(&self, k: &Kernels, x: &[f32], h: &mut [f32], gi: &mut [f32], gh: &mut [f32]) {
        let w = self.h;
        let (gi, gh) = (&mut gi[..3 * w], &mut gh[..3 * w]);
        self.wi.mv(k, 0, x, Some(&self.bi), gi);
        self.wh.mv(k, 0, h, Some(&self.bh), gh);
        (k.gates)(gi, gh, h);
    }
}

/// One encoder group: `nb` bands of `bpb` carrier bins (6 features each:
/// 2 channels × [re, im, log magnitude]), an optional long group (`bpb_l`
/// long bins, 2 channels × log magnitude) and its mask head (stems × 2
/// channels × `bpb` × [re, im]).
struct Group {
    start: usize,
    nb: usize,
    bpb: usize,
    w: Mat,
    b: Vec<f32>,
    /// (first long bin, long bins per band, `W [nb][2 · bpb_l][H]`).
    long: Option<(usize, usize, Mat)>,
    hw: Mat,
    hb: Vec<f32>,
}

struct Layer {
    local: LocalGru,
    local_norm: Vec<f32>,
    gin_w: Mat,
    gin_b: Vec<f32>,
    glob: GlobalGru,
    gnorm: Vec<f32>,
    gout_w: Mat,
    gout_b: Vec<f32>,
}

/// The drums waveform branch: `tanh(raw · We) · sigmoid(gnorm · Wg + bg)
/// · Wd`, windowed and overlap-added.
struct Wave {
    we: Mat,
    wg: Mat,
    bg: Vec<f32>,
    wd: Mat,
    win: Vec<f32>,
    tail: Vec<f32>,
    raw: Vec<f32>,
    enc: Vec<f32>,
    gate: Vec<f32>,
    dec: Vec<f32>,
}

pub struct Specialist {
    h: usize,
    bands: usize,
    /// Carrier length and bins.
    n: usize,
    nb: usize,
    /// Head sets (stems).
    heads: usize,
    /// `B²` of the bound.
    bound: Option<f32>,
    hist_len: usize,
    groups: Vec<Group>,
    band_identity: Vec<f32>,
    input_norm: Vec<f32>,
    layers: Vec<Layer>,
    mask_w: Mat,
    mask_b: Vec<f32>,
    /// The context projection `[values][H]` (`f32`), added to every
    /// band's encoding, if the graph takes context inputs.
    ctx_w: Option<Vec<f32>>,
    win: Vec<f32>,
    long_win: Option<Vec<f32>>,
    syn_win: Vec<f32>,
    syn_den: Vec<f32>,
    wave: Option<Wave>,
    fwd: Arc<dyn RealToComplex<f32>>,
    inv: Arc<dyn ComplexToReal<f32>>,
    fwd_l: Arc<dyn RealToComplex<f32>>,
    pub weight_bytes: usize,
    // State.
    hist: Vec<f32>,
    local_h: Vec<f32>,
    global_h: Vec<f32>,
    tail: Vec<f32>,
    // Scratch.
    frame: Vec<f32>,
    spec: Vec<Complex<f32>>,
    spec_l: Vec<Complex<f32>>,
    logmag_l: Vec<f32>,
    fscratch: Vec<Complex<f32>>,
    feat: Vec<f32>,
    long_tmp: Vec<f32>,
    /// The projected context, `[H]`.
    ctx_proj: Vec<f32>,
    x: Vec<f32>,
    y: Vec<f32>,
    gi: Vec<f32>,
    gh: Vec<f32>,
    g: Vec<f32>,
    g2: Vec<f32>,
    gout: Vec<f32>,
    mask: Vec<f32>,
    /// The masked carrier per stem, `[heads][2][nb]`.
    masked: Vec<Complex<f32>>,
    time: Vec<f32>,
    /// The stems, `[heads][2][HOP]`.
    pub out: Vec<f32>,
    /// The input delayed by one hop, `[2][HOP]`.
    pub dry: Vec<f32>,
}

impl Specialist {
    /// Read the weights named as `names` says from the checked graph `g`
    /// (`width`: its band width; `heads`: the stems it makes) and convert
    /// them for `prec`; `fixed` holds its windows and bound; `context`:
    /// it takes context inputs. Whether it has the 4096-point long path
    /// and the waveform branch is read from the graph, the carrier length
    /// from the analysis window.
    pub fn load(
        g: &Graph,
        names: &Names,
        width: usize,
        heads: usize,
        context: bool,
        fixed: Fixed,
        prec: StemsPrecision,
    ) -> Result<Specialist, String> {
        let p = names.backbone;
        let mp = names.model;
        let nd = names.nodes;
        let h = width;
        want((1..=MAX_WIDTH).contains(&h), "band width")?;
        want((1..=MAX_HEADS).contains(&heads), "head sets")?;
        let n = fixed.analysis.len();
        want(
            n.is_multiple_of(HOP) && (2 * HOP..=NL).contains(&n),
            "carrier length",
        )?;
        let nb = n / 2 + 1;
        want(
            fixed.synthesis.len() == 2 * HOP && fixed.denominator.len() == HOP,
            "synthesis window",
        )?;
        want(
            fixed.bound.is_none_or(|b| b.is_finite() && b > 0.0),
            "mask bound",
        )?;
        let ng = (0..64)
            .take_while(|i| g.has(&format!("{p}.encoders.{i}.bias")))
            .count();
        want(ng > 0, "no encoders")?;
        let has_long = g.has_node(&format!("{nd}long_encoders.0/MatMul_output_0"));
        want(has_long == fixed.long.is_some(), "long window")?;
        let mut groups = Vec::with_capacity(ng);
        let (mut start, mut start_l) = (0, 0);
        let mut bytes = 0;
        let mut bands = 0;
        for gi in 0..ng {
            let w = g.node_weight(&format!("{nd}encoders.{gi}/MatMul_output_0"))?;
            want(
                w.dims.len() == 3 && w.dims[2] == h && w.dims[1].is_multiple_of(6),
                "encoder",
            )?;
            let (nb, inp) = (w.dims[0], w.dims[1]);
            let bpb = inp / 6;
            let long = if has_long {
                let wl = g.node_weight(&format!("{nd}long_encoders.{gi}/MatMul_output_0"))?;
                want(
                    wl.dims.len() == 3
                        && wl.dims[0] == nb
                        && wl.dims[2] == h
                        && wl.dims[1].is_multiple_of(2),
                    "long encoder",
                )?;
                let bl = wl.dims[1] / 2;
                let s = start_l;
                start_l += nb * bl;
                Some((s, bl, Mat::new(wl.data, h, wl.dims[1], prec)?))
            } else {
                None
            };
            let hw = g.node_weight(&format!("{nd}mask_heads.{gi}/MatMul_output_0"))?;
            want(hw.dims == [nb, h, heads * 4 * bpb], "mask head")?;
            let gr = Group {
                start,
                nb,
                bpb,
                w: Mat::new(w.data, h, inp, prec)?,
                b: vector(
                    g.get(&format!("{p}.encoders.{gi}.bias"))?,
                    nb * h,
                    "encoder bias",
                )?,
                long,
                hw: Mat::new(hw.data, heads * 4 * bpb, h, prec)?,
                hb: vector(
                    g.get(&format!("{p}.mask_heads.{gi}.bias"))?,
                    nb * heads * 4 * bpb,
                    "mask head bias",
                )?,
            };
            bytes += gr.w.bytes() + gr.hw.bytes() + gr.long.as_ref().map_or(0, |l| l.2.bytes());
            groups.push(gr);
            start += nb * bpb;
            bands += nb;
        }
        want(start == nb, "the bands do not cover the spectrum")?;
        if has_long {
            want(start_l == NBL, "the long bands do not cover the spectrum")?;
        }
        let bi = g.get(&format!("{p}.band_identity"))?;
        want(bi.dims == [bands, h] && bands <= MAX_BANDS, "band identity")?;
        let mut layers = Vec::with_capacity(2);
        for l in 0..2 {
            let gin = g.node_weight(&format!("{nd}global_in.{l}/MatMul_output_0"))?;
            let gout = g.node_weight(&format!("{nd}global_out.{l}/MatMul_output_0"))?;
            want(gin.dims.len() == 2 && gin.dims[0] == bands * h, "global in")?;
            let gw = gin.dims[1];
            want(
                (1..=MAX_WIDTH).contains(&gw) && gout.dims == [gw, bands * h],
                "global out",
            )?;
            layers.push(Layer {
                local: LocalGru::load(g, &format!("{p}.local.{l}"), h)?,
                local_norm: vector(g.get(&format!("{p}.local_norm.{l}.weight"))?, h, "norm")?,
                gin_w: Mat::new(gin.data, gw, bands * h, prec)?,
                gin_b: vector(
                    g.get(&format!("{p}.global_in.{l}.bias"))?,
                    gw,
                    "global in bias",
                )?,
                glob: GlobalGru::load(g, &format!("{p}.global_memory.{l}"), gw, prec)?,
                gnorm: vector(g.get(&format!("{p}.global_norm.{l}.weight"))?, gw, "norm")?,
                gout_w: Mat::new(gout.data, bands * h, gw, prec)?,
                gout_b: vector(
                    g.get(&format!("{p}.global_out.{l}.bias"))?,
                    bands * h,
                    "global out bias",
                )?,
            });
        }
        want(layers[0].glob.h == layers[1].glob.h, "global widths differ")?;
        want(
            !g.has(&format!("{p}.local.2.weight_ih_l0")),
            "more than two layers",
        )?;
        for l in &layers {
            bytes += 4 * (l.local.wi.len() + l.local.wh.len())
                + l.gin_w.bytes()
                + l.gout_w.bytes()
                + l.glob.wi.bytes()
                + l.glob.wh.bytes();
        }
        let gdim = layers[0].glob.h;
        let wave = if g.has_node("/waveform_encode/MatMul_output_0") {
            let we = g.node_weight("/waveform_encode/MatMul_output_0")?;
            let wg = g.node_weight("/waveform_gates/MatMul_output_0")?;
            let wd = g.node_weight("/waveform_decode/MatMul_output_0")?;
            want(
                we.dims.len() == 2 && we.dims[0] == 2 * 2 * HOP,
                "waveform encoder",
            )?;
            let e = we.dims[1];
            want((1..=MAX_BASIS).contains(&e), "waveform basis")?;
            want(
                wg.dims == [gdim, e] && wd.dims == [e, 2 * 2 * HOP],
                "waveform gates and decoder",
            )?;
            Some(Wave {
                we: Mat::new(we.data, e, 4 * HOP, prec)?,
                wg: Mat::new(wg.data, e, gdim, prec)?,
                bg: vector(
                    g.get(&format!("{mp}.waveform_gates.bias"))?,
                    e,
                    "waveform gate bias",
                )?,
                wd: Mat::new(wd.data, 4 * HOP, e, prec)?,
                win: vector(
                    g.get(&format!("{mp}.synthesis.window"))?,
                    2 * HOP,
                    "waveform window",
                )?,
                tail: vec![0.0; 2 * HOP],
                raw: vec![0.0; 4 * HOP],
                enc: vec![0.0; e],
                gate: vec![0.0; e],
                dec: vec![0.0; 4 * HOP],
            })
        } else {
            None
        };
        bytes += wave
            .as_ref()
            .map_or(0, |w| w.we.bytes() + w.wg.bytes() + w.wd.bytes());
        let mask_w = g.node_weight(&format!("{nd}mask_hidden/MatMul_output_0"))?;
        want(mask_w.dims == [bands, h, h], "mask hidden")?;
        let mask_w = Mat::new(mask_w.data, h, h, prec)?;
        bytes += mask_w.bytes();
        let ctx_node = format!("{nd}context/MatMul_output_0");
        want(g.has_node(&ctx_node) == context, "context projection")?;
        let ctx_w = if context {
            let w = g.node_weight(&ctx_node)?;
            want(
                w.dims.len() == 2 && w.dims[1] == h && w.dims[0] <= 4 * MAX_WIDTH,
                "context projection",
            )?;
            // Kept `f32` at either precision: one row of MACs per hop.
            bytes += 4 * w.data.len();
            Some(w.data)
        } else {
            None
        };
        let mut pl = RealFftPlanner::<f32>::new();
        let fwd = pl.plan_fft_forward(n);
        let inv = pl.plan_fft_inverse(n);
        let fwd_l = pl.plan_fft_forward(NL);
        let fs = fwd
            .get_scratch_len()
            .max(inv.get_scratch_len())
            .max(fwd_l.get_scratch_len());
        let nl = layers.len();
        let hist_len = if has_long { NL.max(n) } else { n } - HOP;
        let max_bpb = groups.iter().map(|g| g.bpb).max().unwrap_or(0);
        let max_in = groups
            .iter()
            .map(|g| (6 * g.bpb).max(g.long.as_ref().map_or(0, |l| 2 * l.1)))
            .max()
            .unwrap_or(0);
        Ok(Specialist {
            h,
            bands,
            n,
            nb,
            heads,
            bound: fixed.bound,
            hist_len,
            groups,
            band_identity: bi.data,
            input_norm: vector(g.get(&format!("{p}.input_norm.weight"))?, h, "norm")?,
            mask_w,
            mask_b: vector(
                g.get(&format!("{p}.mask_hidden.bias"))?,
                bands * h,
                "mask hidden bias",
            )?,
            ctx_w,
            win: fixed.analysis,
            long_win: match fixed.long {
                Some(w) if w.len() == NL => Some(w),
                Some(_) => return Err("unexpected shape: long window".into()),
                None => None,
            },
            syn_win: fixed.synthesis,
            syn_den: fixed.denominator,
            wave,
            layers,
            fwd,
            inv,
            fwd_l,
            weight_bytes: bytes,
            hist: vec![0.0; 2 * hist_len],
            local_h: vec![0.0; nl * bands * h],
            global_h: vec![0.0; nl * gdim],
            tail: vec![0.0; heads * 2 * HOP],
            frame: vec![0.0; NL.max(n)],
            spec: vec![Complex::default(); 2 * nb],
            spec_l: vec![Complex::default(); NBL],
            logmag_l: vec![0.0; 2 * NBL],
            fscratch: vec![Complex::default(); fs],
            feat: vec![0.0; max_in],
            long_tmp: vec![0.0; h],
            ctx_proj: vec![0.0; h],
            x: vec![0.0; bands * h],
            y: vec![0.0; bands * h],
            gi: vec![0.0; 3 * gdim.max(h * bands)],
            gh: vec![0.0; 3 * gdim.max(h * bands)],
            g: vec![0.0; gdim],
            g2: vec![0.0; gdim],
            gout: vec![0.0; bands * h],
            mask: vec![0.0; heads * 4 * max_bpb],
            masked: vec![Complex::default(); heads * 2 * nb],
            time: vec![0.0; n],
            out: vec![0.0; heads * 2 * HOP],
            dry: vec![0.0; 2 * HOP],
        })
    }

    /// Zero state (a new stream).
    pub fn reset(&mut self) {
        self.hist.fill(0.0);
        self.local_h.fill(0.0);
        self.global_h.fill(0.0);
        self.tail.fill(0.0);
        if let Some(w) = &mut self.wave {
            w.tail.fill(0.0);
        }
    }

    /// Stems it makes.
    pub fn heads(&self) -> usize {
        self.heads
    }

    /// Context values it takes per hop (0 without context inputs).
    pub fn context_len(&self) -> usize {
        self.ctx_w.as_ref().map_or(0, |w| w.len() / self.h)
    }

    /// Its last layer's global GRU state (what a context input reads).
    pub fn global_last(&self) -> &[f32] {
        let gd = self.layers[self.layers.len() - 1].glob.h;
        &self.global_h[self.global_h.len() - gd..]
    }

    /// One hop of planar `[2][HOP]` input and its context values `ctx`
    /// ([`Self::context_len`]): the stems in [`Self::out`], the input one
    /// hop back in [`Self::dry`].
    pub fn step(&mut self, k: &Kernels, chunk: &[f32], ctx: &[f32]) -> Result<(), String> {
        if chunk.len() != 2 * HOP || ctx.len() != self.context_len() {
            return Err("native engine: wrong hop length".into());
        }
        let (h, bands, hl, n, nb) = (self.h, self.bands, self.hist_len, self.n, self.nb);
        // Analysis: the carrier STFT over the last `n` samples; the long
        // log magnitude over the last 4096 when the model has it.
        let mut psum = 0f32;
        let mut psum_l = 0f32;
        for c in 0..2 {
            let hist = &mut self.hist[c * hl..(c + 1) * hl];
            let ck = &chunk[c * HOP..(c + 1) * HOP];
            self.dry[c * HOP..(c + 1) * HOP].copy_from_slice(&hist[hl - HOP..]);
            if let Some(wv) = self.wave.as_mut() {
                let half = wv.raw.len() / 2;
                wv.raw[c * half..c * half + half - HOP].copy_from_slice(&hist[hl - (half - HOP)..]);
                wv.raw[c * half + half - HOP..(c + 1) * half].copy_from_slice(ck);
            }
            if let Some(lw) = &self.long_win {
                let past = hist[hl - (NL - HOP)..].iter();
                for ((f, s), w) in self.frame.iter_mut().zip(past.chain(ck)).zip(lw) {
                    *f = s * w;
                }
                self.fwd_l
                    .process_with_scratch(
                        &mut self.frame[..NL],
                        &mut self.spec_l,
                        &mut self.fscratch,
                    )
                    .map_err(|e| format!("native engine: {e}"))?;
                let lm = &mut self.logmag_l[c * NBL..(c + 1) * NBL];
                for (l, z) in lm.iter_mut().zip(&self.spec_l) {
                    *l = z.norm_sqr();
                    psum_l += *l;
                }
            }
            for ((f, s), w) in self.frame[..n]
                .iter_mut()
                .zip(hist[hl - (n - HOP)..].iter().chain(ck))
                .zip(&self.win)
            {
                *f = s * w;
            }
            hist.copy_within(HOP.., 0);
            hist[hl - HOP..].copy_from_slice(ck);
            let sp = &mut self.spec[c * nb..(c + 1) * nb];
            self.fwd
                .process_with_scratch(&mut self.frame[..n], sp, &mut self.fscratch)
                .map_err(|e| format!("native engine: {e}"))?;
            psum += sp.iter().map(|z| z.norm_sqr()).sum::<f32>();
        }
        let inv_rms = 1.0 / (psum / (2 * nb) as f32).max(1e-8).sqrt();
        if self.long_win.is_some() {
            let inv_l = 1.0 / (psum_l / (2 * NBL) as f32).max(1e-8).sqrt();
            for l in self.logmag_l.iter_mut() {
                *l = ((*l + 1e-12).sqrt() * inv_l).ln_1p();
            }
        }

        // The context projection, added to every band below.
        if let Some(w) = &self.ctx_w {
            (k.mv)(ctx, w, None, &mut self.ctx_proj);
        }
        // Band encoders → x [bands][H].
        let mut band = 0;
        for g in &self.groups {
            let inp = 6 * g.bpb;
            for b in 0..g.nb {
                let k0 = g.start + b * g.bpb;
                for c in 0..2 {
                    for i in 0..g.bpb {
                        let z = self.spec[c * nb + k0 + i];
                        let o = c * g.bpb * 3 + i * 3;
                        self.feat[o] = z.re * inv_rms;
                        self.feat[o + 1] = z.im * inv_rms;
                        self.feat[o + 2] = ((z.norm_sqr() + 1e-12).sqrt() * inv_rms).ln_1p();
                    }
                }
                let xb = &mut self.x[band * h..(band + 1) * h];
                g.w.mv(
                    k,
                    b * inp * h,
                    &self.feat[..inp],
                    Some(&g.b[b * h..(b + 1) * h]),
                    xb,
                );
                if let Some((sl, bl, wl)) = &g.long {
                    let k0 = sl + b * bl;
                    for c in 0..2 {
                        self.feat[c * bl..(c + 1) * bl]
                            .copy_from_slice(&self.logmag_l[c * NBL + k0..c * NBL + k0 + bl]);
                    }
                    wl.mv(
                        k,
                        b * 2 * bl * h,
                        &self.feat[..2 * bl],
                        None,
                        &mut self.long_tmp,
                    );
                    for (x, t) in xb.iter_mut().zip(&self.long_tmp) {
                        *x += t;
                    }
                }
                if self.ctx_w.is_some() {
                    for (x, t) in xb.iter_mut().zip(&self.ctx_proj) {
                        *x += t;
                    }
                }
                band += 1;
            }
        }
        (k.silu)(&mut self.x);
        for (x, e) in self.x.iter_mut().zip(&self.band_identity) {
            *x += e;
        }
        (k.rmsnorm)(&mut self.x, &self.input_norm);

        // Backbone.
        for (l, ly) in self.layers.iter().enumerate() {
            let lh = &mut self.local_h[l * bands * h..(l + 1) * bands * h];
            ly.local
                .step(k, &self.x, lh, bands, &mut self.gi, &mut self.gh);
            for ((y, x), s) in self.y.iter_mut().zip(&self.x).zip(lh.iter()) {
                *y = x + s;
            }
            (k.rmsnorm)(&mut self.y, &ly.local_norm);
            let gd = ly.glob.h;
            ly.gin_w.mv(k, 0, &self.y, Some(&ly.gin_b), &mut self.g);
            let gh = &mut self.global_h[l * gd..(l + 1) * gd];
            ly.glob.step(k, &self.g, gh, &mut self.gi, &mut self.gh);
            for ((a, g), s) in self.g2.iter_mut().zip(&self.g).zip(gh.iter()) {
                *a = g + s;
            }
            (k.rmsnorm)(&mut self.g2, &ly.gnorm);
            ly.gout_w
                .mv(k, 0, &self.g2, Some(&ly.gout_b), &mut self.gout);
            for ((x, y), o) in self.x.iter_mut().zip(&self.y).zip(&self.gout) {
                *x = y + o;
            }
        }

        // Mask hidden (per band), heads, the complex masks (bounded if the
        // kind has the bound) on the carrier, one masked copy per stem.
        for b in 0..bands {
            self.mask_w.mv(
                k,
                b * h * h,
                &self.x[b * h..(b + 1) * h],
                Some(&self.mask_b[b * h..(b + 1) * h]),
                &mut self.y[b * h..(b + 1) * h],
            );
        }
        (k.silu)(&mut self.y);
        let mut band = 0;
        for g in &self.groups {
            let o = self.heads * 4 * g.bpb;
            for b in 0..g.nb {
                g.hw.mv(
                    k,
                    b * h * o,
                    &self.y[band * h..(band + 1) * h],
                    Some(&g.hb[b * o..(b + 1) * o]),
                    &mut self.mask[..o],
                );
                let k0 = g.start + b * g.bpb;
                // Head columns: [stem][channel][bin][re, im].
                for (sc, m) in self.mask[..o].chunks_exact(2 * g.bpb).enumerate() {
                    let c = sc % 2;
                    let z = &self.spec[c * nb + k0..c * nb + k0 + g.bpb];
                    let at = sc * nb + k0;
                    let dst = &mut self.masked[at..at + g.bpb];
                    for ((d, z), m) in dst.iter_mut().zip(z).zip(m.as_chunks::<2>().0) {
                        let (mut mr, mut mi) = (m[0], m[1]);
                        if let Some(b2) = self.bound {
                            // As the graph: m · 1 / sqrt(|m|² / B² + 1).
                            let r = 1.0 / ((mr * mr + mi * mi) / b2 + 1.0).sqrt();
                            mr *= r;
                            mi *= r;
                        }
                        *d = Complex::new(z.re * mr - z.im * mi, z.re * mi + z.im * mr);
                    }
                }
                band += 1;
            }
        }

        // Synthesis per stem: inverse FFT (1/n), the last 256 samples
        // windowed and overlap-added with the tail.
        let scale = 1.0 / n as f32;
        for sc in 0..2 * self.heads {
            let sp = &mut self.masked[sc * nb..(sc + 1) * nb];
            sp[0].im = 0.0;
            sp[nb - 1].im = 0.0;
            self.inv
                .process_with_scratch(sp, &mut self.time, &mut self.fscratch)
                .map_err(|e| format!("native engine: {e}"))?;
            let seg = &self.time[n - 2 * HOP..];
            let tail = &mut self.tail[sc * HOP..(sc + 1) * HOP];
            let out = &mut self.out[sc * HOP..(sc + 1) * HOP];
            for i in 0..HOP {
                out[i] = (seg[i] * scale * self.syn_win[i] + tail[i]) / self.syn_den[i];
                tail[i] = seg[HOP + i] * scale * self.syn_win[HOP + i];
            }
        }
        // The drums waveform branch (gated by the last global norm).
        if let Some(wv) = self.wave.as_mut() {
            wv.we.mv(k, 0, &wv.raw, None, &mut wv.enc);
            wv.wg.mv(k, 0, &self.g2, Some(&wv.bg), &mut wv.gate);
            for (e, g) in wv.enc.iter_mut().zip(&wv.gate) {
                *e = kernels::tanh(*e) * kernels::sigmoid(*g);
            }
            wv.wd.mv(k, 0, &wv.enc, None, &mut wv.dec);
            let seg = wv.dec.len() / 2;
            for c in 0..2 {
                let d = &wv.dec[c * seg..(c + 1) * seg];
                for i in 0..HOP {
                    self.out[c * HOP + i] += d[i] * wv.win[i] + wv.tail[c * HOP + i];
                    wv.tail[c * HOP + i] = d[HOP + i] * wv.win[HOP + i];
                }
            }
        }
        Ok(())
    }
}

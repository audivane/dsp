//! The runtime of a tunable cascade ([`crate::upsampling::design::tunable`])
//! whose rows are not all one fixed recipe (those build as their preset):
//! one x2 stage per doubling, input side first, each zero-stuffing by 2,
//! filtering at its output rate and multiplying by 2 once.
//!
//! - A FIR stage (a fixed FIR recipe or a Kaiser stage) is the presets'
//!   polyphase FFT block convolution ([`super::stage::FirStage`], the
//!   factor folded into its branch spectra).
//! - A fixed recursive row is the presets' direct-form recursion
//!   ([`super::iir`], its fixed FMA order), its input stuffed times 2.
//! - Elliptic and inverse Chebyshev stages are transposed direct-form II
//!   sections in their designed order, f64 with fused multiply-adds
//!   ([`Section::step`]), their input stuffed times 2: bit for bit the
//!   design's clocked impulse.
//!
//! Every state and buffer is allocated at construction. The latency and
//! span are the design's ([`Designed::delay`], [`Designed::span`]). The
//! headroom is applied once, at the output ([`UpsamplerRuntime::scale_output`]);
//! the gate's bounded-input peak is reported, not applied, and the limiter
//! handles overs.

use super::iir::{FLUSH_BELOW, IirCascade, StageState, Table};
use super::stage::FirStage;
use crate::upsampling::design::tunable::iir::Section;
use crate::upsampling::design::tunable::{Designed, StageFilter};
use crate::upsampling::presets::{UpsamplerRuntime, fma_available};
use audivane_protocol::RateRatio;

/// Samples a section stage runs through all its sections at a time (a
/// block stays in L1 across the sections).
const CHUNK: usize = 512;

/// What one stage runs (shared by the channels).
#[derive(Clone)]
enum Filter {
    Fir,
    Direct(Table),
    Sections(Vec<Section>),
}

/// One stage of one channel.
enum State {
    Fir(Box<FirStage>),
    /// The stuffed input and the output, each with `order` history samples
    /// in front.
    Direct(StageState),
    /// `[s1, s2]` per section.
    Sections(Vec<[f64; 2]>),
}

/// A mixed tunable cascade.
pub struct TunableRuntime {
    ratio: usize,
    channels: usize,
    max_block: usize,
    /// `[stage]`.
    filters: Vec<Filter>,
    /// `[channel][stage]`.
    state: Vec<Vec<State>>,
    /// `[channel][stage]`: each stage's output but the last one's.
    bufs: Vec<Vec<Vec<f64>>>,
    /// The feed-forward sums of a direct-form stage, two channels (empty
    /// without one).
    bsum: [Vec<f64>; 2],
    gain: f64,
    use_fma: bool,
    latency: usize,
    span: usize,
}

impl TunableRuntime {
    /// The runtime of the designed cascade `d` for `channels` channels of
    /// at most `max_block` input frames per call.
    pub fn new(d: &Designed, channels: usize, max_block: usize) -> Self {
        let n = d.stages.len();
        let ratio = 1usize << n;
        let filters: Vec<Filter> = d
            .stages
            .iter()
            .map(|s| match &s.filter {
                StageFilter::Fir(_) => Filter::Fir,
                StageFilter::Direct { b, a } => Filter::Direct(Table { b, a }),
                StageFilter::Sections(s) => Filter::Sections(s.clone()),
            })
            .collect();
        let make = || -> Vec<State> {
            d.stages
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let len = max_block << (i + 1);
                    match &s.filter {
                        StageFilter::Fir(h) => State::Fir(Box::new(FirStage::new(h, 2))),
                        StageFilter::Direct { a, .. } => {
                            let order = a.len() - 1;
                            State::Direct(StageState {
                                x: vec![0.0; order + len],
                                y: vec![0.0; order + len],
                            })
                        }
                        StageFilter::Sections(s) => State::Sections(vec![[0.0; 2]; s.len()]),
                    }
                })
                .collect()
        };
        let state: Vec<Vec<State>> = (0..channels).map(|_| make()).collect();
        // The block delay of the FIR stages, as the design counts it.
        debug_assert_eq!(
            make()
                .iter()
                .enumerate()
                .map(|(i, s)| match s {
                    State::Fir(f) => f.block_latency() * (ratio >> (i + 1)),
                    _ => 0,
                })
                .sum::<usize>(),
            d.buffering
        );
        let bufs = (0..channels)
            .map(|_| {
                (0..n - 1)
                    .map(|i| vec![0.0; max_block << (i + 1)])
                    .collect()
            })
            .collect();
        let direct = filters
            .iter()
            .enumerate()
            .filter(|(_, f)| matches!(f, Filter::Direct(_)))
            .map(|(i, _)| max_block << (i + 1))
            .max()
            .unwrap_or(0);
        Self {
            ratio,
            channels,
            max_block,
            filters,
            state,
            bufs,
            bsum: [vec![0.0; direct], vec![0.0; direct]],
            gain: 1.0,
            use_fma: fma_available(),
            latency: d.delay,
            span: d.span,
        }
    }
}

/// Stage `s`'s output slice of `len` samples in a channel: its buffer, or
/// the channel's output after the last stage.
fn dst<'a>(
    bufs: &'a mut [Vec<f64>],
    out: &'a mut [f64],
    s: usize,
    last: usize,
    len: usize,
) -> &'a mut [f64] {
    if s == last { out } else { &mut bufs[s][..len] }
}

/// Stage `s`'s input (`len_in` samples) and output slices in a channel.
fn io<'a>(
    input: &'a [f64],
    bufs: &'a mut [Vec<f64>],
    out: &'a mut [f64],
    s: usize,
    last: usize,
    len_in: usize,
) -> (&'a [f64], &'a mut [f64]) {
    let (done, rest) = bufs.split_at_mut(s);
    let src = if s == 0 {
        input
    } else {
        &done[s - 1][..len_in]
    };
    (src, dst(rest, out, 0, last - s, 2 * len_in))
}

/// Zero-stuff `src` by 2 into `x`, times 2.
#[inline]
fn stuff(src: &[f64], x: &mut [f64]) {
    for (pair, &v) in x.as_chunks_mut::<2>().0.iter_mut().zip(src) {
        pair[0] = 2.0 * v;
        pair[1] = 0.0;
    }
}

/// Run the sections over `y` in place, `y` in chunks of [`CHUNK`], each
/// section over a whole chunk: per sample the same operations in the
/// same order as section by section.
#[inline(always)]
fn sections_one(secs: &[Section], st: &mut [[f64; 2]], y: &mut [f64]) {
    for chunk in y.chunks_mut(CHUNK) {
        for (sec, s) in secs.iter().zip(st.iter_mut()) {
            let mut v = *s;
            for y in chunk.iter_mut() {
                *y = sec.step(&mut v, *y);
            }
            *s = v;
        }
    }
}

/// [`sections_one`] for two channels at once (two independent dependency
/// chains in flight; each channel's operations as in [`sections_one`]).
#[inline(always)]
fn sections_two(
    secs: &[Section],
    sa: &mut [[f64; 2]],
    ya: &mut [f64],
    sb: &mut [[f64; 2]],
    yb: &mut [f64],
) {
    for (ca, cb) in ya.chunks_mut(CHUNK).zip(yb.chunks_mut(CHUNK)) {
        for (k, sec) in secs.iter().enumerate() {
            let (mut va, mut vb) = (sa[k], sb[k]);
            for (a, b) in ca.iter_mut().zip(cb.iter_mut()) {
                *a = sec.step(&mut va, *a);
                *b = sec.step(&mut vb, *b);
            }
            sa[k] = va;
            sb[k] = vb;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
fn sections_one_fma(secs: &[Section], st: &mut [[f64; 2]], y: &mut [f64]) {
    sections_one(secs, st, y);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
fn sections_two_fma(
    secs: &[Section],
    sa: &mut [[f64; 2]],
    ya: &mut [f64],
    sb: &mut [[f64; 2]],
    yb: &mut [f64],
) {
    sections_two(secs, sa, ya, sb, yb);
}

fn run_sections(
    use_fma: bool,
    secs: &[Section],
    a: (&mut [[f64; 2]], &mut [f64]),
    b: Option<(&mut [[f64; 2]], &mut [f64])>,
) {
    #[cfg(target_arch = "x86_64")]
    if use_fma {
        // SAFETY: the CPU supports FMA (checked at construction).
        unsafe {
            match b {
                Some(b) => sections_two_fma(secs, a.0, a.1, b.0, b.1),
                None => sections_one_fma(secs, a.0, a.1),
            }
        }
        return;
    }
    let _ = use_fma;
    match b {
        Some(b) => sections_two(secs, a.0, a.1, b.0, b.1),
        None => sections_one(secs, a.0, a.1),
    }
}

/// Zero the section states once every value is below [`FLUSH_BELOW`] (no
/// subnormal tails; see [`super::iir`]).
fn flush_sections(st: &mut [[f64; 2]]) {
    if st.iter().flatten().all(|v| v.abs() < FLUSH_BELOW) {
        st.fill([0.0; 2]);
    }
}

impl UpsamplerRuntime for TunableRuntime {
    fn ratio(&self) -> RateRatio {
        RateRatio::integer(self.ratio as u32)
    }

    fn process(&mut self, input: &[&[f64]], output: &mut [&mut [f64]]) {
        assert_eq!(input.len(), self.channels, "input channel count mismatch");
        assert_eq!(output.len(), self.channels, "output channel count mismatch");
        if self.channels == 0 {
            return;
        }
        let n_in = input[0].len();
        assert!(
            n_in <= self.max_block,
            "input frame count {n_in} exceeds max_block {}",
            self.max_block
        );
        for c in 0..self.channels {
            assert_eq!(input[c].len(), n_in, "inconsistent input slice length");
            assert_eq!(output[c].len(), n_in * self.ratio, "output length");
        }
        if n_in == 0 {
            return;
        }
        let last = self.filters.len() - 1;
        let channels = self.channels;
        for (s, filter) in self.filters.iter().enumerate() {
            let len_in = n_in << s;
            let len = 2 * len_in;
            match filter {
                Filter::Fir => {
                    for c in 0..channels {
                        let (src, out) = io(
                            input[c],
                            &mut self.bufs[c],
                            &mut *output[c],
                            s,
                            last,
                            len_in,
                        );
                        let State::Fir(st) = &mut self.state[c][s] else {
                            unreachable!("a FIR stage's state")
                        };
                        st.process(src, out);
                    }
                }
                Filter::Direct(t) => {
                    let order = t.order();
                    for c in 0..channels {
                        let (src, _) = io(
                            input[c],
                            &mut self.bufs[c],
                            &mut *output[c],
                            s,
                            last,
                            len_in,
                        );
                        let State::Direct(st) = &mut self.state[c][s] else {
                            unreachable!("a direct-form stage's state")
                        };
                        stuff(src, &mut st.x[order..order + len]);
                    }
                    let mut c = 0;
                    while c < channels {
                        let (lo, hi) = self.state.split_at_mut(c + 1);
                        let State::Direct(a) = &mut lo[c][s] else {
                            unreachable!("a direct-form stage's state")
                        };
                        let b = match hi.first_mut().map(|ch| &mut ch[s]) {
                            Some(State::Direct(b)) => Some(b),
                            _ => None,
                        };
                        let pair = b.is_some();
                        IirCascade::run(t, self.use_fma, &mut self.bsum, a, b, len);
                        c += if pair { 2 } else { 1 };
                    }
                    for c in 0..channels {
                        let State::Direct(st) = &mut self.state[c][s] else {
                            unreachable!("a direct-form stage's state")
                        };
                        dst(&mut self.bufs[c], &mut *output[c], s, last, len)
                            .copy_from_slice(&st.y[order..order + len]);
                        st.keep_history(order, len);
                    }
                }
                Filter::Sections(secs) => {
                    for c in 0..channels {
                        let (src, out) = io(
                            input[c],
                            &mut self.bufs[c],
                            &mut *output[c],
                            s,
                            last,
                            len_in,
                        );
                        stuff(src, out);
                    }
                    let mut c = 0;
                    while c < channels {
                        let (sl, sh) = self.state.split_at_mut(c + 1);
                        let (bl, bh) = self.bufs.split_at_mut(c + 1);
                        let (ol, oh) = output.split_at_mut(c + 1);
                        let State::Sections(sa) = &mut sl[c][s] else {
                            unreachable!("a section stage's state")
                        };
                        let ya = dst(&mut bl[c], &mut *ol[c], s, last, len);
                        let b = match (sh.first_mut().map(|ch| &mut ch[s]), bh.first_mut()) {
                            (Some(State::Sections(sb)), Some(bufs)) => {
                                Some((&mut sb[..], dst(bufs, &mut *oh[0], s, last, len)))
                            }
                            _ => None,
                        };
                        let pair = b.is_some();
                        run_sections(self.use_fma, secs, (sa, ya), b);
                        c += if pair { 2 } else { 1 };
                    }
                    for ch in &mut self.state {
                        if let State::Sections(st) = &mut ch[s] {
                            flush_sections(st);
                        }
                    }
                }
            }
        }
        if self.gain != 1.0 {
            for out in output.iter_mut() {
                for v in out.iter_mut() {
                    *v *= self.gain;
                }
            }
        }
    }

    fn reset(&mut self) {
        for ch in &mut self.state {
            for st in ch {
                match st {
                    State::Fir(f) => f.reset(),
                    State::Direct(d) => {
                        d.x.fill(0.0);
                        d.y.fill(0.0);
                    }
                    State::Sections(s) => s.fill([0.0; 2]),
                }
            }
        }
    }

    fn latency_out_frames(&self) -> usize {
        self.latency
    }

    fn scale_output(&mut self, gain: f64) {
        self.gain = gain;
    }

    fn impulse_span_out_frames(&self) -> usize {
        self.span
    }

    // Each channel has its own states and buffers already, and the
    // two-channel passes run each channel's operations in the one-channel
    // order: a part is bit for bit its channel here.
    fn split_channels(&mut self) -> Option<Vec<Box<dyn UpsamplerRuntime>>> {
        let state = std::mem::take(&mut self.state);
        let bufs = std::mem::take(&mut self.bufs);
        self.channels = 0;
        Some(
            state
                .into_iter()
                .zip(bufs)
                .map(|(st, b)| {
                    Box::new(TunableRuntime {
                        ratio: self.ratio,
                        channels: 1,
                        max_block: self.max_block,
                        filters: self.filters.clone(),
                        state: vec![st],
                        bufs: vec![b],
                        bsum: self.bsum.clone(),
                        gain: self.gain,
                        use_fma: self.use_fma,
                        latency: self.latency,
                        span: self.span,
                    }) as Box<dyn UpsamplerRuntime>
                })
                .collect(),
        )
    }
}

//! The stages of a filter matrix ([`crate::convolution::matrix::MatrixConvolver`]) on
//! the NUPC schedule, with the transforms shared across entries: one
//! forward transform and delay line per input channel, one accumulator and
//! inverse transform per output channel. Output `j` of a stage is
//! `Σ_e Σ_p X_in(e)[k - p] · H_e[p]` over the entries `e` into `j`, summed
//! in the frequency domain before its one inverse transform, so a full
//! `c × c` matrix costs `2c` transforms per block instead of `2c²`.
//!
//! The schedule, latency and slicing rules are the convolver's (see the
//! parent module): stage 0 runs on every base block, each tail stage
//! spreads one period's work over the period's base blocks. A tail
//! stage's period is every input's forward transform, then for each output
//! its multiply-accumulates (every entry into it, chunk by chunk of bins)
//! and its inverse transform.

use super::{
    FourStep, HeadChannel, Job, Schedule, StagePlan, TailFft, complex_mul_split,
    complex_mul_split_range, spectrum_bytes,
};
use crate::Complex64;
use crate::math::fft::{RealFftPair, SplitSpectrum, complex_mac_split, complex_mac_split_range};

/// One entry of a stage: the filter from an input to an output, its
/// partitions for this stage (scaled by `1 / (2 * block)`).
struct Entry {
    /// The input channel (head) or the index of its delay line (tail).
    line: usize,
    output: usize,
    parts: Vec<SplitSpectrum>,
}

// ---------------------------------------------------------------- stage 0

/// Stage 0 of a matrix: UPOLS on the base block, computed immediately.
pub(crate) struct MatrixHead {
    block: usize,
    channels: usize,
    entries: Vec<Entry>,
    /// The entries into each output channel.
    by_output: Vec<Vec<usize>>,
    fft: RealFftPair,
    acc: SplitSpectrum,
    time_out: Vec<f64>,
}

/// Stage 0's state: one delay line per input channel that some entry
/// reads (`None` for the others).
pub(crate) struct MatrixHeadState {
    lines: Vec<Option<HeadChannel>>,
}

impl MatrixHead {
    /// `entries`: `(output, input, partitions)`, partitions of `block`
    /// frames from filter offset 0, as [`super::HeadStage::from_spectra`]
    /// takes them.
    pub fn from_spectra(
        block: usize,
        channels: usize,
        entries: Vec<(usize, usize, Vec<SplitSpectrum>)>,
    ) -> Self {
        let fft = RealFftPair::new(2 * block);
        let entries: Vec<Entry> = entries
            .into_iter()
            .filter(|(_, _, parts)| !parts.is_empty())
            .map(|(output, input, parts)| Entry {
                line: input,
                output,
                parts,
            })
            .collect();
        debug_assert!(entries.iter().all(|e| e.line < channels
            && e.output < channels
            && e.parts.iter().all(|s| s.len() == fft.spec_len())));
        let by_output = (0..channels)
            .map(|j| {
                (0..entries.len())
                    .filter(|&e| entries[e].output == j)
                    .collect()
            })
            .collect();
        Self {
            block,
            channels,
            entries,
            by_output,
            acc: SplitSpectrum::new(fft.spec_len()),
            time_out: vec![0.0; 2 * block],
            fft,
        }
    }

    pub fn new_state(&self) -> MatrixHeadState {
        let lines = (0..self.channels)
            .map(|i| {
                let parts = self
                    .entries
                    .iter()
                    .filter(|e| e.line == i)
                    .map(|e| e.parts.len())
                    .max()?;
                Some(HeadChannel::new(self.block, self.fft.spec_len(), parts))
            })
            .collect();
        MatrixHeadState { lines }
    }

    /// Process one base block of every channel (`input[ch]`, `block`
    /// frames); the result overwrites `out[ch][..block]`.
    pub fn process_block(
        &mut self,
        st: &mut MatrixHeadState,
        input: &[Vec<f64>],
        out: &mut [Vec<f64>],
    ) {
        for (line, x) in st.lines.iter_mut().zip(input) {
            if let Some(line) = line {
                line.fdl_head = (line.fdl_head + 1) % line.fdl.len();
                self.fft
                    .forward_pair_into_split(&line.prev_in, x, &mut line.fdl[line.fdl_head]);
                line.prev_in.copy_from_slice(x);
            }
        }
        let b = self.block;
        for (y, entries) in out.iter_mut().zip(&self.by_output) {
            if entries.is_empty() {
                y[..b].fill(0.0);
                continue;
            }
            let mut first = true;
            for &e in entries {
                let entry = &self.entries[e];
                let line = st.lines[entry.line]
                    .as_ref()
                    .expect("an entry's input has a delay line");
                let n = line.fdl.len();
                for (p, part) in entry.parts.iter().enumerate() {
                    let x = &line.fdl[(line.fdl_head + n - p) % n];
                    if first {
                        complex_mul_split(&mut self.acc, x, part);
                        first = false;
                    } else {
                        complex_mac_split(&mut self.acc, x, part);
                    }
                }
            }
            self.fft.inverse_from_split(&self.acc, &mut self.time_out);
            y[..b].copy_from_slice(&self.time_out[b..]);
        }
    }
}

impl MatrixHeadState {
    pub fn bytes(&self) -> usize {
        self.lines.iter().flatten().map(HeadChannel::bytes).sum()
    }

    pub fn reset(&mut self) {
        for line in self.lines.iter_mut().flatten() {
            line.reset();
        }
    }

    pub fn same_shape(&self, other: &Self) -> bool {
        self.lines.len() == other.lines.len()
            && self.lines.iter().zip(&other.lines).all(|l| match l {
                (Some(d), Some(s)) => d.same_shape(s),
                (None, None) => true,
                _ => false,
            })
    }

    /// Take `other`'s state ([`Self::same_shape`]). Never allocates.
    pub fn copy_from(&mut self, other: &Self) {
        for (d, s) in self.lines.iter_mut().zip(&other.lines) {
            if let (Some(d), Some(s)) = (d, s) {
                d.copy_from(s);
            }
        }
    }
}

// ---------------------------------------------------------------- tail stages

/// One job of a matrix tail stage's period: a job of one input's forward
/// transform, or of one output's multiply-accumulate and inverse
/// transform (the one-branch [`Schedule`]'s jobs, `branch` always 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MatrixJob {
    Fwd { line: usize, job: Job },
    Out { out: usize, job: Job },
    Done,
}

/// Where a matrix tail stage is in its period (as [`super::Slicer`]).
#[derive(Clone, Copy, Debug)]
struct MatrixSlicer {
    tick: usize,
    job: MatrixJob,
    done: f64,
}

impl MatrixSlicer {
    fn idle() -> Self {
        Self {
            tick: 0,
            job: MatrixJob::Done,
            done: 0.0,
        }
    }
}

/// An output channel of a tail stage: its entries.
struct Output {
    channel: usize,
    entries: Vec<usize>,
}

/// What a matrix tail stage does in one period and how it is spread over
/// the period's base blocks, without its buffers: the runtime runs it
/// ([`MatrixTail`]) and the budget prices it ([`crate::upsampling::design::budget`])
/// through the same functions. A period is every input line's forward
/// transform, then for each output its multiply-accumulates and its
/// inverse transform.
#[derive(Clone, Debug)]
pub(crate) struct MatrixSchedule {
    /// The one-branch schedule of the stage's block.
    pub sched: Schedule,
    /// Input delay lines: the inputs some entry reads in this stage.
    pub lines: usize,
    /// The partitions of every entry into each output some entry feeds.
    pub out_parts: Vec<usize>,
    /// The model cost of one period.
    total: f64,
}

impl MatrixSchedule {
    pub fn new(sched: Schedule, lines: usize, out_parts: Vec<usize>) -> Self {
        let mut s = Self {
            sched,
            lines,
            out_parts,
            total: 0.0,
        };
        s.total = s.jobs().map(|j| s.job_cost(j)).sum();
        s
    }

    fn first_job(&self) -> MatrixJob {
        if self.lines == 0 {
            MatrixJob::Done
        } else {
            MatrixJob::Fwd {
                line: 0,
                job: self.sched.first_job(),
            }
        }
    }

    fn next_job(&self, job: MatrixJob) -> MatrixJob {
        let mac = Job::Mac {
            branch: 0,
            start: 0,
        };
        match job {
            MatrixJob::Done => MatrixJob::Done,
            MatrixJob::Fwd { line, job } => match self.sched.next_job(job) {
                Job::Mac { .. } if line + 1 < self.lines => MatrixJob::Fwd {
                    line: line + 1,
                    job: self.sched.first_job(),
                },
                Job::Mac { .. } => MatrixJob::Out { out: 0, job: mac },
                next => MatrixJob::Fwd { line, job: next },
            },
            MatrixJob::Out { out, job } => match self.sched.next_job(job) {
                Job::Done if out + 1 < self.out_parts.len() => MatrixJob::Out {
                    out: out + 1,
                    job: mac,
                },
                Job::Done => MatrixJob::Done,
                next => MatrixJob::Out { out, job: next },
            },
        }
    }

    /// The model cost of `job`.
    pub fn job_cost(&self, job: MatrixJob) -> f64 {
        match job {
            MatrixJob::Done => 0.0,
            MatrixJob::Fwd { job, .. } => self.sched.job_cost(job, 0),
            MatrixJob::Out { out, job } => self.sched.job_cost(job, self.out_parts[out]),
        }
    }

    fn jobs(&self) -> impl Iterator<Item = MatrixJob> + '_ {
        std::iter::successors(Some(self.first_job()), |&j| Some(self.next_job(j)))
            .take_while(|&j| j != MatrixJob::Done)
    }

    /// Start a base block: at a period's start, the period's first job.
    fn begin_tick(&self, s: &mut MatrixSlicer) {
        if s.tick == 0 {
            debug_assert_eq!(s.job, MatrixJob::Done, "previous period's work unfinished");
            s.job = self.first_job();
            s.done = 0.0;
        }
    }

    /// Run this base block's share of the period's work through `run`
    /// (each job in order), then move to the next base block, as
    /// [`Schedule`] does.
    fn run_share(&self, s: &mut MatrixSlicer, mut run: impl FnMut(MatrixJob)) {
        let ticks = self.sched.ticks;
        s.tick += 1;
        let last = s.tick == ticks;
        let target = self.total * s.tick as f64 / ticks as f64;
        while s.job != MatrixJob::Done {
            let cost = self.job_cost(s.job);
            if !last && s.done + 0.5 * cost > target {
                break;
            }
            run(s.job);
            s.done += cost;
            s.job = self.next_job(s.job);
        }
        if last {
            s.tick = 0;
        }
    }

    /// The jobs of one period, base block by base block, as the runtime
    /// slices them: `run(tick, job)` for each.
    pub fn for_each_sliced(&self, mut run: impl FnMut(usize, MatrixJob)) {
        let mut s = MatrixSlicer::idle();
        for tick in 0..self.sched.ticks {
            self.begin_tick(&mut s);
            self.run_share(&mut s, |job| run(tick, job));
        }
    }
}

/// A tail stage of a matrix: UPOLS on `block`-frame partitions starting at
/// a filter offset `>= 2 * block`, computed in slices across one period.
pub(crate) struct MatrixTail {
    plan: MatrixSchedule,
    /// Extra whole-partition delay: `(offset - 2 * block) / block`.
    delay_parts: usize,
    entries: Vec<Entry>,
    /// The input channel of each delay line (inputs some entry reads here).
    lines: Vec<usize>,
    /// The outputs some entry adds to here.
    outputs: Vec<Output>,
    engine: TailFft,
}

/// One input's delay line in a tail stage.
struct TailLine {
    /// The most partitions of an entry reading it, plus the stage's delay.
    fdl: Vec<SplitSpectrum>,
    fdl_head: usize,
    /// Input blocks: `input[slot]` is being filled; the previous two are
    /// being transformed.
    input: [Vec<f64>; 3],
}

pub(crate) struct MatrixTailState {
    lines: Vec<TailLine>,
    slot: usize,
    /// Output for the current period, one per stage output.
    out_cur: Vec<Vec<f64>>,
    /// Output being computed this period.
    out_next: Vec<Vec<f64>>,
    acc: SplitSpectrum,
    /// Four-step work buffer (empty for direct stages).
    work: Vec<Complex64>,
    slicer: MatrixSlicer,
}

impl MatrixTail {
    /// `entries`: `(output, input, partitions)` in natural order,
    /// partitions of `plan.block` frames from `plan.offset` on, as
    /// [`super::TailStage::from_spectra`] takes them; an entry without any
    /// is left out of the stage.
    pub fn from_spectra(
        entries: Vec<(usize, usize, Vec<SplitSpectrum>)>,
        plan: StagePlan,
        base: usize,
    ) -> Self {
        let block = plan.block;
        let sched = Schedule::new(block, 1, base);
        let mut entries: Vec<(usize, usize, Vec<SplitSpectrum>)> = entries
            .into_iter()
            .filter(|(_, _, parts)| !parts.is_empty())
            .collect();
        let engine = if sched.four.is_none() {
            TailFft::Direct {
                fft: RealFftPair::new(2 * block),
                time_out: vec![0.0; 2 * block],
            }
        } else {
            let fs = FourStep::new(block);
            for spec in entries.iter_mut().flat_map(|e| e.2.iter_mut()) {
                *spec = fs.t.permute(spec);
            }
            TailFft::FourStep(Box::new(fs))
        };
        let mut lines: Vec<usize> = entries.iter().map(|e| e.1).collect();
        lines.sort_unstable();
        lines.dedup();
        let entries: Vec<Entry> = entries
            .into_iter()
            .map(|(output, input, parts)| Entry {
                line: lines.binary_search(&input).expect("listed above"),
                output,
                parts,
            })
            .collect();
        let mut channels: Vec<usize> = entries.iter().map(|e| e.output).collect();
        channels.sort_unstable();
        channels.dedup();
        let outputs: Vec<Output> = channels
            .into_iter()
            .map(|channel| Output {
                channel,
                entries: (0..entries.len())
                    .filter(|&e| entries[e].output == channel)
                    .collect(),
            })
            .collect();
        let out_parts = outputs
            .iter()
            .map(|o| o.entries.iter().map(|&e| entries[e].parts.len()).sum())
            .collect();
        Self {
            plan: MatrixSchedule::new(sched, lines.len(), out_parts),
            delay_parts: (plan.offset - 2 * block) / block,
            entries,
            lines,
            outputs,
            engine,
        }
    }

    /// Whether any entry reaches this stage.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn new_state(&self) -> MatrixTailState {
        let block = self.plan.sched.block;
        let spec_len = block + 1;
        let lines = (0..self.lines.len())
            .map(|l| {
                let parts = self
                    .entries
                    .iter()
                    .filter(|e| e.line == l)
                    .map(|e| e.parts.len())
                    .max()
                    .unwrap_or(0);
                TailLine {
                    fdl: (0..parts + self.delay_parts)
                        .map(|_| SplitSpectrum::new(spec_len))
                        .collect(),
                    fdl_head: 0,
                    input: std::array::from_fn(|_| vec![0.0; block]),
                }
            })
            .collect();
        let work_len = match self.engine {
            TailFft::Direct { .. } => 0,
            TailFft::FourStep(_) => block,
        };
        let mut st = MatrixTailState {
            lines,
            slot: 0,
            out_cur: self.outputs.iter().map(|_| vec![0.0; block]).collect(),
            out_next: self.outputs.iter().map(|_| vec![0.0; block]).collect(),
            acc: SplitSpectrum::new(spec_len),
            work: vec![Complex64::new(0.0, 0.0); work_len],
            slicer: MatrixSlicer::idle(),
        };
        // Writes every page now, off the real-time thread.
        st.reset();
        st
    }

    /// One base block for this stage: add this period's precomputed output
    /// into `out[ch][..b0]` for every output it feeds, store the inputs
    /// (`input[ch]`, `b0` frames each), and run this block's share of the
    /// work.
    pub fn tick(&mut self, st: &mut MatrixTailState, input: &[Vec<f64>], out: &mut [Vec<f64>]) {
        let b0 = input.first().map_or(0, Vec::len);
        if st.slicer.tick == 0 {
            std::mem::swap(&mut st.out_cur, &mut st.out_next);
            st.slot = (st.slot + 1) % 3;
            for line in &mut st.lines {
                line.fdl_head = (line.fdl_head + 1) % line.fdl.len();
            }
        }
        let mut s = st.slicer;
        self.plan.begin_tick(&mut s);
        let pos = s.tick * b0;
        for (o, y) in self.outputs.iter().zip(&st.out_cur) {
            for (d, &v) in out[o.channel][..b0].iter_mut().zip(&y[pos..pos + b0]) {
                *d += v;
            }
        }
        for (line, &ch) in st.lines.iter_mut().zip(&self.lines) {
            line.input[st.slot][pos..pos + b0].copy_from_slice(&input[ch][..b0]);
        }

        let Self {
            plan,
            delay_parts,
            entries,
            outputs,
            engine,
            ..
        } = self;
        let stage = Jobs {
            sched: &plan.sched,
            delay: *delay_parts,
            entries,
            outputs,
        };
        plan.run_share(&mut s, |job| stage.run(engine, st, job));
        st.slicer = s;
    }
}

/// What running a matrix tail stage's jobs reads besides its engine and
/// state.
struct Jobs<'a> {
    sched: &'a Schedule,
    /// Extra whole-partition delay of the stage.
    delay: usize,
    entries: &'a [Entry],
    outputs: &'a [Output],
}

impl Jobs<'_> {
    /// Run `job` of the current period.
    fn run(&self, engine: &mut TailFft, st: &mut MatrixTailState, job: MatrixJob) {
        let b = self.sched.block;
        let bins = b + 1;
        let mac_chunk = self.sched.mac_chunk;
        let delay = self.delay;
        let MatrixTailState {
            lines,
            slot,
            out_next,
            acc,
            work,
            ..
        } = st;
        match (engine, job) {
            (_, MatrixJob::Done) => {}
            (engine, MatrixJob::Fwd { line, job }) => {
                let TailLine {
                    fdl,
                    fdl_head,
                    input,
                } = &mut lines[line];
                let prev = &input[(*slot + 1) % 3];
                let cur = &input[(*slot + 2) % 3];
                match (engine, job) {
                    (TailFft::Direct { fft, .. }, Job::FwdDirect) => {
                        fft.forward_pair_into_split(prev, cur, &mut fdl[*fdl_head]);
                    }
                    (TailFft::FourStep(fs), Job::FwdA(n2)) => {
                        let FourStep { t, scratch, gather } = &mut **fs;
                        let cols = n2..(n2 + t.d.cols_a).min(t.d.l);
                        t.fwd_a(gather, scratch, work, cols, prev, cur);
                    }
                    (TailFft::FourStep(fs), Job::FwdB(k1)) => {
                        let FourStep { t, scratch, .. } = &mut **fs;
                        t.fwd_b_split(scratch, work, &mut fdl[*fdl_head], k1);
                    }
                    (_, j) => unreachable!("forward job {j:?} does not match the stage engine"),
                }
            }
            (
                _,
                MatrixJob::Out {
                    out,
                    job: Job::Mac { start, .. },
                },
            ) => {
                let range = start..(start + mac_chunk).min(bins);
                let mut first = true;
                for &e in &self.outputs[out].entries {
                    let entry = &self.entries[e];
                    let line = &lines[entry.line];
                    let slots = line.fdl.len();
                    for (p, part) in entry.parts.iter().enumerate() {
                        let x = &line.fdl[(line.fdl_head + slots - p - delay) % slots];
                        if first {
                            complex_mul_split_range(acc, x, part, range.clone());
                            first = false;
                        } else {
                            complex_mac_split_range(acc, x, part, range.clone());
                        }
                    }
                }
            }
            (
                TailFft::Direct { fft, time_out },
                MatrixJob::Out {
                    out,
                    job: Job::InvDirect { .. },
                },
            ) => {
                fft.inverse_from_split(acc, time_out);
                out_next[out].copy_from_slice(&time_out[b..]);
            }
            (
                TailFft::FourStep(fs),
                MatrixJob::Out {
                    job: Job::InvB { k1, .. },
                    ..
                },
            ) => {
                let FourStep { t, scratch, .. } = &mut **fs;
                let rows = k1..(k1 + t.d.rows_b).min(t.d.m);
                t.inv_b(scratch, work, acc, rows);
            }
            (
                TailFft::FourStep(fs),
                MatrixJob::Out {
                    out,
                    job: Job::InvA { n2, .. },
                },
            ) => {
                let FourStep { t, scratch, gather } = &mut **fs;
                let cols = n2..(n2 + t.d.cols_a).min(t.d.l);
                t.inv_a(gather, scratch, work, cols, &mut out_next[out]);
            }
            (_, j) => unreachable!("job {j:?} does not match the stage engine"),
        }
    }
}

impl MatrixTailState {
    /// Bytes of the delay lines, input blocks, output double buffers,
    /// accumulator and four-step work buffer.
    pub fn bytes(&self) -> usize {
        self.lines
            .iter()
            .map(|l| {
                l.fdl.iter().map(spectrum_bytes).sum::<usize>()
                    + 8 * l.input.iter().map(Vec::len).sum::<usize>()
            })
            .sum::<usize>()
            + 8 * self
                .out_cur
                .iter()
                .chain(&self.out_next)
                .map(Vec::len)
                .sum::<usize>()
            + spectrum_bytes(&self.acc)
            + 16 * self.work.len()
    }

    pub fn reset(&mut self) {
        for line in &mut self.lines {
            for spec in &mut line.fdl {
                spec.clear();
            }
            line.fdl_head = 0;
            for buf in &mut line.input {
                buf.fill(0.0);
            }
        }
        self.slot = 0;
        for buf in self.out_cur.iter_mut().chain(&mut self.out_next) {
            buf.fill(0.0);
        }
        self.acc.clear();
        self.work.fill(Complex64::new(0.0, 0.0));
        self.slicer = MatrixSlicer::idle();
    }

    pub fn same_shape(&self, other: &Self) -> bool {
        self.lines.len() == other.lines.len()
            && self.lines.iter().zip(&other.lines).all(|(d, s)| {
                d.fdl.len() == s.fdl.len()
                    && d.fdl.first().map(SplitSpectrum::len)
                        == s.fdl.first().map(SplitSpectrum::len)
                    && d.input[0].len() == s.input[0].len()
            })
            && self.out_cur.len() == other.out_cur.len()
            && self.out_cur.first().map(Vec::len) == other.out_cur.first().map(Vec::len)
            && self.acc.len() == other.acc.len()
            && self.work.len() == other.work.len()
    }

    /// Take `other`'s state ([`Self::same_shape`]), its place in the
    /// period's sliced work included. Never allocates.
    pub fn copy_from(&mut self, other: &Self) {
        for (d, s) in self.lines.iter_mut().zip(&other.lines) {
            for (d, s) in d.fdl.iter_mut().zip(&s.fdl) {
                d.copy_from(s);
            }
            d.fdl_head = s.fdl_head;
            for (d, s) in d.input.iter_mut().zip(&s.input) {
                d.copy_from_slice(s);
            }
        }
        self.slot = other.slot;
        for (d, s) in self.out_cur.iter_mut().zip(&other.out_cur) {
            d.copy_from_slice(s);
        }
        for (d, s) in self.out_next.iter_mut().zip(&other.out_next) {
            d.copy_from_slice(s);
        }
        self.acc.copy_from(&other.acc);
        self.work.copy_from_slice(&other.work);
        self.slicer = other.slicer;
    }
}

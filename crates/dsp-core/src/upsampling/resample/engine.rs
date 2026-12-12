//! The upsampler engine: the polyphase branches of one kernel run by
//! non-uniformly partitioned overlap-save.

use crate::convolution::nupc::{HeadChannel, HeadStage, StagePlan, TailChannel, TailStage};
use crate::math::fft::{RealFftPair, RingFifo, SplitSpectrum};
use crate::upsampling::design::paths::standard::{UpsamplerDesign, try_design_kernel};

struct UpsamplerChannel {
    in_fifo: RingFifo,
    out_fifo: RingFifo,
    head: HeadChannel,
    /// One entry per tail stage (`None` never happens for the one kernel
    /// an upsampler has: its stages end where the kernel does).
    tails: Vec<Option<TailChannel>>,
}

/// The FFT polyphase engine: the `ratio` polyphase branches of one kernel
/// (`h_r[n] = h[n * ratio + r]`) convolved with the input by
/// non-uniformly partitioned overlap-save (`crate::convolution::nupc`). Stage 0 is
/// uniform at the input block `block_in` (the chain block's power of two,
/// 64 ..= 1024), so the latency is `block_in * ratio` output frames for
/// every kernel; a long kernel's later taps run in larger, time-sliced
/// stages (`crate::convolution::nupc::polyphase_plan`), one forward transform and one
/// delay line per stage shared by every branch. A kernel short enough for
/// one stage runs the uniformly partitioned engine alone.
pub struct Upsampler {
    pub(super) ratio: usize,
    channels: usize,
    max_block_in: usize,
    /// Kernel length at the output rate.
    taps: usize,
    /// The kernel's own delay in output frames (see `latency_out_frames`).
    kernel_delay: usize,
    block_in: usize,
    block_latency_out: usize,
    /// Stage 0: partitions `[0][partition][branch]`, each branch `r` holding
    /// `h_r[p * block_in ..]` scaled by `1 / (2 * block_in)`. `None` at
    /// ratio 1 or without channels.
    head: Option<HeadStage>,
    tails: Vec<TailStage>,
    ch_states: Vec<UpsamplerChannel>,
    curr_in: Vec<f64>,
    block_out_interleaved: Vec<f64>,
}

/// Largest integer ratio [`Upsampler`] runs at (44.1 kHz x64 = 2.8224 MHz).
pub const MAX_UPSAMPLER_RATIO: usize = audivane_protocol::MAX_INTEGER_RATIO as usize;

/// The spectra of the polyphase branches of `kernel` over the branch
/// samples `[offset, end)` in `block`-frame partitions, `[partition][branch]`:
/// as many partitions as the longest branch needs (`at_least_one`: one for
/// an empty range too), a shorter branch padded with zeros.
fn polyphase_partitions(
    fft: &mut RealFftPair,
    kernel: &[f64],
    ratio: usize,
    offset: usize,
    block: usize,
    end: usize,
    at_least_one: bool,
) -> Vec<Vec<SplitSpectrum>> {
    let inv_n = 1.0 / (2 * block) as f64;
    let max_branch_len = kernel.len().div_ceil(ratio);
    let stage_end = max_branch_len.min(end);
    let mut num_parts = stage_end.saturating_sub(offset).div_ceil(block);
    if at_least_one {
        num_parts = num_parts.max(1);
    }
    let partition = |fft: &mut RealFftPair, branch_buf: &mut [f64], p: usize| {
        (0..ratio)
            .map(|r| {
                branch_buf.fill(0.0);
                let mut count = 0usize;
                let first = offset + p * block;
                for (i, slot) in branch_buf.iter_mut().enumerate() {
                    let n = first + i;
                    let k_idx = n * ratio + r;
                    if n < end && k_idx < kernel.len() {
                        *slot = kernel[k_idx];
                        count = i + 1;
                    } else {
                        break;
                    }
                }
                fft.forward_padded_scaled(&branch_buf[..count], inv_n)
            })
            .collect::<Vec<_>>()
    };
    // Each partition is transformed on its own, with the same plans (a
    // clone shares them), so the spectra do not depend on the split.
    let threads = if num_parts * ratio * block >= PARALLEL_PARTITION_SAMPLES {
        crate::upsampling::design::budget::build_threads().min(num_parts)
    } else {
        1
    };
    if threads <= 1 {
        let mut branch_buf = vec![0.0; block];
        return (0..num_parts)
            .map(|p| partition(fft, &mut branch_buf, p))
            .collect();
    }
    let per = num_parts.div_ceil(threads);
    let mut parts: Vec<Vec<SplitSpectrum>> = Vec::with_capacity(num_parts);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..num_parts)
            .step_by(per)
            .map(|start| {
                let mut fft = fft.clone();
                let partition = &partition;
                scope.spawn(move || {
                    let mut branch_buf = vec![0.0; block];
                    (start..(start + per).min(num_parts))
                        .map(|p| partition(&mut fft, &mut branch_buf, p))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        for w in workers {
            parts.extend(w.join().expect("polyphase partition worker"));
        }
    });
    parts
}

/// Kernel samples (partitions x branches x block) from which the partition
/// spectra are made on several threads.
const PARALLEL_PARTITION_SAMPLES: usize = 1 << 20;

impl Upsampler {
    /// Panics when the kernel cannot be designed (see [`Upsampler::try_new`]).
    pub fn new(d: &UpsamplerDesign, channels: usize, max_block_in: usize) -> Self {
        Self::try_new(d, channels, max_block_in).unwrap_or_else(|e| panic!("upsampler: {e}"))
    }

    /// Build an upsampler, or report why its kernel cannot be designed to
    /// tolerance ([`try_design_kernel`]).
    pub fn try_new(
        d: &UpsamplerDesign,
        channels: usize,
        max_block_in: usize,
    ) -> Result<Self, crate::upsampling::minphase::MinimumPhaseError> {
        Self::build(d, channels, max_block_in, None)
    }

    /// Build an upsampler, optionally overriding the internal partition block
    /// size. The real-time path keeps the 64..=1024 clamp (bounded latency);
    /// the offline response measurement uses a larger block for long kernels,
    /// which cuts the partitioned-convolution work roughly in proportion.
    fn build(
        d: &UpsamplerDesign,
        channels: usize,
        max_block_in: usize,
        block_override: Option<usize>,
    ) -> Result<Self, crate::upsampling::minphase::MinimumPhaseError> {
        assert!(
            (1..=MAX_UPSAMPLER_RATIO).contains(&d.ratio),
            "upsampler ratio must be in 1..={MAX_UPSAMPLER_RATIO}, got {}",
            d.ratio
        );

        if d.ratio == 1 || channels == 0 {
            return Ok(Self {
                ratio: d.ratio,
                channels,
                max_block_in,
                taps: d.taps,
                kernel_delay: 0,
                block_in: 0,
                block_latency_out: 0,
                head: None,
                tails: Vec::new(),
                ch_states: Vec::new(),
                curr_in: Vec::new(),
                block_out_interleaved: Vec::new(),
            });
        }

        let kernel = try_design_kernel(d)?;
        let kernel_delay =
            crate::upsampling::design::paths::standard::kernel_delay(&kernel, d.phase);
        Ok(Self::build_from_kernel(
            &kernel,
            d.ratio,
            kernel_delay,
            channels,
            max_block_in,
            block_override,
        ))
    }

    /// Run a ready-made kernel at the output rate (for example a
    /// [`crate::upsampling::presets`] recipe). The kernel's passband gain is `ratio`
    /// (each polyphase branch sums to about 1), so an impulse of amplitude
    /// `A` comes out as `A * kernel` after the block latency.
    /// `kernel_delay` is the kernel's own delay in output frames, reported
    /// by [`Self::latency_out_frames`].
    pub fn from_kernel(
        kernel: &[f64],
        ratio: usize,
        kernel_delay: usize,
        channels: usize,
        max_block_in: usize,
    ) -> Self {
        assert!(
            (1..=MAX_UPSAMPLER_RATIO).contains(&ratio),
            "upsampler ratio must be in 1..={MAX_UPSAMPLER_RATIO}, got {ratio}"
        );
        if ratio == 1 || channels == 0 {
            let mut up = Self::build(
                &UpsamplerDesign::linear(ratio, kernel.len(), 14.0, 1.0),
                channels,
                max_block_in,
                None,
            )
            .expect("ratio-1 upsampler needs no kernel");
            up.taps = kernel.len();
            return up;
        }
        Self::build_from_kernel(kernel, ratio, kernel_delay, channels, max_block_in, None)
    }

    /// [`Self::from_kernel`] with the offline measurement's block size
    /// (one uniformly partitioned stage).
    pub(crate) fn from_kernel_with_block(
        kernel: &[f64],
        ratio: usize,
        kernel_delay: usize,
        channels: usize,
        block: usize,
    ) -> Self {
        Self::build_from_kernel(kernel, ratio, kernel_delay, channels, block, Some(block))
    }

    /// [`Self::from_kernel`] on one uniformly partitioned stage whatever
    /// the kernel's length (the engine before non-uniform partitions): a
    /// reference for tests and benchmarks.
    #[doc(hidden)]
    pub fn from_kernel_uniform(
        kernel: &[f64],
        ratio: usize,
        kernel_delay: usize,
        channels: usize,
        max_block_in: usize,
    ) -> Self {
        let block = crate::upsampling::design::budget::engine_block(max_block_in);
        Self::build_from_kernel(
            kernel,
            ratio,
            kernel_delay,
            channels,
            max_block_in,
            Some(block),
        )
    }

    fn build_from_kernel(
        kernel: &[f64],
        ratio: usize,
        kernel_delay: usize,
        channels: usize,
        max_block_in: usize,
        block_override: Option<usize>,
    ) -> Self {
        let block_in = match block_override {
            Some(block) => block.next_power_of_two().max(2),
            None => crate::upsampling::design::budget::engine_block(max_block_in),
        };
        crate::test_support::record("upsampler", || {
            crate::test_support::words(
                &[
                    ratio as u64,
                    kernel_delay as u64,
                    block_in as u64,
                    kernel.len() as u64,
                ],
                kernel,
            )
        });
        let max_branch_len = kernel.len().div_ceil(ratio);
        let plan = match block_override {
            Some(_) => vec![StagePlan {
                offset: 0,
                block: block_in,
                end: usize::MAX,
            }],
            None => crate::convolution::nupc::polyphase_plan(block_in, ratio, max_branch_len),
        };
        Self::with_plan(kernel, ratio, kernel_delay, channels, max_block_in, &plan)
    }

    /// Build on an explicit partition schedule (validated: see
    /// `crate::convolution::nupc`); stage 0's block is the input block.
    fn with_plan(
        kernel: &[f64],
        ratio: usize,
        kernel_delay: usize,
        channels: usize,
        max_block_in: usize,
        plan: &[StagePlan],
    ) -> Self {
        let block_in = plan[0].block;
        crate::convolution::nupc::validate_plan(plan, block_in);
        let mut fft = RealFftPair::new(2 * block_in);
        let head_parts =
            polyphase_partitions(&mut fft, kernel, ratio, 0, block_in, plan[0].end, true);
        let head = HeadStage::from_spectra(block_in, ratio, vec![head_parts]);
        let tails: Vec<TailStage> = plan[1..]
            .iter()
            .map(|&st| {
                let mut fft = RealFftPair::new(2 * st.block);
                let parts = polyphase_partitions(
                    &mut fft, kernel, ratio, st.offset, st.block, st.end, false,
                );
                // `[partition][branch]` to `[branch][partition]`.
                let mut by_branch: Vec<Vec<SplitSpectrum>> = (0..ratio)
                    .map(|_| Vec::with_capacity(parts.len()))
                    .collect();
                for part in parts {
                    for (branch, spec) in by_branch.iter_mut().zip(part) {
                        branch.push(spec);
                    }
                }
                TailStage::from_spectra(vec![by_branch], st, block_in, ratio)
            })
            .collect();

        let block_latency_out = block_in * ratio;
        let in_fifo_cap = block_in + max_block_in.max(block_in);
        let out_fifo_cap = block_latency_out + max_block_in.max(block_in) * ratio;

        let ch_states = (0..channels)
            .map(|_| {
                let mut out_fifo = RingFifo::with_capacity(out_fifo_cap);
                out_fifo.reset_zeros(block_latency_out);
                UpsamplerChannel {
                    in_fifo: RingFifo::with_capacity(in_fifo_cap),
                    out_fifo,
                    head: head.new_channel(0),
                    tails: tails.iter().map(|t| t.new_channel(0)).collect(),
                }
            })
            .collect();

        Self {
            ratio,
            channels,
            max_block_in,
            taps: kernel.len(),
            kernel_delay,
            block_in,
            block_latency_out,
            head: Some(head),
            tails,
            ch_states,
            curr_in: vec![0.0; block_in],
            block_out_interleaved: vec![0.0; block_latency_out],
        }
    }

    pub fn ratio(&self) -> usize {
        self.ratio
    }

    /// Algorithmic FIFO/block latency in output frames (`0` when `ratio == 1`,
    /// otherwise `block_in * ratio`). Useful when comparing against causal
    /// direct convolution of `design_kernel`.
    pub fn block_latency_out_frames(&self) -> usize {
        self.block_latency_out
    }

    /// Delay in output frames: the block latency plus the kernel's own
    /// delay (linear phase: `(taps - 1) / 2`; minimum and intermediate
    /// phase: the position of the impulse peak).
    pub fn latency_out_frames(&self) -> usize {
        if self.ratio == 1 {
            return 0;
        }
        self.block_latency_out + self.kernel_delay
    }

    /// Kernel length at the output rate (for intermediate phase usually
    /// longer than the design's `taps`).
    pub fn kernel_taps(&self) -> usize {
        self.taps
    }

    /// The engine's stages: `(block, partitions)` per stage, stage 0
    /// first (empty at ratio 1 or without channels).
    pub fn stages(&self) -> Vec<(usize, usize)> {
        let Some(head) = &self.head else {
            return Vec::new();
        };
        std::iter::once((self.block_in, head.parts(0)))
            .chain(self.tails.iter().map(|t| (t.schedule().block, t.parts(0))))
            .collect()
    }

    /// What the engine keeps, in bytes: the filter spectra its channels
    /// share (after [`Self::split_channels`] too), and the buffers of one
    /// channel (delay lines, stage blocks and outputs, FIFOs, the head's
    /// accumulators; FFT plans and scratch not counted).
    pub fn resident_bytes(&self) -> (usize, usize) {
        let Some(head) = &self.head else {
            return (0, 0);
        };
        let shared = head.shared_bytes()
            + self
                .tails
                .iter()
                .map(TailStage::shared_bytes)
                .sum::<usize>();
        let per_channel = self.ch_states.first().map_or(0, |ch| {
            ch.head.bytes()
                + ch.tails
                    .iter()
                    .flatten()
                    .map(TailChannel::bytes)
                    .sum::<usize>()
                + 8 * (ch.in_fifo.capacity() + ch.out_fifo.capacity())
        }) + head.own_bytes()
            + 8 * (self.curr_in.len() + self.block_out_interleaved.len());
        (shared, per_channel)
    }

    /// Scale the output by `gain` (headroom). Exact: the gain is folded into
    /// the kernel spectra, so it costs nothing per sample.
    pub fn scale_output(&mut self, gain: f64) {
        // Unique until the upsampler is split (this runs right after
        // construction), so this never copies.
        if let Some(head) = &mut self.head {
            head.scale(gain);
        }
        for tail in &mut self.tails {
            tail.scale(gain);
        }
    }

    /// `output[c].len()` must be `input[c].len() * ratio`.
    pub fn process(&mut self, input: &[&[f64]], output: &mut [&mut [f64]]) {
        assert_eq!(input.len(), self.channels, "input channel count mismatch");
        assert_eq!(output.len(), self.channels, "output channel count mismatch");
        if self.channels == 0 {
            return;
        }
        let n_in = input[0].len();
        assert!(
            n_in <= self.max_block_in,
            "input frame count {n_in} exceeds max_block_in {}",
            self.max_block_in
        );
        let n_out = n_in * self.ratio;
        for c in 0..self.channels {
            assert_eq!(input[c].len(), n_in, "inconsistent input slice length");
            assert_eq!(
                output[c].len(),
                n_out,
                "output slice length must be input.len() * ratio"
            );
        }
        if n_in == 0 {
            return;
        }

        if self.ratio == 1 {
            for c in 0..self.channels {
                output[c].copy_from_slice(input[c]);
            }
            return;
        }

        let head = self.head.as_mut().expect("head stage exists for ratio > 1");
        let b = self.block_in;

        for c in 0..self.channels {
            let ch = &mut self.ch_states[c];
            ch.in_fifo.push_slice(input[c]);

            while ch.in_fifo.len() >= b {
                ch.in_fifo.pop_slice(&mut self.curr_in);
                head.process_block(
                    0,
                    &mut ch.head,
                    &self.curr_in,
                    &mut self.block_out_interleaved,
                );
                for (stage, tail) in self.tails.iter_mut().zip(ch.tails.iter_mut()) {
                    if let Some(tail) = tail {
                        stage.tick(0, tail, &self.curr_in, &mut self.block_out_interleaved);
                    }
                }
                ch.out_fifo.push_slice(&self.block_out_interleaved);
            }

            ch.out_fifo.pop_slice(output[c]);
        }
    }

    /// One single-channel upsampler per channel, each running its channel
    /// exactly as this one does (bit for bit), from this one's state. The
    /// kernel spectra and FFT tables are shared; each gets its own FFT
    /// scratch. Off the real-time thread (it allocates); `self` is left
    /// without channels.
    pub fn split_channels(&mut self) -> Vec<Upsampler> {
        // A ratio-1 upsampler keeps no channel state.
        let mut states = std::mem::take(&mut self.ch_states).into_iter();
        let n = self.channels;
        self.channels = 0;
        (0..n)
            .map(|_| Upsampler {
                ratio: self.ratio,
                channels: 1,
                max_block_in: self.max_block_in,
                taps: self.taps,
                kernel_delay: self.kernel_delay,
                block_in: self.block_in,
                block_latency_out: self.block_latency_out,
                head: self.head.clone(),
                tails: self.tails.clone(),
                ch_states: states.next().into_iter().collect(),
                curr_in: self.curr_in.clone(),
                block_out_interleaved: self.block_out_interleaved.clone(),
            })
            .collect()
    }

    pub fn reset(&mut self) {
        if self.ratio == 1 {
            return;
        }
        for ch in &mut self.ch_states {
            ch.in_fifo.clear();
            ch.out_fifo.reset_zeros(self.block_latency_out);
            ch.head.reset();
            for tail in ch.tails.iter_mut().flatten() {
                tail.reset();
            }
        }
    }
}

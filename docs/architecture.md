# Audivane DSP: architecture

Linux with PipeWire only. Build and test: [DEV.md](../DEV.md); the wire
protocol: [control-plane.md](control-plane.md); the PipeWire clock driver:
[pipewire-driver.md](pipewire-driver.md).

A desktop app with a background engine that applies DSP to system-wide or
single-app audio. With processing off, its output is bit-perfect, and the app
checks and shows that.

## Goals and scope

| Feature | Requirement |
| --- | --- |
| Input | System-wide (default sink), or only chosen apps (e.g. a music player) |
| EQ | Parametric; imports AutoEQ / Equalizer APO `ParametricEQ.txt` |
| Convolution | Long FIR / room-correction impulse responses |
| Precision | f64 inside the engine, quantized once at the very end |
| Bypass | Bit-perfect output, checked and shown in the UI |
| Sample rate | DAC follows the source rate (44.1k and 48k families) |
| Clock | No drift; the DAC clock paces everything |
| Upsampling | Built in; linear, minimum or blended phase, up to 8M taps |
| A/B | Compare two DSP chains with K-weighted, never-boost level matching; blind tests in the app |
| UI | Desktop app + tray; engine keeps running when the UI is closed |

Out of scope: Windows/macOS, DSD output, a raw 32-bit-integer input path,
GPU filters.

## Decision: the engine owns the DAC and drives the graph

The engine opens the DAC directly through ALSA `hw:` and exposes PipeWire sinks
that it drives, timed by the DAC's buffer position.

Why: **a PipeWire graph runs at one sample rate per clock driver.** An ordinary
filter node would make PipeWire resample a 44.1 kHz player into a 176.4 kHz DAC
*before* our DSP sees it, so our upsampler never gets the original samples.

| Option | Upsampling | Drift | f64 to the last sample | Decision |
| --- | --- | --- | --- | --- |
| Filter node inside PipeWire's graph | No: graph resamples first | None | No: f32 bus to the DAC | Rejected |
| Two clocks (virtual sink + DAC with async resampling) | Yes | Corrected by adaptive async resampling | Yes | Rejected: permanent async resampler in the path |
| **Engine is the driver** | Yes | None: DAC clock paces the graph | Yes, plus our own dither | **Chosen** |

So the graph runs at the source rate; ALSA gets source × N on integer ratios up
to ×64, integer output dithered exactly once, or an unchanged copy in bypass.
Rate changes reopen the device, and PipeWire releases the DAC through
`org.freedesktop.ReserveDevice1`, as JACK does.

Cost: the engine holds the DAC exclusively while it runs, fine in system-wide
mode; `release_device` hands it back to WirePlumber. The pure-Rust `pw_stream`
driver needs no C SPA plugin ([pipewire-driver.md](pipewire-driver.md)).

## Signal flow

Two sinks feed one ALSA device at the DAC clock: **Audivane DSP** (chain in f64,
dither once, integer out) and **Audivane Direct** (exact copy, bypass). The DAC's
buffer position drives each graph cycle: one clock, no drift.

Chain order: varispeed, DC block, pitch, stereo image, EQ, convolution,
upsampler, Harmonics, volume and balance, output limiter, quantizer and dither.
DSP playback always runs the output limiter. Direct bypasses the DSP chain.
A Harmonics path can place the master volume inside the path (see Volume).
Balance and mute still apply at the output.

## Peak protection

The linked limiter (`dsp-core::limiter`) runs after digital volume/balance and
before the shared quantizer, so volume attenuation provides headroom before
limiting; A/B runs one limiter after mixing and level matching, both sides sharing
its config. True-peak detection interpolates only the sidechain, at 8 points per
44.1/48 kHz sample. At unity gain the audio is an exact delayed copy and release
snaps back to unity; attack is a bounded linear hold, release exponential, and the
look-ahead counts in latency. All memory is allocated at construction; processing
and reset never touch the heap.

Auto headroom learns the material's peak requirement in 0.5 dB steps. The
requirement belongs to the output and survives chain rebuilds, preset changes
and A/B switches. A stream stop, device reopen or output rate change clears
it. The cut, capped at 12 dB, acts at the virtual DAC: the Source point in
Harmonics or the end of a plain chain before the limiter. When the digital
volume is ahead of the virtual DAC its attenuation covers the learned cut.
A pot or volume placed later keeps the full cut. Auto A/B shares the learned
need across both sides, with one final limiter after the mix. Direct and
DSP-off playback bypass the limiter and virtual DAC headroom.

## Feature design

All DSP runs in f64 from the sink to the final quantizer. The audio thread never
allocates, locks, logs or does I/O; filters are rebuilt on a worker thread and
swapped in lock-free. An ALSA underrun it recovers from is counted in an atomic
and logged by the driver's control thread.

### PCM quantization and noise shaping

`dither::Quantizer`, after volume and the limiter, converts planar f64 to
interleaved, left-justified i32 at the negotiated word length, with no signal
latency and arbitrary block lengths. Fixed dither and feedback modes keep a KISS
generator, integrator and error-feedback states and a coloured-noise filter per
channel; all memory is allocated at construction, and process and reset never
touch the heap. Dither enters inside the feedback loop, so both dither and
rounding error are shaped; input headroom is in LSBs. A final packing clamp
prevents signed-word wraparound without feeding the saturated value back into the
loops. `tpdf` uses the original generator at full-scale gain, `shaped` a
rate-adaptive filter, `headroom_tpdf` the per-channel KISS source. Explicit fixed
modes enable a quantizer-only path; Direct and the master bypass copy unchanged.

### Input and routing

- Two sinks: **Audivane DSP** (full chain) and **Audivane Direct** (no DSP,
  bypass path).
- System-wide: set `default.audio.sink` in PipeWire metadata. Single app: move
  only the chosen streams, as pavucontrol does.
- MPRIS shows the current track and native rate. Input is f32, exact up to 24-bit.

### DC blocking

- High-pass stage (`crates/dsp-core/src/dc_block.rs`), first in the chain at the
  source rate (after varispeed), before pitch shifting and the stereo image. Off
  by default.
- 2nd-order Butterworth (`Q = 1/sqrt(2)`, prewarped bilinear) in Direct Form I
  `f64`, cutoff 1 to 20 Hz (default 5 Hz), zero latency, per channel.
- Bounded-input peak maximum (L1 norm) is `‖h‖₁ ≈ 2.4345` (+7.73 dB on a
  sign-matched worst case), above any measured peak. No automatic gain
  compensation (the EQ preamp or limiter handles it). Direct and DSP-off skip it.

### Stereo image

- Stereo-only stage (`crates/dsp-core/src/crossfeed.rs`) at the source rate, before
  EQ so headphone-correction EQ stays last before the transducer.
- `bs2b_default`, `bs2b_chu_moy`, `bs2b_jan_meier`, `bs2b_custom` and `linkwitz`
  implement the published bs2b design (cross low-pass, direct high shelf), or
  Linkwitz's mono-flat pair with a 0.3 ms interaural delay; `none` runs the stage
  for its width alone. First-order IIRs, zero latency.
- X2 measured crossfeed loads four speaker-to-ear responses from SOFA or
  HeSuVi/Impulcifer WAV via `crates/brir`. The engine resamples the IRs and
  runs them in a two-input, two-output convolver. A common gain matches the
  A-weighted loudness of centred pink noise. Independent ear trims follow
  the width stage and count toward the measured response's boost cap.
- Width (side gain 0..=2) scales the side after crossfeed, flat or above a
  corner only. It leaves the mid channel unchanged and has no level
  compensation. The conventional crossfeed presets level-match typical stereo
  pink noise with width at its default.

### Harmonic distortion

- The stage (`crates/dsp-core/src/harmonics.rs`) runs after the upsampler, at
  the output rate, before the quantizer, so H2…H9 sit below Nyquist when the
  ratio is high enough. The master volume drives the devices after its
  configured position (`harmonics_volume.rs`). The output is calibrated
  against Harmonics off on small signals and the final limiter controls peaks
  above the output ceiling.
- The stored config (`HarmonicsConfig` in
  `crates/protocol/src/harmonics/wiring.rs`) is a graph of devices joined at
  typed jacks: `source`, `amplifier`, `load_box`, `crossover` and `load`.
  A jack is line or speaker level with an impedance, and each device
  declares the channels it spans. Playback compiles the edges
  (`crates/dsp-core/src/harmonics_wiring.rs`) into one chain from the source to
  one load section with a common channel span. Crossovers and multi-section
  loads are stored but refused for playback.
- Each device is loaded by what it connects to: the next input jack's
  impedance, plus any series resistance on the edge, terminates its output. A
  speaker-level output reaches a line input only through a load box.
- An amplifier has a Circuit model, an Approximation, or both, with one
  active. Circuits (`CircuitModel` in `crates/protocol/src/circuit.rs`) are
  single-ended triode, push-pull triode, push-pull pentode, class A MOSFET
  follower, class AB feedback and tube line stage (including the OTL
  headphone amp). The device's solver rate sets its working clock.
  Auto starts at Standard and can step down on eligible circuits, within
  each circuit's minimum. Approximations are fitted
  parts: Chebyshev curves, transformer or tape flux cores, tape hysteresis,
  and one output network for a power device.
- A Chebyshev layer sets H2…H9 (`levels_db`, relative to the fundamental for a
  full-scale sine at drive 0 dB) with a sign per order, `drive_db` and `amount`,
  plus an optional tilt, supply sag and bias shift.
  `y = x + Σ a_k (T_k(x) − T_k(0))` gives exact levels for a full-scale sine; each
  term is pure distortion with the linear parts on the direct path, so each order
  can take its own filter. A 5 Hz DC blocker filters only the even terms. The
  certified peak bound is reported, never applied as a cut.
- An Approximation's layers (Chebyshev curves, transformer or tape-core flux,
  tape hysteresis) run in a chain, each feeding the next. A layer preset
  (`harmonics_presets.json`) fills one layer; a system preset
  (`harmonics_systems.json`, the same graph format) fills a whole path, and
  every device stays editable ([control-plane.md](control-plane.md#presets)).
- A power device's output network (`crates/dsp-core/src/output_stage.rs`)
  turns its output impedance and transformer or output filter driving a load
  into one linear filter, fitted off the audio thread. The load calibration
  is measured on a worker and ramped at the Harmonics output. The certified
  peak bound is diagnostic.

### Bit-perfect bypass

- Bypass copies samples straight through: no f64 round trip, exact
  f32 → S16/S24/S24_3/S32 conversion.
- The UI shows "Bit-perfect", or "Not bit-perfect" for a volume below 100%, mixing
  streams, a different rate, or DSP on. Volumes use the cubic scale desktop
  sliders use.
- Self-test: play a known signal and hash the bytes handed to ALSA; with S/PDIF
  loopback, hash at the DAC input too.

### Sample rate and clock

- When one stream plays, the graph switches to its rate; the device reopens at
  that rate, at rate × N when upsampling, or at an explicit output rate (`rate`,
  fractional or decimating: "Rational resampling").
- Every upsampler comes from one `FilterDesign`
  (`crates/protocol/src/design.rs`), a catalogue `preset` or a custom `design`,
  built off the audio thread in three steps: `feasibility` (ratio rules and a
  `Plan` from `design::budget`), `prepare` (kernel behind the `design::safety`
  gate) and `build`, behind the `UpsamplerRuntime` trait. A pair a published mask
  offers passes `prepare`; filters are recomputed per rate.
- Mute ramp around each switch, since the DAC needs time to relock. Two streams
  at different rates: one is resampled, and the UI says which.
- Only rates the DAC can play are offered: an open probes its (rate, format) pairs
  (`crates/io-alsa/src/caps.rs`) and publishes the rates it plays directly or
  upsampled. When source × the wanted ratio is not playable a smaller ratio is
  used (down to ×1), never a "nearest" device rate: the graph rate is always the
  device rate over the ratio.
- Direct never runs the chain, so a native rate plays ×1, bit-perfect. At a rate
  the DAC lacks, the bypass resampler keeps the graph at the source rate and
  converts to the native rate PipeWire would have chosen; converted rates join
  each sink's native ones, and only an app at exactly such a rate runs there, so
  nothing is converted twice. With `"pipewire"`, or an unbuildable pair, the graph
  moves to a native rate and PipeWire resamples (not bit-perfect); with no native
  rate, Direct reports an error and the DSP path keeps working.
- The DAC period is the quantum PipeWire runs at the graph rate: one graph cycle
  feeds one period, and extra cycles are spread out with a cushion in the sink
  ring, so the output is never zero-filled.
- Output rates reach 3.072 MHz (`MAX_OUTPUT_RATE`), with `MASK_OUTPUT_RATES` (36
  rates). Everything is sized in time: the ALSA period, RT buffers, limiter
  look-ahead and the post-spectrum ring; a period over half the ring is averaged
  down, and a push that still does not fit drops whole frames and starts a new
  spectrum epoch. Period scratch at the largest ratio is allocated before the
  audio thread starts.
- Dither targets the negotiated format's bit depth.

Which rate wins is decided by `crates/io-pw/src/rate_arbiter.rs`, a pure function
of the running clients, the current rate and the time since the last switch
(unit-tested without PipeWire): Direct always wins, on native rates only; agreeing
DSP-sink clients are followed; disagreeing ones follow `rate.conflict`
(`keep_current` keeps the rate while any client plays at it, then the first to
start wins, `highest` takes the highest, `default_rate` the default); nothing
switches within 2 s of the last switch, and a switch still wanted then is made;
for 1.5 s after a switch (at most 6 s while `Switching`) a pause and resume keeps a
client's start order, so our own fallout never flips the graph. Without these
rules, two apps at 44.1 and 48 kHz flip the graph back and forth forever
(`tests/daemon/engine_rate_conflict.sh`).

### Varispeed

- Plays the source at speed `s` (tempo and pitch together) with an adaptive
  resampler at the graph rate (`crates/dsp-core/src/varispeed.rs`).
- Runs once, in the processor, before every chain: chains get its planar f64
  output at the nominal rate and never see a variable ratio
  (`crates/daemon/src/engine/varispeed.rs`).
- The driver pulls about `s` times more source frames per period and schedules
  cycles by watermark instead of one per quantum; the range is capped to what the
  period and quantum sustain.
- DSP sink with DSP on only: Direct and DSP off stay bit-perfect. Start and stop
  cross-fade over 5 ms; the stage holds 5 ms back so it can fade out when a pull
  comes back empty.
- Configured in `EngineConfig` (off by default) and controlled live without
  rebuilding the chains; `Status.varispeed` reports the applied state
  ([control-plane.md](control-plane.md#varispeed)).

### Multi-device output

- Up to three **followers** play the master's source on other DACs
  (`crates/daemon/src/engine/tee.rs`, `follower.rs`): the processor tees the
  source block before the master's varispeed stage into one lock-free ring per
  follower, and the master never waits on a follower.
- Each follower has its own RT thread (one priority step below), its own varispeed
  stage at `speed · (1 + ε)` with ε from a drift loop against the master's DAC
  position, and its own copy of the master's chain. Chain edits reach every
  follower; A/B stays on the master; followers mute in Direct and with DSP off.
- The master is delayed up to 120 ms so followers have source ahead; a follower
  needing more plays late (`unaligned`) and steps back when it no longer needs it.
  The master's speed is capped at 1.996 while a follower is configured.
- Configured in `EngineConfig.outputs.followers`, controlled with `set_follower`,
  reported in `Status.outputs`
  ([control-plane.md](control-plane.md#multi-device-output)).

### Pitch shift

- Tempo-preserving, phase-coherent multichannel shift in `f64` (Signalsmith
  Stretch, `crates/dsp-core/src/pitch.rs`) at the source rate, before EQ and
  convolution so transducer/room corrections stay at fixed physical frequencies.
  Cents, semitones, or one tuning to another; quality Low, High or Max.
- Omitted (bit-exact bypass) at zero effective shift; reports its input + output
  latency in `latency_out` so A/B stays aligned.

### EQ

- RBJ cookbook biquads in f64; transposed Direct Form II, or Direct Form I for
  low-frequency, high-Q filters. AutoEQ / Equalizer APO import. Layered sections:
  linked (both channels) plus optional left / right.
- Linked tilt (`TiltConfig`): constant dB/oct slope over `[start_hz, end_hz]`,
  flat outside, sharp corners, a configurable 0 dB pivot. Minimum phase: the sharp
  target splits exactly into a smooth softplus ramp plus a cusp at each corner,
  fitted per stream rate at chain build and checked against the sharp target
  (±0.1 dB outside ±1/6 oct of the corners); invalid bands are build errors.
  Start/end pivots anchor DC/Nyquist, Hz/center pivots the curve. An optional
  `tilt_high` section makes a two-section tilt in one cascade. Bands stay within
  20 Hz–20 kHz; status exposes bounds for both A/B chains.
- Bass and treble knobs (`tone`): a low shelf at 140 Hz and a high shelf at
  4.9 kHz, ±6 dB, outside the band lists.
- Automatic preamp from the peak boost, plus a clip and inter-sample-over meter.

### Convolution

- Non-uniform partitioned FFT convolution: small first partitions for low
  latency, larger ones for long IRs; on each rate change the IR is resampled
  offline (its frequency response kept) and swapped in.
- An edit before an unchanged convolution (an EQ band) takes the playing chain
  over in place: the new chain moves in its convolver and later stages with their
  state, replaces it in the next period, and fades the edit in at the
  convolution's input. An IR whose far taps cancel can exceed both settings'
  output during the fade, so the chain bounds that at build (`fade_bound.rs`) and
  picks the shortest fade within 0.125 FS, or warms up instead. A new IR warms up
  for its ring (at most 1 s). See
  [control-plane.md](control-plane.md#chain-wire-shapes-eq--convolution).

### Upsampling

- Kaiser-windowed sinc kernels in f64, linear, minimum or intermediate phase.
  Intermediate blends the two (`phase_mix`) at equal magnitude (a fractional
  all-pass on the root path, a partly folded scaled cepstrum on long kernels); the
  blend is not finite, so it is cut where its tails fall under the minimum-phase
  error contract and checked like that twin. The kernel ends up about 1.45x the
  design length at beta 14, at most 4x.
- A design is manual (`taps`, beta, a cutoff fraction or "stop at Nyquist") or band
  (`passband_end`, `stopband_start`, `attenuation_db`), where the engine picks beta
  and the shortest length from the calibrated transition width. Manual `taps` may
  count output taps or taps per input sample; an absolute `passband_end_hz` is
  converted when built, so its kernel shortens as the rate rises.
- Window: Kaiser (default: narrowest transition for a length and stopband) or
  Gaussian, the ideal low-pass convolved with a Gaussian (erf transition about 2x
  wider, no sidelobes, analytic transition, so band designs compute its length).
  Tukey (`taper`, default 0.25) sits at no floor, so it has no calibrated length
  formula and stays in fraction mode with linear phase. The preset paths' Custom
  builder also takes the DPSS (Slepian) window, built in O(N) using Dekker's
  method to locate its eigenvalue.
- Optimal designs (`optimal`): equiripple (Parks-McClellan) or least squares over a
  band, no window, on the fir paths, with every phase. Equiripple is capped at
  4 095 grid taps and a 150 dB budget, and its flat stopband adds up in every
  polyphase branch, so it needs the depth that keeps branch DC gains within the
  safety gate (about 76 dB at x8). Least squares uses conjugate gradients with FFT
  products, up to 65 535 taps.
- `craven_apod`: Craven's apodizing filter (JAES 52(3), 2004), fully down by the
  source Nyquist so the recording's brick-wall ringing is replaced by a gentle
  transition from 20 kHz at every rate, minimum phase: a Kaiser band design at
  150 dB with the reflected phase.
- "Keep the input samples" (`preserve_samples`): a linear-phase design at cutoff
  1.0 made into an exact Nyquist filter, 1 at the centre and 0 at every
  `ratio`-th tap.
- FFT-based (zero-stuff, then FFT-convolve), because direct polyphase with 100k
  taps at 16× would cost about 9 GMAC/s. `resample::Upsampler` convolves the
  `ratio` branches with non-uniform partitions on `dsp_core::nupc`: stage 0
  uniform at the input block, later taps in stages of 4x larger blocks, each with
  one forward transform and one delay line shared by every branch, time-sliced so
  the heaviest callback stays near the mean. `nupc::polyphase_plan` merges a stage
  into the one before while that is cheaper; about 20 base blocks per branch keeps
  one stage, bit for bit. 8M taps x16 at 44.1 kHz on 512-frame blocks costs about
  6 % of a core per channel instead of 110 %.
- Kernels reach 8M taps (`design::budget::MAX_KERNEL_TAPS`), built within at most a
  quarter of the total RAM; latency grows with length, which is why minimum phase
  is offered.

### Rational resampling

Any output rate: 44.1 → 48 kHz, 44.1 → 192 kHz, or decimation (96 → 48 kHz) for a
DAC that plays fewer rates than the sources use.

- The ratio is `out / in = L/M`, reduced (`RateRatio`,
  `crates/protocol/src/ratio.rs`). Integer upsampling keeps the FFT engine;
  everything else runs on `crates/dsp-core/src/rational.rs`, direct polyphase:
  output `m` is one dot product of branch `(m M) mod L` (T taps) with the newest T
  input frames ending at `floor(m M / L)`. AVX2+FMA dot products are picked at run
  time; 44.1 → 48 kHz with 511 taps per branch, stereo, runs at a real-time factor
  of 0.006.
- A block of `n` input frames yields `ceil((pos + n) L / M) - ceil(pos L / M)`
  output frames, depending only on `pos` (mod M). Every stage, chain and driver
  counts that way (`RateRatio::frames_out`), buffers are sized from the per-call
  maximum, and every chain the processor runs sits on the same grid, a chain
  moved onto it (`reset_to(pos)`) when installed mid-stream.
- The RT driver plans each period from the input position: the fewest input frames
  that fill it, carrying fewer than `ceil(L / M)` into the next. A prime with no
  source data writes silence and credits the planner like audio; the rest waits in
  a preallocated carry ahead of every later write, so the output is never
  zero-filled.
- Latency is the exact sum of the stages' delays in output frames, rounded once
  (halves up).
- Cost is `output rate × taps per branch` per channel, capped at 800 M
  multiply-adds per second per channel over every rational pipeline that can run
  at once (A/B doubles that), and kernels at 8 MiB each (past the caches the
  runtime is memory-bound). Over either limit validation rejects a fixed `rate`,
  the ratio ladders skip it, and the chain build refuses it.
- Presets follow their rate rules; manual designs put their band edge at the lower
  Nyquist (decimation scales the cutoff by out/in and lengthens the kernel).
- `max_rate_any` stays in the source's family and crosses only when none above ×1
  plays or the other family's best rate is at least twice as high; `rate` fixes one
  rate. The ratio ladders offer only pairs every configured chain can build, from a
  mask computed over every probed rate, so a device's list never picks an
  unbuildable ratio; a mask change reopens when the running pair stops building. A
  chain that still fails at a fractional ratio gets a safe upsampler on both A/B
  sides (256 taps per sample at the lower rate, flat to about 0.93 of the lower
  Nyquist) with EQ, convolution and A/B intact; the last resort is chain A's
  upsampler and limiter plus the stages that build, and status says what was
  dropped.

### Playback modes and reopens

The DAC plays Audivane Direct while a running client feeds it, otherwise the DSP
sink while its node streams. A paused client still linked to Direct counts for
nothing, so it never keeps a client on the DSP sink silent.

| Mode | When | Chain |
|---|---|---|
| Bypass ×1 | Direct, or DSP off, the DAC plays the graph rate | none: the samples unchanged (volume aside) |
| Resample-only L/M | Direct, or DSP off, `bypass_resampler: "engine"`, the graph rate not native, the pair builds | the bypass resampler's chain (`ActiveChain::Resample`): the recommended upsampler design alone, digital volume, dither |
| Full L/M | the DSP sink with DSP on, at any ratio (×1, integer or rational) | the configured chain |

`PlayMode` follows from the sink, DSP on/off and the device ratio. Direct and DSP
off open `[O/G, ×1]` and never run away from ×1 (repeating samples is not
resampling): away from ×1 they play only the resample-only chain, which the DSP
sink never plays.

- The daemon builds the chain for the negotiated input rate and ratio, also for an
  edit waiting on a reopen or RT-queue room; while Direct plays, the warm chain is
  the DSP sink's. The processor plays a chain only if it was built for the device's
  input rate and ratio: anything else, and bypass away from ×1 without the
  resample-only chain, is silence. A DSP toggle crossfades to the incoming chain,
  or fades through silence when delays differ; at ×1 Direct and DSP off never wait
  for a chain.
- Chains are designed on the design thread, off the builder lock; a design answers
  only the negotiation that asked, never one from an older epoch, and a failed or
  superseded design ends the outgoing hold (silence until the reopen).
- A sink switch or an edit reopens when a fresh open would land on another ratio
  (`decide_rt_reopen`), never into the same result; a sink with no chain for the
  running ratio reopens to build one.

The device ratio is where a fresh open lands (`DesiredDspConfig::open_landing`):
the first ladder entry the device plays that the last open did not see refused.
Only a confirmed capability rejection is *refused* (`EINVAL`, or a rate the device
rounds away); busy, hot-plug, I/O and timeouts are *transient*, skipped until an
edit changes what steers negotiation or reopens anyway. Both are dropped with a new
playback session, to which an open's findings belong.

The graph rate is the policy's (`plan_graph_rate`): Direct and DSP off need a
native rate, the DSP sink any rate it plays at some ratio.

1. **Playing.** Open at the graph rate, RT thread writing. A graph-rate change, a
   sink switch or a landing edit moves to **Reopening** after a short fade that
   carries only what the chain holds for the old open: new-rate input is discarded.
2. **Reopening.** **Playing** at the landing when the rate plays for the sink; when
   it does not and a native rate exists, control moves the graph there and opens
   (**Playing**); otherwise, or when a move is not followed within 3 s of its first
   attempt, **Failed**, which the landing brings back.
3. **Failed.** The engine reports the error and writes nothing; status never says
   "Playing" while silent. Retried on a graph-rate or route change. The DSP path
   keeps working.
4. **Waiting for the device.** Unplugged, gone at a reopen or start-up, or seen
   missing by the `/proc/asound` watch. The output is closed and the reservation
   released; the RT thread drives the graph on its own clock
   (`advance_and_trigger`, paced by a timed `ppoll`) and drains the sink rings, so
   streams progress into silence. The control thread reopens once the device
   appears, faded in; failures are retried after 1 s,
   doubling to 30 s, and an explicit release ends the wait. It may pause the
   players that go through Audivane over MPRIS (`device_lost`).

### Channel workers

With `channel_workers` on (default), per-channel stages run on one thread per
channel (`dsp_core::workers`). The split is the stereo image: DC block, pitch and
the stereo image run whole on the audio thread; each channel's EQ → convolution
→ upsampler → eligible Harmonics stages then run as single-channel copies
(spectra shared read-only, state per thread), channel 1 on a worker; the coupling
stages (A/B, meter, volume and balance, the limiter gain, quantizer and dither)
run on the audio thread. Each copy matches the whole stage, so the output is bit
for bit the single-threaded one. A convolution matrix (`dsp_core::matrix`) puts
EQ and the matrix back on the audio thread, with the lanes starting at the
upsampler. Shared-rail Harmonics runs on the audio thread after the workers
return both channels. Virtual DAC headroom acts at the Harmonics Source
point, or before the output limiter when the chain has no Harmonics path.

- Handoff: lanes go to the worker's slot (an `Arc` clone and one futex wake); the
  audio thread waits with a 20 µs spin then a futex timeout. No locks, no
  allocation, a worker takes lanes only after its rtkit start, and a lane is freed
  where its chain is dropped, never on a worker.
- Deadline: two block durations (at least 2 ms). Up to one block late the stream
  underruns as an overloaded chain would; past it the chain plays digital silence
  with its grid advancing until the lane returns, then resets and plays on. A busy
  worker gets no lane and the audio thread runs it. A panic poisons the chain into
  silence until rebuilt, and ramps keep moving through silent blocks.
- Priority: one worker per channel after the first (one for stereo, none on a
  single core), at the audio thread's priority via rtkit, registered as its
  helper so `SIGXCPU` can demote it, demoted and promoted with the audio thread.
  `bench_channel_workers` checks both outputs are identical.

### Stage overlap

The main stereo DSP chain can use two dedicated upsampling workers while
the audio thread and the existing right-channel worker render independent
Harmonics channels. Shared-rail Harmonics renders both channels on the
audio thread while the upsampling workers run.
`stage_overlap_frames` sets both the maximum input chunk and the fixed
interstage delay, capped at the chain's build block size. The engine
splits larger callbacks and uses the same
output frame counts and rational phase as the ordinary path. The delay is
the maximum output frames a chunk can produce, rounded up on that rate
grid. For example, 256 frames at 48 kHz adds 5.33 ms at 4× or 16×. The
setting is off by default. It requires channel workers, four available CPU
threads, split stereo upsampling and an active Harmonics stage in the main
chain. Direct, DSP off, A/B, and followers use their ordinary paths.

Each callback takes the next output frames from two preallocated channel
rings before saving the newly upsampled frames in their place. Harmonics
renders those samples in order. The knob takes the callback's master
volume when those samples play. The live Harmonics input and output use
the delayed stream and retain the stage's own input alignment. A missed
worker deadline silences both channels and breaks the live analysis
span. When all jobs are back, the chain resets and primes the rings
again. Compatible upstream edits transfer the rings and Harmonics state
together. Other edits between DSP chains involving overlap use a serial
fade. At its silent boundary, unchanged pitch, room convolution and
upsampler state move to the incoming chain. Compatible Harmonics supply
state moves when overlap is enabled, disabled, or resized. An equal-delay
queue also transfers when the upsampler is unchanged. Fresh processing
and unprimed queue frames determine the warm-up before the fade in.

The original callback deadline bounds all waits, including the added
workers' waits. Auto's stage counters measure each branch independently
with its dispatch and exposed waits. The branches can share wall time.
Use the full callback wall time to assess playback headroom.

### Overload

A chain that costs more than real time must never take the engine down. rtkit
grants real-time scheduling only with `RLIMIT_RTTIME` (hard limit 200 ms); the
kernel sends `SIGXCPU` at the soft limit and `SIGKILL`s at the hard one. An
overloaded audio thread never sleeps, so with soft = hard it would be killed
200 ms in and restarted into the same failure.

- Prevention (`io_alsa::RunGuard`): after 50 ms without a voluntary context
  switch, and only while real-time, the thread sleeps 100 µs, resetting the count,
  so it stays real-time and keeps playing (with underruns) for 0.2 % less work.
- Backstop (`io_alsa::rt`): the soft limit is half the hard one, with a `SIGXCPU`
  handler that demotes the thread it runs on, the audio thread by id and every
  registered helper (the channel workers). Masks are left alone: blocking `SIGXCPU`
  elsewhere would route a PipeWire data thread's signal to us and it would reach
  the kill. The control thread restores the soft limit and promotes the thread
  again via rtkit after 2 s under 80 % load with no xrun.
- PipeWire contexts (`io_pw::rt_context`): the RT module (default from 1.4.0 on)
  sets `RLIMIT_RTTIME` through rtkit to soft = hard, and every context names a
  one-section override with `rt.time.soft = <hard/2>` and the hard limit, so the
  data threads stay real-time.
- Fallback (`daemon::control::overload`): a second at or above real time, underruns
  in 10 % of periods, or a latched demotion triggers staged steps, committed only
  where the device can play them: varispeed's steps (budget halved, speed at 1×,
  stage retired), A/B off (chain A kept), the last upsampler, upsampler off,
  bypass (through the resample-only chain), then the bypass resampler's design.
  Nothing is judged until the step's chain runs or ten seconds pass; a step's
  `Error` fails it only after the device answered a probe, and ten seconds in
  `Switching` with a client streaming fails it. A failed attempt or lost landing
  moves to the next step that plays (each once per device and policy), retried
  while the engine refuses. The startup config is judged like an edit, a demotion
  counts only against the generation that ran, and the saved config is never
  touched.
- Admission (`daemon::control::cpu_budget`): a new upsampler is estimated where the
  driver would land it, and refused above 90 % of a core (`RT_BUDGET`,
  `status.limits.cpu_share`).

### Known limitations

Rare timing cases the driver does not handle yet: an underrun during the carry's
room check can lose the carried frames to the prepared device; and a missing
clock read counts as a landing, so an unstable clock can restart the 3 s give-up
of a pinned graph more than once.

A DSP rebuild that cannot warm up in parallel can briefly go silent
while the incoming chain warms after the outgoing chain fades out.

### Volume

- Master volume in software, always: `f64` before the quantizer, on DSP,
  Direct and bypass, ramped over 10 ms, with a hard ceiling. Without
  Harmonics it sits at the end of the chain; with a playing Harmonics path it
  sits where the path's `volume_position` puts it (its Source point by
  default, a passive pot, a device's own pot or after the path). Turning up
  drives the devices after the knob harder.
- The engine never writes a DAC's hardware mixer or playback switch: the
  DAC stays at whatever level the system left it. It only reads the master
  DAC's switch at each open, so status can say when it is off. Direct is
  bit-perfect at unity volume.
- An amp's gain switch (`amp_gain`: 0, +3, +6 dB) adds gain in the
  amplifier path, after the Source's clip. More gain makes the amp louder
  at the same knob position and moves its clip point down.
- Amp protection is off or a limiter before the amp at its clip point; it
  never touches the master volume. The volume slider marks where the
  playing amp clips (measured in the background), informational only. One
  volume value for every part of the engine (headroom, A/B, Harmonics
  Live, followers).
- The desktop's volume for *Audivane DSP* can drive the engine volume
  (`sink_volume: follow`): PipeWire passes samples at unity and the engine applies
  the level once; *Audivane Direct* shows 100 %.
- A guard reverts (`lock`) or caps (`limit`) volume rises
  ([control-plane.md](control-plane.md#volume-balance-and-mute)).

### Dither

- Applied exactly once, at the final quantization to the DAC's integer format:
  TPDF by default, noise shaping optional.
- In bypass it runs only where the engine applies digital volume; at unity the
  path is bit-exact and no dither is added.

### A/B level matching

- Both chains run in parallel all the time, so switching is a ~10 ms crossfade
  with no gap (a 5 ms fade out then in when their delays differ).
- Level matching is static per comparison, never a moving AGC (which would pump),
  and never boosts: for B's offset `o`, A plays at `min(0, −o)` dB and B at that
  plus `o`. The level gain acts at a Harmonics volume point when the knob
  sits inside the path. Auto headroom shares the output's learned cut
  across both sides. Fixed headroom applies a chosen cut to both.
- Default (analytic): integrate |H_A(f)|² and |H_B(f)|² over a 20 Hz–20 kHz pink
  reference, K-weighted (BS.1770, as LUFS), over the DC block, EQ, stereo image at
  correlation 0.5, the IRs' magnitude and the upsamplers' when their designs
  differ; it matches LUFS there to about 0.01 dB.
- Measured matching (`ab_measure`) meters both paths on the current track
  and locks an offset when the measurement is ready. A run with output
  limiting cannot lock ([control-plane.md](control-plane.md#ab-self-test-and-device-release)).

## Stack and libraries

The engine is Rust and runs as a `systemd --user` service. The UI is Tauri 2 +
React/TypeScript.

| Area | Choice | Notes |
| --- | --- | --- |
| PipeWire | `pipewire` (pipewire-rs) | Driver node, sinks, metadata, routing |
| ALSA direct | `alsa` (alsa-rs) | hw params, buffer position for the clock |
| FFT | `rustfft` + `realfft` | f64, MIT/Apache; FFTW avoided (GPL) |
| Real-time safety | `rtrb` | Lock-free rings; filter chains are rebuilt off the RT thread and swapped in |
| D-Bus | `zbus` | `ReserveDevice1`, rtkit (RT priority), MPRIS |
| File I/O | `hound` | Impulse responses, test WAVs |
| IPC | Newline-delimited JSON over a Unix socket | See [control-plane.md](control-plane.md) |
| UI | Tauri 2 + React/TypeScript | Canvas meters and plots; tray via StatusNotifierItem |
| Packaging | `.deb`, `.rpm`, Arch package, AppImage + systemd user unit | Flatpak is a poor fit for direct ALSA access and a user service |

**Licensing (AGPL-3.0-only):** PipeWire libraries are MIT; alsa-lib is LGPL,
fine to link dynamically.

## Repository layout

One Cargo workspace (`dsp-core` has no I/O, so all DSP can be tested offline
against scipy/numpy reference output); see [DEV.md](../DEV.md) for the crate
table, build profiles and test suite.

## Measured automatic filter length

`dsp-core::design::auto` runs during chain construction, before audio processing.
An automatic-length design (`length: { rule: "auto", budget }` in `FilterDesign`,
including the `"recommended"` preset) searches centred windowed-sinc lengths from
the window-formula estimate, bracketing and bisecting, and measures the final
phase-converted response. Configs past the length limits are rejected in
validation. Results are cached per process, keyed by everything but the sample
rate, so builds at the same ratio do not repeat a search. The runtime still
receives an ordinary prebuilt FIR and reports its latency; output-dependent
budgets resolve before construction and before caching response measurements.

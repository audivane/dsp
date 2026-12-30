# Audivane DSP architecture

Audivane DSP is a background audio processing engine with a desktop UI, built
for PipeWire on Linux and the Audivane virtual audio driver on Windows.
See the [build instructions](../DEV.md), [IPC protocol](control-plane.md)
and [PipeWire driver notes](pipewire-driver.md).

The engine applies 64-bit float DSP to system-wide or per-app audio. With
processing bypassed at unity volume and a matching rate and format, the
app reports whether the conditions for bit-perfect playback hold.

## Goals and scope

| Area | Design target |
| --- | --- |
| Input | System-wide default sink or selected applications |
| EQ | Parametric EQ with AutoEQ and Equalizer APO `ParametricEQ.txt` import |
| Convolution | Long FIR and room-correction impulse responses, plus FIR matrices |
| Precision | 64-bit float throughout the chain, quantized once at output |
| Bypass | Bit-perfect output at unity volume, checked and reported in the UI |
| Sample rate | DAC follows the source rate across 44.1 kHz and 48 kHz families |
| Clock | Single clock domain paced by the DAC with no clock drift |
| Upsampling | Built-in linear, minimum or intermediate phase filters up to 8 Mi taps |
| A/B | Parallel dual-chain comparison with never-boost K-weighted level matching and blind tests |
| UI | Desktop app and system tray; engine continues running when the window closes |

macOS support, DSD output, raw 32-bit integer input paths and GPU filtering are
out of scope.

## Platforms

Linux is the released platform. On Windows 11 (x64), the virtual audio driver
exposes stereo DSP and Direct endpoints to Windows applications, and the
daemon opens the physical DAC in WASAPI exclusive mode. The Windows
[build and installer notes](../packaging/windows/README.md) cover local setup.

| Component | Linux | Windows |
| --- | --- | --- |
| Local IPC | `AF_UNIX` socket | `AF_UNIX` socket (Windows 10 1803+), identical protocol |
| Paths | XDG config, state and runtime directories | `%APPDATA%\Audivane\DSP`, `%LOCALAPPDATA%\Audivane\DSP` |
| Daemon lifecycle | `SIGTERM`/`SIGINT`, `exec` restart, systemd user unit | Console control handler, end-of-session window, per-user scheduled task running `audivane-dsp-supervisor` (`avdsp service`) |
| Channel worker wait | futex | `WaitOnAddress` |
| Output driver | `io-pw` (PipeWire sinks) and `io-alsa` (ALSA `hw:` DAC) | `io-win` loop paced by `io-wasapi` (WASAPI exclusive event mode) |
| Inputs | PipeWire sinks (DSP and Direct) | ACX virtual audio endpoints behind `io-win`’s `EndpointBackend` |
| Followers | ALSA devices | Not yet supported (unparked followers remain lost) |
| Device discovery | `/proc/asound`, USB serial and port via sysfs | Active WASAPI render endpoints addressed by endpoint ID |
| Real-time scheduling | `rtkit`, `SIGXCPU` backstop, `RunGuard` | MMCSS "Pro Audio" for audio thread and workers, 1 ms timer while open (no backstop; MMCSS reserves system share) |
| Measurement carrier | Silent PipeWire stream into DSP sink | Hold keeping the DSP endpoint active |
| Routing, streams, now playing | PipeWire graph watcher, MPRIS | Windows audio session watcher and system media transport controls |
| Desktop integration | StatusNotifierItem tray, GlobalShortcuts portal, Plasma OSD, systemd, XDG autostart | Tauri notification-area tray, `RegisterHotKey`, app OSD, scheduled task, Run key |

`crates/platform` holds per-OS paths, local IPC transport and the Windows
`service` layer (scheduled task, supervisor restart policy and engine log)
shared by the daemon, `avdsp` and the app. The engine reaches its
driver through `io-core`'s `DriverHandle` trait (`engine/platform.rs` selects
`PlatformDriver`, with `UnsupportedDriver` as fallback). Off Linux, `io-alsa`
and `io-pw` compile as empty crates. Remaining per-OS daemon modules live under
`crates/daemon/src/platform`. Windows measurement holds are implemented in
`crates/daemon/src/control/measure/carrier/windows.rs`. The Windows session
backend and watcher live under `control/sessions/`.

### Windows driver loop (`io-win`)

A single audio thread wakes on the DAC's WASAPI buffer event. On each wakeup it
reads the DAC clock, performs one exchange with the endpoints (requested frames
and active endpoint), processes frames for the active endpoint, writes one
period and publishes its read position. The production backend exchanges
with the virtual driver once per period through the kernel control device.
The inactive endpoint drains at its own rate so its clients do not stall.
`AUDIVANE_SOFT_ENDPOINTS=1` selects the in-process backend for tests.

Because WASAPI streams belong to the thread that opened them, the audio thread
opens and closes the DAC itself while idle. A control thread makes policy
decisions (rate policy, ratio ladder, bypass design and engine negotiation) and
sends open, close and resume commands over a lock-free ring. Both output
drivers use the bounded event stash in `io-core` when the real-time event
queue fills.

Playback starts on the first incoming frames and flushes the chain tail with a
short fade before draining and stopping when the endpoint goes silent. Reopens
during playback (rate change, config change or sink switch) fade out only the
outgoing stream while other streams wait without dropping frames. Per-stream
sequence numbers ensure fade-ins apply only when resuming after a reopen, so a
freshly starting Direct stream plays untouched from frame 0. Without an open
DAC, the loop paces endpoints on its own clock and reopens when the DAC
returns. Because Windows has no graph-rate move, unplayable rates are reported
rather than played.

## Engine clock ownership

The engine opens the DAC directly over ALSA `hw:` and registers PipeWire sinks
that it drives from the DAC's buffer position.

A PipeWire graph runs at one sample rate per clock driver. An ordinary filter
node would cause PipeWire to resample a 44.1 kHz stream to a 176.4 kHz DAC
before Audivane DSP receives it.

| Approach | Native-rate upsampling | Clock drift | End-to-end f64 | Decision |
| --- | --- | --- | --- | --- |
| PipeWire filter node | No (graph resamples first) | None | No (f32 bus to DAC) | Rejected |
| Virtual sink + separate DAC clock | Yes | Requires adaptive async resampling | Yes | Rejected |
| **Engine as graph driver** | Yes | None (DAC paces graph) | Yes, single final dither | **Chosen** |

With the engine as driver, PipeWire runs at the source rate while ALSA receives
the upsampled integer or rational output, dithered once, or an unmodified copy
in bypass. Rate changes reopen the DAC, and PipeWire releases the card over
`org.freedesktop.ReserveDevice1`. The pure-Rust `pw_stream` driver needs no C
SPA plugin ([pipewire-driver.md](pipewire-driver.md)). The trade-off is
exclusive DAC ownership while running; `release_device` returns the card to
WirePlumber.

## Signal flow

Two sinks feed one hardware output on the DAC clock. **Audivane DSP** runs
the 64-bit float chain with one final quantization. **Audivane Direct** can
copy samples unchanged at unity volume and a matching rate and format.

Chain order:

1. Stems (optional remix of the separated source)
2. Varispeed
3. Codec (optional Opus round trip)
4. Pitch shift and then virtual speaker
5. Stereo image
6. Parametric EQ (bands, tone and tilt)
7. Convolution
8. Upsampler
9. Harmonics
10. Master volume and balance
11. Output limiter
12. Quantizer and dither

The optional output limiter adds no delay when off. Direct bypasses the entire DSP
chain. When a Harmonics path places the master volume inside the path, volume
acts at that position while balance and mute stay at the output.

## DSP stages and runtime guarantees

All DSP executes in 64-bit float (`f64`) from the input sink to final
quantization. Every stage allocates all working memory at construction; the
audio thread never allocates, takes locks, logs or performs non-driver I/O.
Chains rebuild off the audio thread. The daemon's
[`builder/publish.rs`](../crates/daemon/src/engine/builder/publish.rs) owns
swap publication. Core DSP separates pipeline assembly and A/B construction
from rendering in [`chain/`](../crates/dsp-core/src/chain). Recovered ALSA
underruns increment an atomic counter logged by the control thread.

### Input and routing

- **Audivane DSP** runs the configured chain; **Audivane Direct** takes the
  bypass path.
- System-wide routing sets `default.audio.sink` in PipeWire metadata; per-app
  routing moves individual client streams.
- MPRIS reports track metadata and native rate. PipeWire input is `f32`, which
  represents signed 24-bit integer audio without precision loss.

### Stems

- One shared stage on the DSP sink's stereo source, ahead of the follower
  tee, alignment and varispeed: the source delayed by `D` plus each stem's
  change (`g_k · EQ_k(s_k) − s_k`), so a neutral mix is the delayed source
  bit for bit (`crates/dsp-core/src/stems.rs`, `crates/stems/src/rt.rs`,
  `crates/daemon/src/engine/stems.rs`).
- Separation runs off the audio thread (`crates/stems`): worker threads
  resample to 44.1 kHz, run the bundled or imported ONNX graphs with tract
  (pure Rust; graphs are checked against an operator allowlist before
  loading) and
  return stems tagged with source index and epoch through lock-free rings.
  Late stems fade to the delayed source; the audio thread never waits.
- `D` counts in the reported latency and the clock delay. Configured in
  `EngineConfig.stems`, controlled live with `set_stems`; see
  [control-plane/stems.md](control-plane/stems.md#stems).

### Varispeed

- Scales speed and pitch together by `s` via an adaptive resampler at the graph
  rate (`crates/dsp-core/src/time/varispeed.rs`), executing once before all chains
  so downstream stages see a nominal fixed rate
  (`crates/daemon/src/engine/varispeed.rs`).
- On Linux, the driver pulls roughly `s` times as many frames per period and
  schedules graph cycles by watermark, bounded to what the period and quantum
  sustain. On Windows, each period exchange tops a carry buffer counted in the
  position's in-flight frames, fading out on mid-pull stream end (counted as
  drain, not underfeed) and holding a new stream until the carry finishes.
- Active only on the DSP sink with DSP enabled. Start and stop crossfade over
  5 ms using a 5 ms internal hold.
- Configured in `EngineConfig` (off by default), controlled live without chain
  rebuilds and reported in `Status.varispeed`; see
  [control-plane.md](control-plane.md#varispeed).

### Pitch shift

- Tempo-preserving, phase-coherent multichannel pitch shift in `f64` using
  the Rust port of Signalsmith Stretch (`crates/dsp-core/src/time/pitch.rs`)
  at the source rate,
  before EQ and convolution so transducer and room corrections stay at fixed
  physical frequencies.
- Configured in cents, semitones or tuning-frequency ratio at Low, High or Max
  quality. Omitted (bit-exact bypass) at zero shift; reports total input and
  output latency in `latency_out` so A/B stays time-aligned.

### Stereo image

- Stereo stage (`crates/dsp-core/src/stereo/crossfeed.rs`) at the source rate before
  EQ so headphone-correction EQ remains closest to the transducer.
- Built-in crossfeed modes (`bs2b_default`, `bs2b_chu_moy`, `bs2b_jan_meier`,
  `bs2b_custom`, `linkwitz`) use zero-latency first-order IIRs (plus a 0.3 ms
  interaural delay for Linkwitz), level-matched on typical stereo pink noise at
  default width. `none` runs width alone.
- Measured binaural crossfeed loads four speaker-to-ear IRs from SOFA or
  HeSuVi/Impulcifer WAV via `crates/brir`, resampled into a 2-in, 2-out
  convolver with common gain matching the A-weighted loudness of centred pink
  noise. Independent ear trims follow width and count toward the boost cap.
- Width (side gain `0..=2`) scales the side signal either full-band or above a
  bass corner without changing mid or applying level compensation.

### EQ

- RBJ cookbook biquads in `f64` (transposed Direct Form II, switching to Direct
  Form I for low-frequency, high-Q filters) with AutoEQ and Equalizer APO
  import and layered L+R, L and R sections.
- Linked tilt (`TiltConfig`) applies a constant dB/oct slope over
  `[start_hz, end_hz]` within 20 Hz to 20 kHz, flat outside, with configurable
  0 dB pivot and optional `tilt_high` second section. Minimum-phase realization
  splits the target into a smooth softplus ramp plus corner cusps fitted per
  stream rate (within ±0.1 dB outside ±1/6 oct of the corners).
- Tone controls (`tone`) add a 140 Hz low shelf and 4.9 kHz high shelf (±6 dB)
  outside the band lists.
- Automatic preamp computes attenuation from peak boost alongside clip and
  inter-sample-over metering.

### Convolution

- Convolution uses non-uniform partitioned FFTs with small early partitions for
  low latency and larger partitions for long tails. IRs resample offline on rate
  changes while preserving frequency response and gain.
- Edits upstream of an unchanged convolution (such as EQ) take over in place
  (`convolution/fade_bound.rs`): the incoming chain adopts the playing convolver and later
  stages and fades at the convolution input using the shortest fade keeping
  transients within 0.125 FS, falling back to parallel warm-up if no fade up to
  500 ms stays within bound. New IRs warm up for their ring length (at most
  1 s); see
  [chain wire shapes](control-plane/chain.md#chain-wire-shapes-eq--convolution) for
  chain wire shapes.

### Upsampling

- Every upsampler derives from `FilterDesign` (`crates/protocol/src/design.rs`),
  either a catalogue `preset` or a custom `design`, built off the audio thread
  in three stages: `feasibility` (ratio rules and a `Plan` from
  `upsampling::design::budget`), `prepare` (kernel construction behind
  `upsampling::design::safety`),
  and `build` behind `UpsamplerRuntime`.
- Supported designs include Kaiser (default), Gaussian (analytic erf transition
  about 2x wider with no sidelobes), Tukey (`taper`, default 0.25, linear phase,
  fraction cutoff), DPSS/Slepian (`O(N)` via Dekker's method), `optimal`
  designs (Parks-McClellan equiripple up to 4,095 grid taps and a 150 dB budget,
  requiring enough stopband depth to keep polyphase branch DC gains within the
  safety gate, about 76 dB at ×8; conjugate-gradient FFT least squares up to
  65,535 taps), cascades, short interpolators, block FFT, NOS and `craven_apod`
  (Craven's apodizing filter, JAES 52(3), 2004: minimum-phase Kaiser band
  design at 150 dB).
- Linear, minimum or intermediate phase (`phase_mix` blends linear and minimum
  at matched magnitude, truncated under the minimum-phase error contract; about
  1.45× design length at β 14, capped at 4×).
- Length rules support manual `taps` (output taps or taps per input sample),
  constant time, band specifications (`passband_end`, `stopband_start`,
  `attenuation_db`), absolute `passband_end_hz`, and automatic length
  (`length: { rule: "auto", budget }` in `FilterDesign`, including the
  `"recommended"` preset), where `upsampling::design::auto` brackets and bisects
  centred windowed-sinc lengths against the final phase-converted response and
  caches results per process across rates. `preserve_samples` turns a
  linear-phase design at cutoff 1.0 into an exact Nyquist filter (1 at centre,
  0 at every `ratio`-th tap).
- Direct polyphase with 100k taps at 16× would cost about 9 GMAC/s, so long
  integer upsamplers use `upsampling::resample::Upsampler` with non-uniform partitioned
  polyphase FFT convolution (`dsp_core::convolution::nupc`): stage 0 at the input block size,
  subsequent stages 4× larger, sharing one forward FFT and delay line across
  all `ratio` branches and time-slicing heavy stages. `nupc::polyphase_plan`
  merges stages when cheaper (about 20 base blocks per branch stays
  single-stage). On 512-frame blocks, 8M taps ×16 at 44.1 kHz costs about 6 %
  of a core per channel instead of 110 %. Kernels reach 8 Mi taps
  (`upsampling::design::budget::MAX_KERNEL_TAPS`) within a quarter of system RAM.

### Rational resampling

Supports arbitrary output rates (fractional ratios such as 44.1 to 48 kHz or
44.1 to 192 kHz, or decimation such as 96 to 48 kHz) up to 3.072 MHz
(`MAX_OUTPUT_RATE`, 36 listed rates in `MASK_OUTPUT_RATES`).

- The external ratio `out / in = L/M` is reduced (`RateRatio` in
  `crates/protocol/src/ratio.rs`). Integer ratios use the FFT engine;
  fractional ratios choose between direct polyphase (evaluating branch
  `(m M) mod L` against input ending at `floor(m M / L)` for output frame `m`)
  and a staged FFT primary (rungs ×4, ×8, ×16, ×32, ×64 up to 3.072 MHz)
  followed by a short Kaiser-sinc rational bridge (β 26 at half the primary
  grid rate, passband through twice source Nyquist, primary anti-alias
  referenced to the lower of source and DAC Nyquists, bridge phase seeded from
  `(pos * rung) mod M_bridge`). The selector prices direct and viable FFT rungs
  at the block size, breaking ties in favour of direct to avoid FFT block
  delay. A/B chains and followers select routes independently for their own
  device and format.
- A block of `n` input frames produces
  `ceil((pos + n) L / M) - ceil(pos L / M)` output frames
  (`RateRatio::frames_out`), depending only on `pos` (mod M). Chains installed
  mid-stream align via `reset_to(pos)`. The RT driver pulls the minimum input
  frames needed per period and stores fewer than `ceil(L / M)` excess frames in
  a preallocated carry buffer so output is never zero-filled. Latency is the
  sum of stage delays in output frames, rounded once (halves up).
- Direct polyphase enforces a 1 Mi-tap grid and 800 M MAC/s per-channel budget
  across concurrent pipelines, with terms up to 4,096. Staged routes enforce
  the 8 Mi-tap primary ceiling, up to 4,096 bridge phases (enabling 44.1 kHz to
  1.536 or 3.072 MHz and 88.2 kHz to 3.072 MHz), and reprice after build. When
  replacing a staged upsampler or editing a follower would exceed 90% of a
  period across outgoing and incoming callbacks without in-place handover, the
  swap uses a serial fade.
- `max_rate_any` stays in the source family unless no rate above ×1 plays or
  the other family's best rate is at least twice as high; `rate` fixes one
  target rate. Ratio ladders include only pairs buildable by all active chains
  from a probed-rate mask. If a fractional build still fails, both A/B sides
  fall back to a safe upsampler (256 taps/sample at the lower rate, flat to
  ~0.93 of lower Nyquist) keeping EQ, convolution and A/B; last resort runs
  chain A's upsampler, limiter and buildable stages while reporting dropped
  stages, or retries the ladder with that pair held back.

### Harmonic distortion (Circuit Lab)

- Shown in the desktop UI as **Circuit Lab**; protocol, IPC, CLI and config
  keys retain `harmonics` for compatibility.
- Runs after the upsampler at the output rate (`crates/dsp-core/src/harmonics/mod.rs`)
  so H2 to H9 sit below Nyquist at high ratios. The master volume drives
  devices downstream of its configured position (`harmonics/volume.rs`).
  Small-signal gain is calibrated against Harmonics off on a background worker
  and ramped in during playback.
- `HarmonicsConfig` (`crates/protocol/src/harmonics/wiring.rs`) stores a graph
  of `source`, `amplifier`, `load_box`, `crossover` and `load` nodes joined at
  typed line or speaker jacks with impedance and channel span. Playback
  compiles (`crates/dsp-core/src/harmonics/wiring.rs`) one series path from
  source to one load section; crossovers and multi-section loads are stored but
  rejected for playback. Each output sees the next device's input impedance
  plus edge series resistance, and speaker outputs reach line inputs only via a
  load box. Wiring readouts and probes live in
  [`harmonics/wiring/`](../crates/dsp-core/src/harmonics/wiring).
- Amplifiers carry a Circuit model (`CircuitModel` in
  `crates/protocol/src/circuit.rs`: single-ended triode, push-pull triode,
  push-pull pentode, class A MOSFET follower, class AB feedback, tube line
  stage / OTL headphone amp), an Approximation, or both. Circuit solver rate
  controls the internal clock (Auto starts at Standard and steps down on
  eligible circuits under load, respecting per-circuit minimums).
- Approximations chain editable layers: Chebyshev harmonic curves
  (`levels_db` for H2 to H9 with `drive_db`, `amount`, per-order filtering,
  `y = x + Σ a_k (T_k(x) − T_k(0))`, a 5 Hz DC blocker on even orders, tilt,
  supply sag and bias shift), transformer or tape-core flux, tape hysteresis,
  and an output network (`crates/dsp-core/src/harmonics/output_stage/mod.rs`) modelling output
  impedance and transformer or filter interaction with the load. Layer presets
  (`harmonics_presets.json`) and system presets (`harmonics_systems.json`) live in
  [the protocol catalog](../crates/protocol/catalog) and use the same format
  ([control-plane.md](control-plane.md#presets)). Layer
  assembly and validation live in
  [`harmonics/layer/construction.rs`](../crates/dsp-core/src/harmonics/layer/construction.rs).
  The optional `load_law.reference: "flat_nominal"` measures the driven load against a
  nominal resistor in the same output network. Stock presets leave it unset.
  Certified peak bounds are diagnostic only.

### Volume, peak protection and quantization

- **Software master volume:** Always applied in `f64` before the quantizer on
  DSP, Direct and Bypass paths, ramped over 10 ms with a hard ceiling. Without
  Harmonics it sits at the chain end; with Harmonics it sits at
  `volume_position` (Source, passive pot, device input pot or post-path),
  driving downstream devices harder as level rises. Linux also exposes
  independent per-device mixer controls through explicit hardware-volume
  requests. The engine reads the master playback switch on open for status.
  An amp's `amp_gain` (0, +3, +6 dB) applies after the Source clip.
  Optional amp protection limits before the amp at its clip point.
  With `sink_volume: follow`, desktop sliders control engine volume (on Linux,
  PipeWire passes unity samples while the DSP slider reflects engine volume and
  Direct shows 100%; on Windows, both endpoints reflect engine volume). The
  volume guard reverts (`lock`) or caps/slews (`limit`) volume rises
  ([control-plane.md](control-plane.md#volume-balance-and-mute)).
- **Peak protection:** A linked true-peak limiter (`dsp-core::output::limiter`) sits
  after volume/balance and before quantization
  (sidechain interpolated at 8 points per 44.1/48 kHz sample, unity exact
  delayed copy when inactive, look-ahead counted in latency). Auto headroom
  learns per-output peak needs in 0.5 dB steps up to 12 dB across rebuilds,
  presets and A/B switches (cleared on stream stop, reopen or output rate
  change), acting at the Harmonics Source point or pre-limiter and covered by
  digital volume ahead of the virtual DAC. Direct and DSP-off bypass limiting
  and headroom.
- **Quantization and dither:** `dither::Quantizer` converts planar `f64` to
  interleaved left-justified `i32` at the negotiated DAC bit depth with zero
  latency and final clamp protection against wraparound. Dither (`tpdf` default
  at full-scale gain, `shaped` rate-adaptive noise shaping, `headroom_tpdf`
  with per-channel KISS RNG, or fixed modes with error feedback) enters inside
  the feedback loop so both dither and rounding error are shaped. Bypass at
  unity copies `f32` directly to `S16`/`S24`/`S24_3`/`S32` with no `f64`
  round-trip and no dither; bypass with digital volume runs dither. The UI
  reports bit-perfect status. The self-test hashes the audio thread’s
  sample conversion for a deterministic input.

### A/B comparison

- Both chains run in parallel, switching with a ~10 ms crossfade (or 5 ms
  fade-out then 5 ms fade-in when delays differ). One final limiter runs after
  mixing and level matching.
- Static never-boost level matching attenuates the louder side: for B's offset
  `o`, A plays at `min(0, −o)` dB and B at that plus `o`, acting at the
  Harmonics volume point when inside the path. Auto headroom shares the
  output's learned cut across both sides.
- Default analytic matching integrates `|H_A(f)|²` and `|H_B(f)|²` against a
  20 Hz to 20 kHz K-weighted (BS.1770) pink reference across EQ,
  stereo image (correlation 0.5), convolution and differing upsamplers (within
  ~0.01 dB LUFS). Track measurement (`ab_measure`) meters both paths live and
  refuses to lock while the limiter reduces gain
  ([control-plane.md](control-plane.md#ab-self-test-and-device-release)).

### Multi-device output

- On Linux, `EngineConfig.outputs.max_followers` (default 3) selects the
  first N saved followers, including muted and unavailable devices. Parked
  entries keep their settings in `outputs.followers` and appear in
  `Status.outputs` but use no audio resources. Only actual attachments
  need rings and threads. A limit change with unchanged membership leaves
  playback alone.
- The master tees source blocks before varispeed through lock-free rings
  (`crates/daemon/src/engine/tee/` and `follower/`). The control thread
  prepares writer lists and coalesces pending updates when the queue fills.
  The audio thread reserves retirement space before applying an update,
  moves surviving writers by attachment ID and returns old storage for
  disposal off the audio thread. The master never waits for followers.
- Each running follower has its own thread (normally one priority step
  below the master), its own varispeed stage at `speed · (1 + ε)` driven
  by a drift loop against the master's DAC position, and its own processing
  chain. A follower can
  mirror shared stages or use its own chain settings. A/B stays on the
  master and followers mute on Direct and DSP off.
- The master delays up to 120 ms to supply followers with look-ahead; followers
  needing more run `unaligned` and re-align once within budget. Master speed
  caps at 1.996× while a follower is within the limit
  ([control-plane/multi-device.md](control-plane/multi-device.md#multi-device-output)).

### Sample rate and clock

- Each DAC open probes `(rate, format)` pairs (`crates/io-alsa/src/caps.rs`)
  and publishes only playable rates. When `source * ratio` is unsupported, the
  engine steps down to a smaller ratio (down to ×1) so graph rate always equals
  device rate divided by ratio. A mute ramp bridges each rate switch while the
  DAC relocks.
- Direct plays native rates at ×1 bit-perfect. For non-native rates,
  `bypass_resampler: "engine"` keeps the graph at the source rate and converts
  to the native rate PipeWire would have chosen (preventing double conversion);
  with `"pipewire"` or an unbuildable pair, the graph moves to a native rate
  and PipeWire resamples.
- `crates/io-core/src/rate_arbiter.rs` chooses the graph rate from active
  clients, current rate and elapsed switch time: Direct wins on native rates;
  agreeing DSP clients are followed; conflicts follow `rate.conflict`
  (`keep_current`, `highest` or `default_rate`). A 2 s dwell prevents rapid
  oscillation, and a 1.5 s grace window (up to 6 s while `Switching`) preserves
  client start order across pause/resume fallout
  (`tests/daemon/engine_rate_conflict.sh`).
- The DAC period matches PipeWire's graph quantum; extra cycles are paced with
  a ring cushion. Buffers, limiter look-ahead and post-spectrum rings are sized
  in time up to 3.072 MHz, with maximum-ratio scratch preallocated before the
  audio thread starts.

### Playback modes and reopens

The DAC plays Audivane Direct while an active client streams to it, and
otherwise plays Audivane DSP while streaming. Paused clients linked to Direct
do not block DSP playback.

| Mode | Condition | Active chain |
| --- | --- | --- |
| Bypass ×1 | Direct or DSP off, DAC plays graph rate | None (samples unmodified aside from volume) |
| Resample-only L/M | Direct or DSP off, `bypass_resampler: "engine"`, non-native buildable pair | `ActiveChain::Resample` (recommended upsampler, volume, dither) |
| Full L/M | DSP sink with DSP on, any ratio | Configured DSP chain |

`PlayMode` follows from the sink, DSP on/off and device ratio. Direct and DSP
off open `[O/G, ×1]` and never run away from ×1 except via the resample-only
chain.

- Chains build on the design thread off the builder lock and answer only their
  requesting negotiation epoch. The processor outputs silence if no chain
  matches the open rate and ratio. At ×1, Direct and DSP-off switch immediately
  without waiting for a chain. A sink switch or edit reopens only when a fresh
  open would land on another ratio (`decide_rt_reopen`).
- Opens land on the first ladder entry (`DesiredDspConfig::open_landing`) not
  marked capability-refused (`EINVAL` or rounded rate) during the current
  session; transient errors (busy, hot-plug, I/O, timeout) are skipped until an
  edit changes negotiation.
- Lifecycle states (`plan_graph_rate`):
  1. **Playing:** Open at graph rate; rate changes, sink switches or landing
     edits fade out the old open (discarding new-rate input) and enter
     **Reopening**.
  2. **Reopening:** Opens at the landing if playable, else moves the graph to a
     native rate; enters **Failed** if no native rate exists or a move does not
     settle within 3 s.
  3. **Failed:** Reports the error and writes nothing, retrying on rate or
     route changes while the DSP path remains available.
  4. **Waiting for device:** When unplugged or missing (`/proc/asound` watch),
     closes ALSA and releases `ReserveDevice1`, drives the graph on a monotonic
     `ppoll` timer (`advance_and_trigger`) draining into silence so clients do
     not stall, optionally pauses players via MPRIS (`device_lost`), and
     retries reopening with exponential backoff (1 s to 30 s) until the DAC
     returns or is explicitly released.

### Channel workers

With `channel_workers` enabled (default), per-channel stages run on one worker
thread per additional channel (`dsp_core::chain::workers`):

- Codec, pitch and stereo image run on the audio thread; EQ, convolution,
  upsampling and eligible Harmonics stages run as per-channel copies (shared
  read-only spectra, per-thread state) producing output bit-identical to
  single-threaded execution (verified by `bench_channel_workers`); A/B,
  metering, volume/balance, limiter gain, quantizer and dither run on the audio
  thread. Convolution matrices (`dsp_core::convolution::matrix`) keep EQ and matrix
  processing on the audio thread and split starting at upsampling; shared-rail
  Harmonics runs on the audio thread after workers return.
- Handoff uses an `Arc` slot, one futex wake (or `WaitOnAddress` on Windows),
  a 20 µs spin and a two-block deadline (at least 2 ms). Busy workers fall back
  inline; missed deadlines beyond one block output digital silence while
  advancing the frame grid until the worker returns and resets; panics poison
  the chain to silence. The control side detects a new worker panic from the
  pool counters and rebuilds the affected chain off the audio thread; a panic
  that repeats stops retrying after three rebuilds unless the chain played for
  60 s without another panic, and is reported in status and the log instead.
  Workers drop lanes on the chain's drop thread, never on the worker.
- Master workers run at the audio thread's `rtkit` priority and register as
  `SIGXCPU` helpers. On Linux, only registered helpers receive real-time
  priority. If the registration pool fills, additional helpers run at
  normal priority and the daemon logs a warning.
- Followers receive one dedicated right-channel worker each in config order
  (one priority step below master) after reserving cores for master audio,
  follower audio, master channel workers and optional stage workers. Follower
  admission still prices both channels inline, primes PCM inline, caps lane
  deadlines to one PCM period, falls back inline when busy or unpromoted, and
  aborts serial handovers back to the playing chain if an incoming lane stays
  outstanding for two periods.

### Stage overlap

The main stereo DSP chain can overlap upsampling and Harmonics across two
additional upsampling workers while the audio thread and right-channel worker
render Harmonics (or the audio thread alone for shared-rail Harmonics).

- `stage_overlap_frames` sets both maximum input chunk size and interstage
  delay, capped at the build block size (splitting larger callbacks on the same
  frame-count and rational phase grid; for example 256 frames at 48 kHz adds
  5.33 ms at ×4 or ×16). Off by default; requires channel workers, four
  available CPU threads, split stereo upsampling and an active Harmonics stage.
  Direct, DSP off, A/B and followers use standard execution.
- Each callback reads previously upsampled frames from two preallocated rings
  into Harmonics while refilling the rings with the new chunk. Master volume
  and live Harmonics analysis align to the played delayed stream. Missed
  deadlines silence both channels and re-prime once workers return. A worker
  panic poisons the chain and is rebuilt like a channel-worker panic. Compatible
  upstream edits transfer rings and Harmonics state together; other edits use a
  serial fade, carrying unchanged pitch, convolution, upsampler and compatible
  Harmonics supply state across the silent boundary.
- The original callback deadline bounds all worker waits; Auto counters track
  branch timings independently, while full callback wall time governs headroom.

### Overload protection

Because `rtkit` requires `RLIMIT_RTTIME` (200 ms hard limit), an overloaded
real-time thread that never sleeps would receive `SIGKILL` and restart into the
same failure.

- **Prevention (`io_alsa::RunGuard`):** After 50 ms without a voluntary context
  switch while real-time, sleeps 100 µs to reset the kernel counter (at a 0.2 %
  budget cost).
- **Backstop (`io_alsa::rt`):** Sets the soft `RLIMIT_RTTIME` limit to half the
  hard limit and installs a `SIGXCPU` handler that demotes the running thread,
  audio thread and registered channel-worker helpers without masking `SIGXCPU`
  on PipeWire data threads. The control thread re-promotes via `rtkit` after
  2 s under 80 % load with zero xruns.
- **PipeWire RT contexts (`io_pw::rt_context`):** Overrides
  `rt.time.soft = <hard/2>` on every context so PipeWire data threads stay
  real-time under PipeWire 1.4.0+.
- **Staged fallback (`daemon::control::overload`):** One second at or above
  real time, underruns in 10 % of periods or a latched demotion steps through
  playable fallbacks without modifying saved config: varispeed budget halved,
  varispeed 1×, varispeed retired, A/B off (keeping A), previous upsampler,
  upsampler off, resample-only bypass, then bypass resampler design. Nothing is
  judged until the step's chain runs or 10 s pass; a step's `Error` fails it
  only after the device answered a probe, and 10 s in `Switching` with a client
  streaming fails it.
- **Admission (`daemon::control::cpu_budget`):** Rejects new upsamplers
  estimated above 90 % of one core (`RT_BUDGET`, `status.limits.cpu_share`) at
  their landing rate.

### Known driver limitations

- An underrun during the rational carry buffer's room check can drop carried
  frames on a prepared device.
- A missing clock read counts as a landing, so an unstable clock can reset the
  3 s timeout on a pinned graph more than once.
- A DSP rebuild that cannot warm up in parallel can introduce brief silence
  between fading out the outgoing chain and warming the incoming chain.

## Stack and libraries

| Area | Crate / component | Notes |
| --- | --- | --- |
| PipeWire | `pipewire` (`pipewire-rs`) | Driver node, sinks, metadata, routing |
| ALSA direct | `alsa` (`alsa-rs`) | `hw:` params, DAC buffer clock |
| FFT | `rustfft`, `realfft` | `f64`, MIT/Apache-2.0 |
| Lock-free queues | `rtrb` | Audio-thread ring buffers |
| D-Bus | `zbus` | `ReserveDevice1`, `rtkit`, MPRIS |
| Audio files | `hound` | Impulse responses, WAV I/O |
| IPC | Newline-delimited JSON over `AF_UNIX` | [control-plane.md](control-plane.md) |
| Desktop UI | Tauri 2, React 19, TypeScript | Canvas plots/meters, StatusNotifierItem tray |
| Packaging | `.deb`, `.rpm`, Arch, AppImage, NSIS | Direct ALSA access and user services rule out Flatpak |

Audivane DSP runs as a `systemd --user` service on Linux and is licensed under
AGPL-3.0-only; PipeWire libraries are MIT and `alsa-lib` is dynamically linked
LGPL. `dsp-core` has no I/O so all DSP stages can be tested offline against
NumPy and SciPy; see [DEV.md](../DEV.md) for the full Cargo workspace layout
and build profiles.

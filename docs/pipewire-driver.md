# PipeWire driver mode

Audivane DSP drives the PipeWire audio graph directly from the output DAC's
ALSA hardware clock (`crates/io-alsa`, `crates/io-pw`). The PipeWire loop
handles readiness and reconnect in
[`pw/loop.rs`](../crates/io-pw/src/engine_driver/pw/loop.rs).
[`pw/session.rs`](../crates/io-pw/src/engine_driver/pw/session.rs) owns
the connection, sink streams and clock settings, and
[`pw/registry.rs`](../crates/io-pw/src/engine_driver/pw/registry.rs) handles
discovery and stream registration.

## Driver architecture

The engine runs as a pure-Rust, out-of-process `pw_stream` client using
`PW_STREAM_FLAG_DRIVER`, requiring no C SPA plugin or in-process PipeWire
module.

Each sink registers with `media.class = "Audio/Sink"`, `node.driver = "true"`,
`priority.driver = "300000"`, and
`StreamFlags::DRIVER | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS`.
Updating `SPA_IO_Position` and `SPA_IO_Clock` before each
`pw_stream_trigger_process()` call lets PipeWire schedule upstream clients at
the source sample rate, paced by ALSA `hw:` period wakeups with
`rate_diff = 1.0` (no adaptive resampling and no clock drift).

| Approach | Clock control and format negotiation | Deployment | Decision |
| --- | --- | --- | --- |
| `pw_stream` (`DRIVER \| MAP_BUFFERS \| RT_PROCESS`) | Server-mapped `SPA_IO_Position` (`clock`) via `io_changed`, triggered from ALSA wakeups, negotiates `F32LE`. | Pure Rust (`pipewire` crate), out-of-process daemon. | Chosen |
| `pw_filter` (`DRIVER \| RT_PROCESS`) | Lower-level multi-port DSP node without `audioadapter` format negotiation. | Pure Rust, out-of-process. | Rejected (unnecessary complexity for a sink endpoint) |
| C SPA plugin / PipeWire module | Direct SPA callbacks in the PipeWire server RT loop. | Requires installing a C shared library in `/usr/lib/pipewire-0.3/` and loading it into the server. | Rejected (not needed) |

## PipeWire driver mechanics

### Clock ownership (`SPA_IO_Position` and `pw_stream_trigger_process`)

In `io_changed`, PipeWire supplies `SPA_IO_Position` (whose first field is
`struct spa_io_clock clock`) and `SPA_IO_Clock`. Before calling
`pw_stream_trigger_process(stream)`, the driver updates `clock.nsec`,
`clock.rate = { 1, rate }`, `clock.position` (monotonic cumulative frames),
`clock.duration` (quantum frames), `clock.delay` (`alsa_delay / ratio` in
graph-rate frames), `clock.rate_diff = 1.0` and `clock.next_nsec`. Reading
`clock.target_rate` and `clock.target_duration` uses a seqlock retry loop over
`clock.target_seq` (odd bit indicates an active writer). Setting
`rate_diff = 1.0` keeps PipeWire's `audioadapter` resampler at 1:1 whenever a
client matches the graph rate.

### Non-overlapping graph cycles and quantum matching

Triggering `pw_stream_trigger_process()` before the previous cycle completes
causes PipeWire's profiler to count cycle errors (`pw-top ERR`).
The [real-time loop](../crates/io-pw/src/engine_driver/rt) avoids overlap
through priming and steady playback:

- During prefill (`!alsa_running`), each trigger waits synchronously on an
  `eventfd` (`data_efd`) and a `cycles_completed` atomic before firing the next
  cycle.
- Once running (`alsa_running`), each ALSA `POLLOUT` period wakeup writes one
  `period_in * ratio` block, advances the clock and triggers the next cycle,
  keeping `pw-top ERR=0` with `drift_frames = -quantum` (bounded to one
  period).
- `scaled_quantum` picks the bounded power of two closest to `q48 / 48000`
  seconds (rounding ties up). On a graph rate change, the ALSA period request
  scales that quantum by the output ratio, and both sinks publish
  `node.latency = frames/graph_rate` (`256/44100` at 44.1 kHz, `512/88200` at
  88.2 kHz and `1024/176400` at 176.4 kHz for the 256 default target).
  The main PCM requests three periods by default or two for low latency.
  Pre-fill uses the number of whole periods the negotiated buffer holds.
  Follower alignment uses the actual buffer capacity and period when known.
- When PipeWire chooses a different quantum (due to a low-latency client,
  forced quantum or server bounds where `clock.min-quantum` and
  `clock.max-quantum` scale with the graph rate relative to `clock.rate` and
  `default.clock.quantum-limit` is a fixed frame cap), the driver reads the
  live graph quantum and ALSA period independently without reopening the DAC.
  `CyclePacer` fires extra cycles from the poll timeout at least half a quantum
  apart, allowing up to eight unfinished cycles to carry across a period with a
  start cushion targeting one period plus two quanta.

### Stream pause tail drain

When a client stops or reaches EOF (for example `pw-play`), PipeWire moves
`audivane_dsp` from `Streaming` to `Paused`. Dropping the ALSA PCM at
`!want_active` would truncate the final ~4096 frames still queued in the `rtrb`
ring, DSP stages and ALSA DMA buffer.

`drain_alsa_tail()` in `engine_driver/rt/graph.rs` flushes remaining ring audio
to ALSA, then feeds silence through DSP for the remaining internal tail:
varispeed tail, multi-device alignment line and `chain_tail_frames`
(`Chain::tail_out_frames`: upsampler, convolution and limiter look-ahead delay
plus the full convolution IR length). Without it, a stream's final stretch (up
to the filter latency, such as 371 ms for `block_fft`) would never play and
would stop at full level. It then pads silence until the DAC finishes playing
and calls `snd_pcm_drop()`, bounded by a deadline covering the ring, tails and
device delay (at least 250 ms).

A 5 ms fade (`TailCut`) closes the drain:

- over its final frames (or the ring's final frames when chain delay is
  shorter), preventing mid-music stops from stepping abruptly to silence while
  leaving silent endings and zero-delay bypass paths untouched;
- immediately during the flush if another stream arrives or a device release is
  requested, so new playback waits roughly one device buffer rather than a long
  filter tail (such as `block_fft_large` at 1.5 s at ×16 or 11.9 s at ×2).

Volume, balance and mute updates continue to apply to each flushed block.

### Bit-exact `F32LE` to `i32` / `S24` conversion

PipeWire converts 24-bit integer audio to normalized `f32` via
`x / 8_388_608.0` (`2^23`), which is exact in IEEE-754 single precision across
`[-8_388_608, 8_388_607]`. Multiplying by `2_147_483_648.0` (`2^31`) in `f64`,
rounding and clamping to `[i32::MIN, i32::MAX]` recovers `x << 8` with zero LSB
error.

## ALSA `hw:`, `ReserveDevice1` and `rtkit`

- **WirePlumber `ReserveDevice1` handoff:** When WirePlumber owns
  `org.freedesktop.ReserveDevice1.Audio<N>` (for example
  `org.freedesktop.ReserveDevice1.Audio10`) and receives `RequestRelease(1000)`,
  it returns `true`, drops the D-Bus name, and re-probes within ~1 ms if no
  owner claims it. The engine calls `RequestName` with
  `DO_NOT_QUEUE | ALLOW_REPLACEMENT | REPLACE_EXISTING` immediately after
  `RequestRelease` returns `true`, waits 50 ms to settle, retries `EBUSY` on
  `snd_pcm_open`, and releases the name on `Drop`. Setup and teardown threads
  use `zbus::block_on(async { ... })` (`zbus` 6 has no `zbus::blocking`
  module), never the RT thread.
- **Manual ALSA start:** Setting `sw_params.set_start_threshold(buffer_frames)`
  causes ALSA to auto-start on the final prefill write, making an explicit
  `snd_pcm_start()` fail with `EBADFD (-77)`.
  [PCM negotiation](../crates/io-alsa/src/pcm/negotiate.rs) sets the
  threshold to the ALSA boundary to disable auto-start.
  [`AlsaOutput::start()`](../crates/io-alsa/src/pcm/output.rs) checks whether
  the PCM is already running.
- **Real-time scheduling:** `audivane-alsa-rt` sets `RLIMIT_RTTIME` to
  `RTTimeUSecMax` and calls `org.freedesktop.RealtimeKit1.MakeThreadRealtime`
  to promote to `SCHED_RR` priority 20, falling back to normal scheduling if
  `rtkit` denies promotion.

## Spike measurements

The driver-mode spike used the playback and capture sides of ALSA loopback
with PipeWire 1.6.8 and WirePlumber.

| Test | Setup | Result |
| --- | --- | --- |
| 60 s 4× upsampling (driver-mode spike) | 48 kHz 24-bit 1 kHz sine (`-6 dBFS`) to 192 kHz `S32_LE`, `period=1024`, `quantum=256` | `alsa_xruns=0`, `ring_underruns=0`, `pw-top ERR=0`, `max_abs_drift=256.00 frames` (1 quantum), residual `−92.9 dB`, `0.00000 rad` phase jumps |
| 24-bit bit-perfect (driver-mode spike) | 3 s 48 kHz 24-bit deterministic white noise, 1:1 `S32_LE` | 144,000 consecutive stereo frames 100 % bit-identical in the top 24 bits (`low_byte_nonzero=0`) |
| Rate switching (driver-mode spike) | Fixed 48 kHz, `--follow-rate` with `node.rate = "1/48000"`, and `--follow-rate` with `clock.force-rate = 44100` | Fixed and pinned cases stayed at 48 kHz (`ERR=0`, `xruns=0`); forced 44.1 kHz reopened ALSA at 176.4 kHz (`period=512`, `buffer=1536`, `quantum=128`) and locked with `xruns=0`, `drift_frames=-128.00` |

## Runtime coordination

### `DesiredDspConfig` generations and dynamic `RateTarget`

[`lifecycle.rs`](../crates/io-core/src/lifecycle.rs) and
[`control.rs`](../crates/io-pw/src/engine_driver/control.rs) propagate
`(dsp_enabled, rate_target, max_ratio)` on runtime `apply` with a monotonic
`generation` counter (`RtControlCmd::UpdateDesiredDsp`) to the RT thread so
Direct-to-DSP transitions always resolve against current config. `RateTarget`
(`Off`, `Ratio`, `MaxRate`, `Rate`, `MaxRateAny`) resolves against the live
PipeWire graph rate on every open, reopen and acquire (for example
`MaxRate(192000)` picks 4× at 44.1 and 48 kHz and 2× at 96 kHz).

The engine bypass resampler (`rate.bypass_resampler: engine`) shares this
snapshot via `DesiredDspConfig::bypass` (`BypassLeg`) and allocation-free
`DesiredDspConfig::bypass_landing(G, rates)`, giving Direct and DSP-off a
`[O/G, ×1]` ladder handled by the same `open_landing` and `decide_rt_reopen`
logic.

Per-device `rate_caps::RatePolicies` tracks each sink's native base
(`dsp_native`, `direct_native`), effective policy (`effective_rate_policy`,
adding converted rates where enabled) and published union
(`clock.allowed-rates`, `audio.allowed-rates`, format pods and
`Status.effective_rates`). The rate arbiter maps clients through their sink's
policy (`RateInputs::dsp_policy` and `direct_policy`, shared as one
`sink_policies` snapshot) via `rate_arbiter::sink_rate`, and `plan_graph_rate`
uses the same policies so native rates are never converted and non-native rates
are never converted twice. The control loop resends policies
(`SentRatePolicies`) whenever either sink's policy changes, even if the union
does not.

When a resample-only chain fails to build
(`NegotiatedChain::bypass_unbuildable`) or is still building
(`bypass_pending`), `lifecycle::open_with_bypass_fallback` holds that pair back
(`BypassHeld`: until the device changes for a failure, until
`BypassNotifier::designed` for a pending build, or until the design epoch
advances), republishes policies without it and reopens at a native rate before
resuming. Every entry point records the config the open ran with
(`lifecycle::open_and_keep`) so later updates build on its generation and the
RT thread accepts them (`lifecycle::rt_takes`). `CtrlReq::Bypass` carries
`BypassNote` updates (`lifecycle::bypass_note`) when designs finish
(`Designed`) or when config changes advance the design epoch (`Epoch`),
retiring stale holds (`BypassHeld::retire`, matched against
`NegotiatedChain::bypass_epoch`) so pairs can be retried.

### Serialized release, acquire and device handoff

`release_device()` publishes `EngineState::Idle` only after the RT ALSA close,
PipeWire `core.sync` teardown and `ReserveDevice1` release finish.
`acquire_device()` serializes behind pending teardown and waits for
`RtEvent::Resumed` (returning an error on timeout). Cross-card switches close
and release card A before reserving card B. A same-card substream change
keeps the card reservation. Open or reserve failures transition to
`EngineState::Error` and release the old device.

`RatioNegotiator` and `ReleaseHook` carry their target device. If config moves
to another device while an open is in flight (`NegotiatedChain::superseded`),
the superseded open closes without `Resume`: a reopen ends with `ReopenAborted`
so the queued `UpdateConfig` reopens on the new device, and an acquire returns
to `Idle` and retries when `UpdateConfig` arrives.

### PipeWire `settings` metadata and crash recovery

[`metadata.rs`](../crates/io-pw/src/metadata.rs) waits for initial
`metadata::property` events and a `core.sync(0)` barrier before writing
`clock.allowed-rates` and `clock.force-rate` (quantum preferences use each
sink's `node.latency`). Original values persist atomically (`tmp`, `fsync`,
`rename`) to `$XDG_RUNTIME_DIR/audivane-dsp/settings-restore.json` before
modification, recovering after `SIGKILL` on next startup and restoring only
keys still owned on teardown so external edits are preserved. Teardown
suppresses further clock-policy writes and fences pending snapshot callbacks.
If a reconnect times out while registering sinks on a live connection, that
session attempts the same clock-policy restore before reporting the failure.

### Bounded `SynchronizedIo` quiesce and zero-drop RT recycling

[`clock.rs`](../crates/io-pw/src/clock.rs) bounds
`SynchronizedIo::quiesce_reader` to 500 ms (spin then yield), logging an error
on stall. `DaemonProcessor`
([`processor`](../crates/daemon/src/engine/processor/mod.rs)) receives new
chains on `swap_rx`, holds up to 4 retired chains in an RT-owned
`recycle_stash` if `recycle_tx` is full, and pauses popping `swap_rx` rather
than dropping memory on the RT thread. Control events use the separate
bounded ring and a [16-entry RT stash](../crates/io-pw/src/engine_driver/rt/event_stash.rs)
with allocation-free overflow handling.

### Chain warm-up and swap cost

Replacing a playing chain normally warms `new_chain` in parallel with
`active_chain` for `latency_out_frames + 1024` output frames (about 197 ms for
a 65,536-tap ×4 linear-phase upsampler at 48 to 192 kHz), doubling RT DSP CPU
for that window (`SwapPhase` allows one swap at a time, for example 2× 12 % =
24 % of one core for a dual 65,536-tap ×4 upsampler with EQ).

- Edits upstream of an unchanged convolution use
  `ActiveChain::take_over_upstream` to move the playing convolver and later
  stages in place and fade at the convolution input (within the IR's fade
  bound up to 500 ms), avoiding parallel execution.
- When filter and input remain unchanged across a warm-up,
  `ActiveChain::inherit_filter_state` copies convolver and upstream state when
  within a quarter-period budget at 2 GB/s; otherwise warm-up also covers the
  IR ring (up to 1 s).
- Equal-latency swaps crossfade over 10 ms; mismatched-latency swaps fade out
  over 5 ms, switch at zero and fade in over 5 ms to avoid comb filtering.

## Free-running clock without a device

When the DAC is absent at startup or unplugged during playback, both PipeWire
sink nodes remain active as the graph driver. While a client streams, the RT
thread triggers one cycle per quantum on a monotonic deadline
(`DriverClockState::next_time_ns`, using `advance_and_trigger` with
`clock.rate = 1/G`, `duration = Q`, `rate_diff = 1.0`, `delay = 0`) and drains
incoming audio so clients progress at real time and WirePlumber does not
relocate them. When the DAC returns, reopening resets `clock_state.reset()`,
primes at the DAC clock and fades in. Starting without a DAC publishes
configured rates at the default rate until the first open probes hardware
capabilities.

## Paced startup priming

Before starting ALSA DMA, the RT thread triggers `n_prefill_periods` PipeWire
cycles (one per whole period in the negotiated buffer, at least one:
`prefill_periods`). Firing those cycles back to back (three 512-frame cycles in
~130 µs) outruns upstream client converters (such as `pw-play`, whose internal
quanta are often ~100 ms), causing PipeWire to hand the sink an all-zero block
at the start of playback.

To prevent startup zeros, both priming cycles and the cushion cycle are paced
at the nominal graph rate (`period_in / rate`) on a monotonic deadline. The DAC
starts `n_prefill_periods` quanta later, with valid source data in every primed
block. `DriverGapCounters` tracks zero-block telemetry (`direct_zero_buffers`,
`dsp_zero_buffers`), `direct_pushed_frames` against `direct_popped_frames`,
`direct_drained_prime`, `_idle` and `_unused`, `stream_starts_*` and
`stream_pauses_*`, and `reopens`, `resumes` and `rate_switches`.

`tests/stress/direct_start.sh 30` starts a fresh rig, switches to 44.1 kHz
and checks Direct playback under CPU load on each iteration. The script
builds with `pipewire-test-faults` when `AUDIVANE_TEST_STALL_MS` or
`AUDIVANE_TEST_UNPLUG` is set. An ordinary build excludes those hooks.

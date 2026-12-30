# Class AB research tool

`classab_research` reproduces the engine-side measurements of the Class AB
power amplifier study (bounded solver work in real-time simulation of the
stock `class_ab_ss_amp` system): offline renders for accuracy and paced
callback timing. The [`audivane-dsp-core` example](../crates/dsp-core/examples/classab_research.rs)
builds with either research feature.

- `classab-research`: the tool, the admission arms, the stereo exchange
  length and timing. The solver's code is unchanged, so timing measures
  playback's solver.
- `classab-research-solver` (includes the first): adds the solver
  ablations, the Miller scale, the unweighted budget and the per-sample
  trace. These hooks sit in the solver's inner loop and slow it by a few
  percent, so use this build for offline renders only.

The default build contains none of this, and playback never uses it: no
configuration field, setting, environment variable or protocol message
reaches the hooks. Renders that use only `classab-research` flags give the
same samples from either build.

## Build

```sh
# Offline renders (every flag).
cargo build --release -p audivane-dsp-core --features classab-research-solver \
    --example classab_research
cp target/release/examples/classab_research classab_research_render
# Timing.
cargo build --release -p audivane-dsp-core --features classab-research \
    --example classab_research
cp target/release/examples/classab_research classab_research_time
./classab_research_render --help
./classab_research_render render --help
./classab_research_time time --help
```

Both builds write the same example path, so copy each binary out after
building it. Use the release profile for timing. For long offline matrices
the `fastrel` profile (`--profile fastrel`) builds faster and renders the
same samples.

## Commands

| Command | What it does |
| --- | --- |
| `render` | Offline render of input files with one arm's settings. Writes the emitted speaker volts, a JSON file of counters and, with `--trace`, a per-sample solver trace. |
| `time` | Callback timing of input files, paced at one callback per period by default. Writes a JSON file of timing statistics and counters, optionally a per-callback CSV. |
| `load` | Prints the load's admittance fit at the solver rate as JSON, for the SPICE decks. |
| `music` | Writes the deterministic program-like signal used by the timing fixtures. |

`render` and `time` take the circuit flags (`--system`, `--load`, `--rate`,
`--solver-rate`) and one or more `INPUT OUTPUT` pairs. Each input runs on a
fresh copy of the built stage. `load` resolves the chosen load at the
solver rate. `music` uses the audio rate to generate its fixture.

### Files

- **Input:** little-endian f64 in physical source volts. The source is set to
  8 V peak for digital full scale at 0 ohms and the amplifier input gain to
  0 dB, so a sample of 2.0 drives the amplifier input with 2.0 V. One sample
  per frame for one channel, interleaved left and right for two. Samples
  outside ±8 V are rejected.
- **Render output:** f64 speaker volts in the input's layout, aligned by the
  reported latency (the input is padded with that many zeros and the leading
  latency is dropped).
- **Sidecars** replace the output's extension. For `out/clip.f64`, both
  commands write `out/clip.json`. Render's `--trace` adds `out/clip.trace`,
  and time's `--per-callback` adds `out/clip.callbacks.csv`. The tool checks
  for path collisions before rendering or timing.
- **Render JSON (`OUTPUT.json`):** `evals`, `max_evals`, `weighted_work`
  (work units charged to the cap), `full`, `halves`, `quarters`, `supers`,
  `failed`, `skipped`, `resets`, `clipped`, `seconds`, `rate`, `solver_rate`,
  `latency_frames`, per-lane counters (`lanes`), the final rails (`rails`, and
  `rails_bits` for exact comparison), worker `timeouts` and `inline`
  callbacks, `recovery_ticks` with `--recovery-only`, and the resolved
  `settings`.
- **Trace (`OUTPUT.trace`, mono):** 16 f64 columns per solver sample: physical
  input V, positive and negative rail magnitudes, VAS V, buffer V, pre-coil
  output V, last accepted speaker V relative to idle, emitted V, charged
  evaluations, status (0 accepted, 1 failed, 2 skipped), recovery active,
  damped point, factorizations, strict and relaxed inner accepts, and the
  largest accepted inner KCL residual in amperes. Inner accepts include
  candidate substeps that a complete step may still reject.
- **Time JSON (`OUTPUT.json`):** p50, p99 and maximum per steady callback, in
  ns and in periods, for the whole callback (`callback`), the circuit stage
  (`circuit`) and the stereo Class AB lanes (`class_ab`, zero where no stereo
  Class AB chassis runs at the floor rate); `overruns` (callback service over
  one period), `misses` (finished after the scheduled deadline, paced only),
  worker `timeouts` and `inline` callbacks, per-lane counters and settings.
  Steady callbacks exclude the warm-up (`--warmup-s`, 0.125 s by default) and
  a short last callback. `--per-callback` adds `OUTPUT.callbacks.csv`.

## Arms

An arm is a preset. Explicit flags override it.

| Arm | Flags it sets | Meaning |
| --- | --- | --- |
| `base` | `--cap base` | The base cap: span share 6 units per solver sample, sustained 3.75, bucket 2,560. |
| `extended` (default) | `--cap extended` | The larger cap, 1.5 times the base cap's three limits. Playback's default. |
| `gate-lift` | `--budget gate-lift` | Removes the rolling span gate and its sustained bucket together. |
| `budget-lift` | `--budget budget-lift` | Removes every cross-sample budget (credit, work cap, overload allowance). The per-step allowance and ordinary recovery output stay. |
| `electrical` | `--budget budget-lift --output-path accepted --ceiling 192 --solver-rate highest --highest-factor 4` | The fine electrical output: commits accepted node voltages directly, bypasses the recovery policy, requests a 192-evaluation ceiling and reuses the last accepted value on a failure. Render build only. |

Playback selects the cap only at the Standard solver rate. The tool applies
`--cap` at every rate, so `--cap base` at High or Highest is a research arm
that playback does not offer.

### Other flags

- **Solver rate:** `--solver-rate standard|high|highest|auto|output`. In the
  48 kHz family Standard is 192 kHz, High 384 kHz and Highest 768 kHz.
  `--highest-factor 2|4|8` multiplies Highest (1.536, 3.072, 6.144 MHz, the
  calibration grid and the pair of fine grids). `--any-solver-rate` allows a
  rate below the circuit's floor (diagnostic renders at the output rate).
- **Load:** `--load stock|r4|r8|series-rl` (the loudspeaker curve, 4 ohm,
  8 ohm, and 8 ohm in series with 100 µH).
- **Admission:** `--cap base*F` scales the base cap's three limits by F.
  `--budget span-off|bucket-off|unweighted|tighter` lifts the span gate or
  the bucket alone, charges near-rail solves like ordinary ones (render
  build only), or tightens the span share to 5. `--credit-off` and `--overload-off` lift the credit
  gate and the overload allowance.
- **Solver ablations** (render build only): `--solver plain|limited|predictor|release|substeps`
  (plain Newton; with junction limits; the near-rail predictor alone; with the
  release warm start; with substeps, without borrowing) and
  `--solver no-borrow|no-release|no-substeps`. `--charge
  no-depletion|no-diffusion|static` removes junction charge in the BJT model.
  `--companions ordinary` drops the damped near-rail companions. `--rails
  sync` iterates each sample until its rails match its own draw (mono).
  `--miller-scale F` scales the damped Miller companion. `--ceiling N` sets
  the per-sample evaluation ceiling.
- **Order:** the solver settings apply after the stage is built, so the rest
  point and build-time renders are production's. `--activate-before-build`
  applies them during the build too, as the earliest recorded renderer did.
  Some of the study's archived control renders used that order and
  reproduce only with it (the reproduction archive's harness marks them);
  production-solver arms give the same samples in either order.
- **Playback:** `--channels 1|2`, `--frames N` (callback size, default 128),
  `--thread inline|worker|stall` (stereo: the right Class AB lane on a worker
  thread; `stall` stalls the worker 6 ms on every 7th callback).
- **Stereo supply exchange:** `--classab-exchange 1|2|4|8|16` sets how many
  solver samples each stereo lane runs before the shared reservoir is
  reconciled. Playback always uses 16. With 1 the lanes exchange every
  sample, which reproduces scalar lockstep coupling. It applies to Class AB
  chassis only; other shared-supply circuits keep their own coupling.

Renders are deterministic: worker, inline and stalled-worker renders give the
same samples. Output can depend on `--frames` where the per-callback
near-rail borrowing allowance binds.

## Examples

These commands assume the named input fixtures are in the current directory.

```sh
tool=./classab_research_render
mkdir -p out/{base,extended,gate-lift,fine,fine-check,l1,l16,time}
# Clip-point tone on the 4 ohm load at both caps and the gate lift (mono,
# Standard, 192 kHz audio, 128-frame callbacks).
for arm in base extended gate-lift; do
  "$tool" render --load r4 --arm "$arm" tone-1000-+0.f64 "out/$arm/tone-1000-+0.f64"
done

# Fine electrical reference and its check grid, with the solver trace.
"$tool" render --load stock --arm electrical --trace ccif-+3.f64 out/fine/ccif-+3.f64
"$tool" render --load stock --arm electrical --highest-factor 8 ccif-+3.f64 out/fine-check/ccif-+3.f64

# Stereo shared-supply fixture, exchange every sample against playback's 16.
"$tool" render --channels 2 --load r4 --classab-exchange 1 hot-left.f64 out/l1/hot-left.f64
"$tool" render --channels 2 --load r4 hot-left.f64 out/l16/hot-left.f64

# Paced timing at 48 kHz / 128 frames, right lane on a worker thread
# (timing build).
./classab_research_time time --channels 2 --thread worker --rate 48000 --frames 128 \
    --cap base clip-stereo.f64 out/time/clip
./classab_research_time time --rate 44100 --frames 1024 --thread inline program.f64 out/time/program
```

## Paper measurements

| Paper item | Command |
| --- | --- |
| Clip drive calibration (Section 4.1) | `render --arm electrical --highest-factor 2` on the 1 kHz drive sweep of each load. |
| Table 2, Section 5 (mono four-load matrix) | `render --arm base`, `--arm extended`, `--arm gate-lift`, `--arm budget-lift` at `--solver-rate standard`, repeated at `high` and `highest`, on every fixture and load; fine references with `--arm electrical` and `--arm electrical --highest-factor 8`. Settlement uses the JSON `failed`, `skipped`, `resets` and the trace's recovery column (`--trace` or `--recovery-only`). |
| Section 5 stereo (S6) | `render --channels 2 --arm base|extended` on the stereo fixtures, scored against the stereo SPICE decks. |
| Section 6 treble, Fig. 4 (S8) | `render` of +3 dB CCIF at each solver rate and arm; charge ablations with `--arm budget-lift --output-path accepted --ceiling 192 --charge no-diffusion|no-depletion|static` at each `--solver-rate`; companion, rail and Miller controls with the same path plus `--companions ordinary`, `--rails sync` or `--miller-scale F`; the trace for the VAS excerpt. |
| S7 solver ablations | `render --budget budget-lift --ceiling 32 --solver-rate highest --trace --solver plain|limited|predictor|release|substeps|production` on +3 dB CCIF (the archived ablation ran at 768 kHz), with `--output-path accepted` or the default rendered path; policy controls with `--cap base --budget span-off|bucket-off|unweighted`. These reproduce in the default order. The archived control set (`run.py --phase controls --early-order` in the reproduction archive's harness) also has renders that reproduce only with `--activate-before-build`; the harness passes it where needed. |
| S4 hand-set constants | Not exposed: the rail fraction, fallback headroom and peak-follower constants are fixed in the engine. Archived results only. |
| Section 9 recovery (S12) | `render --arm base --solver-rate highest --trace` on the release bursts; the identical-mask replay of the three fallback renderers runs on the trace in the analysis scripts. |
| Table 5, Section 7.3 | The lockstep columns are archived measurements of the paired-SIMD lockstep engine at revision `4d0a88aa` with the injected driver kept in the reproduction archive; this tool cannot run that engine (`--classab-exchange 1` gives scalar per-channel lockstep coupling, not the paired solve). The per-channel columns are current-engine measurements: with the timing build, `time --channels 2 --cap base|extended --thread worker|inline` at `--rate 44100 --frames 1024` and `--rate 48000 --frames 128`, clip, +1 dB and program stimuli, three repeats; report `class_ab` p50 and p99 in periods. |
| Section 7.2 exchange length | `render` and `time` with `--classab-exchange 1|8|16`. |
| Solver-rate headroom | `time --solver-rate standard|high|highest`; report `circuit` (the whole stage, including its rate conversion). |
| Table 3 timing columns | Archived: measured on the lockstep engine (revisions `3c907778` and `4d0a88aa`) with the deadline harness in the reproduction archive. For the current engine, `time` reports the same quantities (`overruns`, `misses`, `--per-callback` for distributions), labelled as current-engine measurements. |
| Table 6, Section 8 | The adaptive cap controller: the daemon's `classab-measure` example, `--matrix table6`, [below](#adaptive-controller-measurement-section-8). |
| Table 7, Section 8.3 live device | The same example on a spare DAC, `--matrix live-release --device hw:CARD=USB,DEV=0`, at real-time and normal priority, [below](#live-device-and-real-time-priority). |
| Table 4 | Not covered: the per-tick profile ran in a research build of the player, not in this tool. |

## Adaptive controller measurement (Section 8)

The adaptive work cap is chosen by the daemon's overload supervisor, so its
measurement uses the
[daemon’s `classab-measure` example](../crates/daemon/examples/classab-measure.rs).
It builds with the daemon feature `classab-research`, which
also turns on the same feature in `audivane-io-alsa` and `audivane-io-pw` (a
single-attempt playback open, a threshold readback and access to the
driver's audio-thread overload guard). The default build contains none of
it: the default `audivane-dsp` is byte-identical with and without these
sources.

The example drives the production callback (`DaemonProcessor`), chain and
supervisor in one process, with one channel worker thread for the stereo
chain as playback attaches it. Each run builds a fresh chain and runs its
callbacks on a fresh thread. The supervisor polls after the first callback
that completes each 100 ms of audio and its cap requests are applied to the
chain; its other actions are recorded only. The system is the stock
`class_ab_ss_amp` on the stock load at Auto (the Standard floor in both
formats), stereo, with the source at 8 V peak and 0 ohms and the amplifier
input gain at 0 dB. A clip-relative level `L` has digital peak
`(2.022934 / 8) * 10^(L / 20)`.

| Stimulus | Scheduled signal |
| --- | --- |
| `trip` | 1 kHz at clip +1 dB for 6 s, then 8 s at 2% of that amplitude (about clip -33 dB). |
| `clip0` | 1 kHz at clip for 10 s. |
| `relapse` | Clip +1 dB until Reduced, then quiet until Extended, twice. Hot phases time out at 6 s and quiet phases at 14 s; a complete run ends with 0.5 s more quiet. Each phase keeps three periods past its acknowledged switch. |
| `program-bursts` | 30 s of the program signal (`callback_signal::music`, right channel in quadrature, amplitude 1 at the clip point) with 1 kHz inserts at clip +3 dB from 3, 10, 17 and 24 s, each 100 ms with 2 ms raised-cosine fades. |
| `program` | The first 20 s of the same program. |

Tones are in quadrature (sine left, cosine right). Every run is on a fresh
chain; a fixed arm replays the matching adaptive repeat's phase lengths and
the fixed order alternates over repeats, as does the priority order when a
matrix runs both.

### Pacing

- **Scheduled** (`scheduled-*` folders): no device. Each callback is
  released at the start of its nominal period and its deadline is the end of
  that period; a late render counts as an underrun for the governor.
- **Device** (`device-*` folders, `--device`): a spare hardware playback PCM
  paces each callback. The example opens only that PCM, once (a busy or
  refusing device is an error, never retried or replaced), with no
  reservation, PipeWire node or socket, and writes silence; the rendered
  stereo stays in memory for H4 and switch analysis. The ALSA settings are the
  engine's for its DACs: stereo in the engine's format order and channel
  count, three periods of the callback size, `avail_min` of one period,
  explicit start after a silence prefill of the buffer, the default stop
  threshold (the buffer size). A callback's deadline is one period after its
  slot became writable (estimated from the writable room before the render).
  Device underruns are ALSA EPIPE recoveries and are the governor's
  underruns.

### Priority

`--priority rt|normal` (comma separated for both) sets up the callback
thread and the channel worker as the engine sets up its audio thread and
channel workers:

- `rt`: the callback thread is promoted through rtkit by the engine driver's
  own guard (`RtLoopGuard::start` at the engine's priority, which sets
  `RLIMIT_RTTIME` and installs the `SIGXCPU` handler), registered as the
  thread the handler demotes, and runs the driver's per-iteration hook (run
  guard and signal bookkeeping) after each wait. The worker starts with the
  engine's worker start (`workers::start`: rtkit promotion, helper
  registration, run guard between jobs). A demoted thread is not promoted
  again during the run.
- `normal`: no promotion; the worker has no start hook, as in the earlier
  in-process measurements.

`priority.csv` in each run records the policy and real-time priority of both
threads at the start and the end, `SIGXCPU` signals, demotions of the
callback thread and the worker (and the first block of each), run-guard naps,
`RLIMIT_RTTIME` and a status: `ok`, `not_granted` (`rt` asked, either thread
not real-time at the start), `demoted` (a signal or demotion, or either
thread not real-time at the end) or `unexpected_rt`. A run that is not `ok`
is reported on stderr, counted in `outcomes.csv` and the final line, and
makes the exit status 4. `--probe-rt` only promotes a callback thread and a
worker the same way, prints what each got and exits 0 when both are
real-time, 3 when not.

### Matrices

| `--matrix` | Runs | Scheduled audio |
| --- | --- | ---: |
| `table6` (default, Table 6) | Scheduled, 48 kHz / 128 and 44.1 kHz / 1,024 frames, every stimulus, five adaptive and three of each fixed arm, at `normal` unless `--priority` says otherwise. | at most 2,520 s (5,040 s with both priorities) |
| `live-release` (Table 7, Section 8.3) | Device first: 48 kHz / 128 (clip, +1 dB, program; three adaptive, two of each fixed arm), then 48 kHz / 1,024 (clip, program; five adaptive, two of each fixed arm), 44.1 kHz / 1,024 clip, 48 kHz / 256 and 512 +1 dB (three adaptive each), each at both priorities. Then scheduled 48 kHz / 128 `trip`, `clip0`, `program`, `program-bursts` (five adaptive, three of each fixed arm) at `rt`, then the same at `normal`. `--skip-device` leaves out the device cells; `--priority` restricts both parts. | at most 3,012 s (1,384 s device) |

`--smoke` runs one repeat of each arm with phases cut to 0.8 s; `--dry-run`
prints the run list and its audio length without running anything.

```sh
cargo build --release --locked -p audivane-dsp-daemon --features classab-research \
    --example classab-measure
cp target/release/examples/classab-measure .
./classab-measure --help
# Table 6, in an otherwise idle session. Writes classab-adaptive/scheduled-normal/.
./classab-measure --out-dir classab-adaptive
python3 tools/summarize-classab-adaptive.py classab-adaptive/scheduled-normal
```

### Live device and real-time priority

On a spare DAC with nothing connected to its outputs, with the engine
stopped, and only after `--probe-rt` reports real-time priority:

```sh
./classab-measure --probe-rt
./classab-measure --matrix live-release --device hw:CARD=USB,DEV=0 --out-dir live-release
```

The research record's live-release round has the analysis script (Table 7
by priority beside the first design's archived live runs, and the Table 6
split of the scheduled cells at each priority) and the package that runs this
on the target machine.

### Output

The output directory must not exist. It holds `runs.csv` (the planned run
list, in order, with each run's planned seconds), `outcomes.csv` (each
run's outcome and priority status, or its error) and one folder per run,
`<pacing>-<priority>/RATE_FRAMES_STIMULUS_ARM_REPEAT`, with:

- `callbacks.csv`: one row per callback with the phase, the requested cap,
  the applied cap and whether the request was acknowledged by the block's
  end, service time (the daemon call), lateness past the deadline,
  worker-late blocks, cap denials, failed plus skipped solves, and at each
  poll the supervisor's step and calm-poll count; then the pacing and
  priority, the wall time since the run's start, the start delay (render
  start after the period's release when scheduled; the estimated time the
  slot was already writable on a device) and, on a device, xruns, writable
  frames and delay before the write, restarts and written frames.
- `phases.csv`: each phase's first callback, length, target cap and status
  (`complete`, `reached`, `timeout`, or `replay` for a fixed arm's relapse).
- `switches.csv`: each cap switch per channel, with the output step across
  the boundary against the largest step within three callbacks on either
  side, the polls since the previous switch and the calm streak that
  triggered a return.
- `h4.csv`: on `trip` and `clip0`, 4 kHz relative to 1 kHz over the last
  500 ms of each tone phase and cap segment that has at least 250 ms before
  that window.
- `priority.csv` (above), `system-load.csv` (load average and host CPU use
  once a second) and, on a device, `device.csv` (the negotiated format,
  channels, period, buffer, `avail_min`, start and stop thresholds and the
  prefill).

`tools/summarize-classab-adaptive.py` reads one `<pacing>-<priority>` folder
of the `table6` matrix and writes per-repeat and pooled (median, minimum,
maximum over repeats) tables of timing, switches, H4 and adaptive-minus-fixed
deltas to its `summary/`. A service overrun is a callback whose daemon call
takes at least one period, a schedule miss one that finishes after its
deadline; p99 uses the nearest rank.

Run timing on an otherwise idle machine and record the CPU, power profile
and scheduling priority with the results. Binaries built from the same
engine source can differ by about 2% in callback time from code layout
alone, so compare arms within one binary and repeat runs.

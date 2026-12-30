# Stems

[Daemon control plane](../control-plane.md)

## Stems

Stem playback splits the source into drums, bass, vocals and other (or six
stems: guitar and piano split out of other) and remixes them
live. One shared stage runs on the DSP sink's source, before the measurement
mute, the follower tee, the alignment delay and varispeed, so every output and
both A/B sides hear one remix. Direct, DSP off, bypass, non-stereo
sources and self-test never reach it. The separation runs on worker threads
with the model bundled with the app or one the user imports; the audio thread
only delays the source and mixes the stems that arrived. Stems are off until
the user turns them on.

**Output.** `delay_D(x) + Σ_k (P_k(s_k) − s_k)`, where `P_k` runs stem `k`'s
stereo controls, then its EQ, then its dynamics, then its gain. With every
stem neutral (0 dB, unmuted, no enabled band, neutral stereo, no active
dynamics) the output is the source delayed by `D`, bit for bit. Gain and mute
ramp over 20 ms; stereo, EQ and dynamics changes crossfade over 20 ms.
Per-stem crossfeed and width add to any the outputs' chains apply (a stem can
be crossfed twice); the chains are never adjusted for them. Dynamics is a
stereo-linked peak compressor on the audio thread with no lookahead (it adds
no delay) and no automatic makeup; its gain reduction holds while stems are
late and starts from none when the separation restarts. Stems that are late
for a block fade out over the guard `F` (2 ms) and the delayed source plays
unchanged until they catch up (`fallback`), then fade back in over 20 ms
(50 ms while a stem's compressor plays). A compressor changes neither `F`
nor `D`.

**Residual and isolation.** The residual `r = delay_D(x) − Σ_k s_k` (what no
stem carries: content above the model's band and separation error) has its
own gain and mute and adds `(g_r − 1) · r`. Muted together with some stems,
the output is exactly the other stems' `Σ P_k(s_k)`. `fallback` chooses what
plays while the stems are missing (late, warming up or stopped): the
delayed source (`dry`, the default) or silence (`silence`, so muted
material never comes back; the output then fades with the remix,
`w · (delay_D(x) + Δ)`). Only `fallback` decides this: a muted residual
with `dry` still plays the source while the stems are missing. A
measurement or a retirement plays the source again (a 20 ms ramp). More
than 5 % of a
10 s window played that way counts one overload for the runtime guard
(below). During a
measurement the stage plays neutral with `D` unchanged (delay changes wait
until it ends) and the measurement's mute applies after it, so it lands on
time.

**Delay `D`.** One minimal delay, the same for every model, layout,
precision and mix: `D = Q + W + lag + F + post`, where `Q` is the graph
quantum the stage receives, `W` the extra worker time (0, or `Q` once the
runtime guard added it), `lag` the model's own lag (its hop and alignment),
`F` the miss guard (2 ms) and `post` the resampler's lookahead when the
source rate is not the model's (44.1 kHz or 48 kHz times a power of two;
other rates do not reach the stage). The worker's deadline is `Q + W` per
quantum (`deadline_ms`). `D` counts in `latency_ms` and in the clock delay
players compensate for (as the alignment delay does), not in
`filter_latency_ms`, and drains budget it. Edits to the stems' mix (gain,
mute, EQ, stereo, dynamics, residual) never change `D`; six stems follow
the same rule. `Q` follows the blocks the stage receives: the first block
at a rate (or after the configured quantum changed) sets it, down or up
from the configured quantum, and a later, larger block grows it (another
client forced a larger quantum, or varispeed), both rounded up to 32
frames. `Q` holds across stream starts and resumes at the same rate, so
varispeed's jitter grows it once per stage and rate. Turning stems on or off, a
model, precision, quantum or rate change, a step of the runtime guard or a
grown block switches the delay under a 5 ms fade (at once when nothing
audible plays): a longer delay leaves a gap of the difference, a shorter one
skips ahead.

**Run first.** A model plays as soon as it is chosen: there is no timing
check, no first-use check and no admission per layout. The runtime guard on
the control side watches the stage instead. A worker that stops (an error,
a panic) or returns non-finite or blown-up stems (any sample above 32 in
magnitude) turns the stage off (`error`, with the reason) and the output
fades to the delayed source. Sustained misses (one overload, above) step
the separation up, one step per overload: one thread to split threads where
the model and the cores allow it, then one more quantum of worker time
(`W = Q`), then off (`overloaded`, "too slow for this computer").
`status.stems.adjusted` says what the guard changed. Each step reloads or
retimes the stage like a model change. A stage the guard turned off stays
off until `set_stems` with `retry` (Retry), which starts again at the
floor; turning stems on again or choosing another model, layout or
precision starts over too. Mix edits leave it off. A load that failed is
not tried again until then either.

**Crash marker.** While a model loads or plays, the stage keeps
`stems/.active.json` in the data folder (the model and layout). Turning
stems off, a model that failed or was turned off by the guard, and a clean
engine stop remove it. Found at start-up, it means the engine stopped
unexpectedly with that model in use: the engine does not load it (`error`
says why) until `set_stems` with `retry`, turning stems off and on, or
another model, layout or precision, and logs it. Mix edits leave it held.

**Engines and precision.** A native tensor model (`stage1: r45` bundled, or
`r48` bundled or imported from a native tier folder) runs at full precision on
one worker. An explicit `efficient` request reports the override in
`engine.reason`. Both layouts have a 128-frame hop at 44.1 kHz. Small and
Medium align at 128 frames (2.9 ms). Quality uses seven future hops and aligns
at 1,024 frames (23.2 ms), before resampling, the host queue and the output
buffer. R48 produces six stems and folds guitar and piano into Other for
four-stem playback. R45 uses the learned aggregate as Other in four-stem
playback. R45 models with secondary masks also support six stems by subtracting
guitar and piano from that aggregate. The residual stays separate. Multiple
complete hops already in the same block may run together without waiting for
future input.

An ONNX first stage runs on one of two engines with
the same delay: tract (the reference runtime for ONNX) or the native
engine (`native`: Audivane's own forward pass of the bundled architecture,
x86-64 with AVX2 and FMA). A model runs natively when it is split graphs
whose specialists each match one of the supported specialist structures
(operators, wiring, attributes, constants and which node reads each
learned weight; new weights or widths of the same code match, whatever
stem a specialist was trained for) and whose merge makes the residual stem
(the input one hop back minus the specialists' stems, summed in order, or
the residual of the first stems with each later one then taken away),
whether bundled or imported. The structures are the bundled model's three
specialists and a guitar and piano pair (one specialist with two mask head
sets, each mask smoothly bounded in magnitude, making two stems) on a
1024-point carrier, or on a 2048-point carrier taking the other
specialists' global states as context. Any number of
specialists runs, each stem at most once: the stems are the specialists'
in manifest order (a pair's two in its order), then the residual.
Otherwise it runs on tract and `status.stems.engine.reason` says why. `precision` applies to the native
engine: `full` (32-bit weights) or `efficient` (8-bit weights with one
scale per output column, about 3x less CPU); `auto` (the default) runs
`efficient`. Tract always runs `full`. The parity of the native engine
against tract and the timing of every plan run in the release tests on the
real model, not on the user's machine. A change of precision reloads the
model and swaps it in like a model change.

**Threads.** The native engine and tract start on one thread, except a split
model on tract, which starts on one thread per specialist (three for the
bundled model) when the machine has that many cores plus 3 and the cores
beside the audio thread, the master's workers and the followers' threads
and workers allow it. The runtime guard's split step moves the native
engine (or a split model on tract) to one thread per specialist under the
same condition. A stage turned on while outputs play never takes a
follower's worker (that would reopen it); followers make room for the
stage's threads (the most a load may choose while it loads) when they next
sync (engine start or a config apply).

New configurations start with six stems and the stage off. A saved `four`
selection persists. Older `stems` objects without a `layout` use four stems.

**Config** (`EngineConfig.stems: StemsConfig`, `ipc/stems.rs`, omitted when
default): `enabled`, `model` (an installed model's id), `layout` (`four` or
`six`), `precision` (`auto`, `full` or `efficient`), banks `four` and
`six` (`{stem: StemControl}`, neutral stems omitted). `StemControl` is
`gain_db` (−24 to 6: down to a guide level), `muted`, `eq` (up to 4 `Band`s, 20 Hz to 20 kHz, Q 0.1
to 10, band gain −12 to 12 dB) and optional `stereo` (`StemStereo`, omitted
when absent): `width` (side gain 0 to 2, 1 unchanged), `width_shape` (`flat`
or `above_bass`) with `width_corner_hz` (200 to 2000), `pan` (−1 left to 1
right, a constant-power balance: +3 dB on the near side at the end) and
`crossfeed` (`none` by default, `bs2b_default`, `bs2b_chu_moy`,
`bs2b_jan_meier` or `linkwitz`: the chain crossfeed's filters and level
match), and optional `dynamics` (`StemDynamics`, omitted when absent):
`enabled` (default true; off keeps the settings and plays the stem
unchanged), `threshold_db` (−60 to 0 dBFS, default −18), `ratio` (1 to 20,
default 3), `attack_ms` (0.1 to 200, default 10) and `release_ms` (5 to 2000,
default 150), time constants of the gain reduction in dB, `knee_db` (soft
knee width 0 to 24, default 6) and `makeup_db` (0 to 24). A row is stored
unless it is neutral without dynamics (a bypassed compressor keeps its row).
Two more fields: `residual` (a `StemControl` with gain and mute only;
omitted when neutral) and `fallback` (`dry` or `silence`). Stems are not part
of presets. Solo is a client shortcut that writes mutes.
A saved `mode` from an older version is ignored.

**Live call (`set_stems`):** `enabled`, `model` (`""` for none),
`layout`, `precision`, `bank` (which bank `controls` and `reset` edit; default the
layout's), `controls` (replaces the listed stems' whole controls, so a client
editing one field sends the others as they are), `reset`
(the bank back to neutral first), `residual`, `fallback` and `retry`
(`true`: load again a stage the guard turned off, a failed one or one the
crash marker held back; not saved, the Retry button and `avdsp ctl stems
retry` send it); all optional, `null` rejected. Unknown fields (an older
client's `practice` or `mode`) are ignored. Never rebuilds the chains.
Loading a model runs in the background (`loading`). Enabling without a
model is refused. Returns
`StemsStatus`; persists like varispeed.

**Models.** `list_stems_models` returns `StemsModelInfo[]`. Read-only bundled
models appear first, followed by user imports. **Audivane Stems 1.0** bundles
all three R48 tiers; choose a model with `set_stems` and its `model` ID.

| ID | Desktop name | Folder | Architecture |
|---|---|---|---|
| `bundled-stems` | Audivane Stems 1.0 Small | `small/` | R48BZS |
| `bundled-stems-medium` | Audivane Stems 1.0 Medium | `medium/` | R48BZ |
| `bundled-stems-quality` | Audivane Stems 1.0 Quality | `quality/` | R48B |

All three support four and six stems. Small keeps the original bundled ID and
is the first choice when enabling Stems without a saved model. A missing or
invalid tier folder appears with an `error` without disabling the other
installed models. Selecting a different model loads it on a worker and retains
the mix.

The bundle root is `/usr/share/audivane-dsp/stems` on Linux and inside the
AppImage, `stems` beside the engine in an AppImage user install, or
`<install folder>\stems` on Windows. Set `AUDIVANE_STEMS_BUNDLED_DIR` to
override it for development. Each
[native tier](../../crates/stems/examples/tensor_check.md) folder holds
`SHA256SUMS`, `model.json` and `weights.bin`. The engine checks both files at
load and requires the exact tensor layout. A custom bundle without `quality/`
still lists Small and Medium, and a single flat bundle retains `bundled-stems`
for legacy ONNX, version 1 (R45 family), or version 2 (R48) models. The
`bundled-` prefix is reserved for bundled models.

**Importing models.** `import_stems_model {path}` imports one absolute folder
in the background (progress and result in `status.stems.import`, one import at
a time) and replies `{"import": n}` (a per-daemon-instance number from 1,
carried as `n` by every `StemsImport` variant). Checking the one-import slot
comes before the memory gate: a running import answers "a model import is
already running".

The importer accepts either a single native tier folder or an ONNX model
folder:

- **Native tier folder (Audivane Stems 1.0 / R48):** one folder containing
  `model.json` (up to 64 KiB), `weights.bin` (up to 36 MiB) and `SHA256SUMS`
  (up to 4 MiB, listing exactly `model.json` and `weights.bin`). Pass one tier
  folder per import, not a parent folder holding multiple tiers. Local import
  reads only those three files through plain folders (links anywhere on the
  path are refused and nothing is executed); web gateway uploads accept only
  those three files in the upload set (the web UI filters the chosen folder
  down to them). The importer checks available
  memory against the three file sizes, copies them into staging, verifies
  `SHA256SUMS` against `model.json` and `weights.bin`, requires an R48
  (version 2) export, checks every tensor name, shape, and value by
  constructing `TensorEngine` without running inference, assigns a
  content-hashed `r48-<24 hex>` ID, writes `stems-model.json` with a pinned
  `native_r48_sums` entry (so an ONNX manifest cannot request the native
  loader), and renames the folder into `stems/<id>`. Each catalog read and load
  re-checks `SHA256SUMS` against `native_r48_sums` along with `model.json` and
  `weights.bin` sizes and hashes; loads run on one worker at full precision.
  Legacy version 1 (R45) native models remain bundled-only.
- **ONNX model folder:** an Audivane stems manifest (`stems-model.json`) or a
  stems package (`independent.json`, optional `split/split.json`, optional
  `partition.onnx`). Before reading any graph the engine makes a cheap early
  check from the graph files' metadata: it estimates the import at twice the
  graph bytes plus 16 MiB and the loaded model at three times the graph bytes
  plus 16 MiB (rounded up from measurements on the reference ONNX model, 47 MB
  of graphs: loaded peak 135.5 MB at Full precision). The web gateway's
  upload-start check applies the same early estimate to the declared `.onnx`
  sizes. The import's real bound is the per-graph gate inside `check_into`:
  before each graph is decoded, `wire::check` walks its encoding and returns
  its actual decoded cost; that cost is added to the costs of the graphs
  decoded so far, the raw bytes of the largest graph for the copy and the
  loaded-model estimate. The wire walk's own limit of four times the file plus
  64 MiB is only a refusal cap for a hostile graph, not the memory estimate.
  After the shape check the final gate checks the actual decoded total, copy,
  loaded model, state and activation sizes together. Either refusal uses the
  same message and compares the total with three quarters of the memory the
  system reports available (Linux `/proc/meminfo` `MemAvailable`, Windows
  `GlobalMemoryStatusEx().ullAvailPhys`), keeping the last quarter as a safety
  margin. The refusal message says how much is needed and how much is
  available. Only the ONNX graphs the description names are read and copied;
  nothing in the folder is executed. Every file is reached through plain
  folders (a link anywhere on its path is refused) and the bytes hashed are the
  bytes installed. Before a graph is decoded its encoding is walked: counts of
  nodes, attributes, tensors and dimensions are capped and the decoded size
  must stay within four times the file plus 64 MB. Each graph is then parsed
  and checked before the runtime sees it: size limits, the standard operator
  domain and an operator allowlist, opsets 13 to 21, no external data,
  functions or subgraphs, static float shapes (the partition's dynamic frame
  count is fixed to one), stored tensors whose declared size matches their
  data, a statically inferred shape for every computed tensor within 1 GB each
  (rechecked on the runtime's own shapes before it optimizes), and the state
  and merge wiring against the description. A specialist makes the stem it is
  named after, or the stems `split.json` lists for it under `stems`
  (`{"guitar_piano": ["guitar", "piano"]}`; the manifest records them per
  specialist). A specialist may also take other specialists' states as they
  enter the same hop, listed under `context` by their input names
  (`{"guitar_piano": ["drums_global_hidden", ...]}`, recorded as the
  specialist's `context`): graph inputs after its own states, zeros after a
  reset. The import works out the stems, the specialists and the channels from
  the description and the graphs, and reports (in the progress step and the
  log) whether the native engine runs the model and, if not, why. A model whose
  first stage makes more than four stems, or guitar or piano, plays the `six`
  layout directly (its `layouts` lists only `six`); a four-stem model with a
  partition plays both.

Nothing runs the model during import: it installs under the data folder
(`stems/<id>`, ID derived from the installed files' hashes) and plays at once
under the runtime guard. ONNX graph files may be up to 2 GB and a model up to
4 GB. The import runs in the daemon on a background thread. Older imports whose
manifests carry timing results load as they are (the results are ignored). Each
load re-checks sizes and, for imports, hashes. `remove_stems_model {id}`
removes an imported model (native or ONNX) and is refused for the currently
selected model and for bundled models.

**Status (`Status.stems: StemsStatus | null`):** `state` (`off`, `loading`,
`warming`, `active`, `fallback`, `overloaded`, `error`, `idle`), `latency_ms`
(`D`), `deadline_ms`, `adjusted` (what the runtime guard changed, if anything), `engine` (what runs now:
`kind` `native` or `tract`, `precision` `full` or `efficient`, `threads`,
and `reason` when it is not what the setting asks for or the native engine
does not run; absent while none runs), `misses`, `fallback_ms`, `resets`,
worker timing (`hop_ms_p99`, `hop_ms_max`, `cpu_share`), `peak_db`,
`silent_fallback` (missing stems play silence now: `fallback` is `silence`), `gain_reduction_db` (each
stem with active dynamics: its largest gain
reduction since the last status, dB), `error` (also why the guard turned the
stage off or the crash marker held it back) and `import`.

**CLI:** `avdsp ctl stems` (status), `on`, `off`, `model <id|none>`,
`precision auto|full|efficient`, `layout four|six`, `set <stem> [--gain dB] [--mute|--unmute]`, `residual [--gain dB]
[--mute|--unmute]`, `fallback dry|silence`,
`eq-add <stem> --freq Hz [--gain dB] [--q Q] [--kind]`, `eq-clear <stem>`,
`stereo <stem> [--width %] [--shape flat|above-bass] [--corner-hz Hz] [--pan
%] [--crossfeed none|bs2b-default|bs2b-chu-moy|bs2b-jan-meier|linkwitz]
[--reset]` (other settings kept), `dynamics <stem> [--threshold dB] [--ratio
R] [--attack-ms ms] [--release-ms ms] [--knee dB] [--makeup dB] [--on|--off]
[--reset]` (other settings kept; `--reset` alone removes it), `reset`, `retry`, `models`, `import <folder>`, `remove <id>`.

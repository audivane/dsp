# Daemon control plane

This note explains how the `audivane-dsp` daemon implements the types in
[the protocol IPC module](../crates/protocol/src/ipc) and why it makes some
of its control decisions. The daemon reaches the platform audio backend and
DSP through `crates/daemon/src/api.rs::Engine`. A mock engine exercises the
control plane.

```
avdsp ctl  ──unix socket──▶  control::ipc ──▶ control::service ──▶ Engine
                                  │                 │
                                  │                 ├── control::config   (persist, /proc devices)
                                  │                 ├── control::persist  (coalesced writer)
                                  │                 ├── control::presets  (preset files)
                                  │                 ├── control::graph    (PipeWire)
                                  │                 └── control::mpris    (D-Bus)
                                  └── Events: meters @30 Hz; status/streams/now_playing/config/presets/devices on change
```

| Area | Reference |
| --- | --- |
| IPC and storage | [Socket](#socket), [config](#config-file), [presets](#presets), [user service](#systemd-user-unit) |
| Devices and routing | [Devices](#devices), [rate policy](#rate-policy), [PipeWire](#pipewire-watcher-and-routing), [followers](control-plane/multi-device.md#multi-device-output), [room calibration](control-plane/calibration.md#room-calibration-bundles), [uploads](control-plane/calibration.md#uploads) |
| Signal path | [Chain and stage config](control-plane/chain.md#chain-wire-shapes-eq--convolution), [Harmonics / Circuit Lab](control-plane/harmonics.md#harmonics) ([custom circuits](control-plane/harmonics.md#custom-circuits)), [stems](control-plane/stems.md#stems), [volume](#volume-balance-and-mute), [passthrough](#passthrough-status), [output format](#output-format-and-dither), [limiter](#post-volume-limiter), [varispeed](#varispeed) |
| Filters and analysis | [EQ](#eq-layout), [filter designs](#filter-designs), [upsampler response](#upsampler-response), [spectrum](#spectrum), [measurement](control-plane/calibration.md#measurement) |
| Runtime status | [Meters](#meters), [device and rate fields](#status-device-and-rate-fields), [DSP overload](control-plane/overload.md#dsp-overload), [A/B and self-test](#ab-self-test-and-device-release) |

## Socket

The [IPC module](../crates/daemon/src/control/ipc) separates connection I/O,
request dispatch, slow calls and the event pump. Config storage and
validation live in [`control/config/`](../crates/daemon/src/control/config),
and bundle preparation and installation live in
[`control/calibration/`](../crates/daemon/src/control/calibration).

- Path: `--socket`, else `$AUDIVANE_DSP_SOCKET`, else
  the platform default in [`platform::paths`](../crates/platform/src/paths.rs).
  Linux uses `$XDG_RUNTIME_DIR/audivane-dsp.sock` or
  `/tmp/audivane-dsp-<uid>.sock` and mode `0600`. Windows uses
  `%LOCALAPPDATA%\Audivane\DSP\audivane-dsp.sock` with profile and temp
  fallbacks. The default socket directory grants access to the current user
  and SYSTEM. The daemon rejects paths beyond 107 bytes (`sun_path`).
  The daemon, CLI and desktop treat empty `AUDIVANE_DSP_SOCKET` and
  `XDG_RUNTIME_DIR` values as unset. An explicit `--socket` takes precedence.
- A stale socket (nothing answers a `status` probe within 300 ms) is removed; a
  live daemon makes a new one refuse to start. The probe comes first, before the
  config is read or the device opened, so a second copy started by hand exits
  with "Audivane DSP is already running (systemctl --user status audivane-dsp)"
  instead of contending for the device.
- Newline-delimited JSON, one object per line, cap **1 MiB**; an over-long line
  is a `PARSE` error and the connection is closed (no resynchronisation). Error
  codes are the `RpcError` constants in `ipc/envelope.rs`, including
  `STALE_INSTANCE`/`STALE_REVISION` from `set_volume_guarded` and `SUPERSEDED`
  below. `status.version` is the engine's package version; the app restarts the
  older side after an upgrade and `avdsp upgrade` waits for the two to match.
- Browsers on the home network reach the engine through the web gateway
  (`audivane-web`), a separate user service that is a client of this socket
  like the desktop app. Its HTTP, WebSocket and admin socket interface is in
  [web-gateway.md](web-gateway.md).
- `subscribe` takes any subset of `meters`, `status`, `streams`, `now_playing`,
  `config`, `presets`, `spectrum`, `devices`. A snapshot of the change-driven
  topics follows the reply, then meters at 30 Hz and the rest only on change.
  When only `dsp_load`, `latency_ms` or `rt_load_max` change, the daemon sends
  the latest `status` at most once per second. Other status changes include
  current readings on the next pump tick. A connection's outbound queue holds
  256 lines, so a client that stops reading is disconnected instead of stalling
  the daemon.
- `config` events carry the whole `EngineConfig` after any change from any
  client (preset load/save included); `presets` events carry the whole list (as
  `list_presets`); both use generation counters, so a new subscriber may see one
  duplicate. `devices` events carry `DeviceInfo[]` when a card comes or goes or
  the configured device changes. `status` subscribers also get `overload`
  (`OverloadReport`) per DSP overload fallback ("DSP overload").
- Requests are answered in order on their connection, except the slow read-only
  calls below; clients may pipeline and must match replies by `id`. `shutdown`
  replies first, waits ~20 ms, then stops the daemon.
- Calls that design a filter reply once the engine accepts the built chain.
  The current chain plays during construction. There is no build limit.
  On a stable DSP output, targeted filter edits, `load_preset`,
  `blank_preset`, `set_ab` rebuilds and
  `set_config` changes limited to master processing build one at a time.
  Use another connection for volume, balance, mute, A/B selection, `status`
  and `get_config` during a build. Reads show the previous filters and the
  latest live controls until acceptance. Changes that reopen the output or
  change routing, sink policy, bypass, varispeed or calibration still
  serialize writes during apply.
- A staged edit can return `STALE_REVISION` if the configuration, negotiated
  playback format, rate plan or fallback changes before acceptance. The
  daemon discards the candidate. Read the current state and reconsider the
  edit before resubmitting it. Replaying a whole config can overwrite a
  newer edit. Live level and side changes carry into the swap.
- Slow read-only calls (`harmonics_readout`, `harmonics_spectrum`,
  `harmonics_stock_curve_gain`, `harmonics_custom_import`,
  `upsampler_response`, `conv_response`) run on a worker per connection and
  method, so later calls answer without waiting and may overtake their replies,
  while each still sees every call sent before it. Per connection and method one
  runs and one waits: a newer call answers the waiting one at once with
  `SUPERSEDED` and replaces it. A newer `harmonics_custom_import` also stops
  the running one, which answers `SUPERSEDED`. Replies of one method keep
  their order; calls already sent are answered after the client half-closes.

## Config file

`$XDG_CONFIG_HOME/audivane-dsp/config.json` (override `--config`), written
atomically: temp file in the same directory, `fsync`, `rename`, directory
`fsync` (best effort). The file is `{ "version": 2, "config": { ... } }`.

- A bare `EngineConfig` (no envelope) is accepted, so hand-written files keep
  working. Unknown fields are ignored at both levels, a newer version is read
  with a warning, and a file that is not valid JSON or fails validation is moved
  to `config.json.corrupt-<unix-seconds>` with the defaults used (logged): old
  content is never silently discarded.
- Version 1 configs use the current Harmonics schema. Compatible graphs and
  fits load as saved. The daemon logs and drops an unreadable or invalid
  Harmonics graph or override, keeps the other settings, and saves the usable
  config on a best-effort basis. An A/B patch whose Harmonics override was
  dropped inherits the main chain's Harmonics. A follower whose override was
  dropped plays without Harmonics. Presets with unreadable Harmonics are
  skipped with a warning and left on disk.
- Defaults are `EngineConfig::default` in `ipc/config.rs` (quantum 256, rates 44.1k to
  192k at 48 kHz, formats `S32, S24, S24_3, S16`, `device_lost` `pause`,
  `channel_workers` on, `convolution_safety` 12 dB (20 dB for a measured
  binaural crossfeed) and 20 Hz).
- `quantum` sets the target buffer duration in frames at 48 kHz. It accepts
  powers of two from 32 through 8192. At each graph rate the engine requests
  the power of two closest in time, rounding ties up and using the same
  frame bounds. Fresh configurations request 256 frames at 44.1 and 48 kHz
  and 512 at 88.2 and 96 kHz. Saved values retain their 48 kHz units.
  Older partial configurations without this field still deserialize to 1024.
- On Linux, `alsa_periods` sets the main output buffer depth. Standard requests
  three periods (also the default when omitted). Low latency requests two.
  Extra outputs retain their own buffering. The daemon accepts only 2 and 3.
  A single `set_config` can change both the processing block and depth, with
  one device reopen. Use a larger block for heavy processing or if a
  256-frame block limits Varispeed to 1×. See the live `speed_limit` for the
  negotiated device and graph.
- `channel_workers` runs the per-channel stages after the stereo image stage
  (EQ, convolution, upsampler, harmonics) on a thread per channel, with
  the same output bit for bit. A change rebuilds the chain. Enabled
  followers get their own workers in config order when cores are free, and
  reopen when their allocation changes. Followers prime inline and use a
  worker only while it has real-time priority. A lane still held by a late
  worker can mute the chain until it returns; a lane that panics poisons its
  chain, which the engine rebuilds automatically off the audio thread, stopping
  after three failed rebuilds unless it played for 60 s without another panic
  and reporting it in status and the log
  ([architecture.md](architecture.md#channel-workers)).
- `stage_overlap_frames` defaults to 0 (off). Set 64 through 8192 source
  frames to opt into overlapping upsampling and Harmonics on a compatible
  stereo main DSP chain. `status.stage_overlap` gives the request, the
  state of the running route (`off`, `unavailable` or `active`), and the
  extra delay as `delay_out_frames`. The delay counts in `latency_ms` and
  `filter_latency_ms` and is zero when overlap is inactive. During a live
  edit, the applied delay reflects the chain playing at that moment.
  ([architecture.md](architecture.md#stage-overlap)).
- An empty `device` is filled with the first `/proc/asound/pcm` playback device
  that is not HDMI (`Loopback` only as a last resort). Nothing is opened just to
  pick a default.
- **Validation** (`control::config::validate`) is shared by every mutation, file
  loads included, and holds each field's range and cross-field rule (EQ bands,
  the per-stage ranges, IR files and convolution length, A/B sides, volume,
  balance, varispeed, the upsampler rules below). A rejected edit changes
  nothing and names the rule.
- Upsampler `target` is a `RateTarget` (`crates/protocol/src/upsampling.rs`). Direct
  fractional conversion limits both reduced ratio terms to 4096. An FFT
  primary and a fractional bridge can also reach 1.536 and 3.072 MHz from
  44.1 kHz and 3.072 MHz from 88.2 kHz.
  Above 768 kHz the ladder uses the four high output
  rates and requires the DAC to report support for the selected rate.
- Wire shape: `UpsamplerConfig` and `FilterDesign`, each field documented in
  `crates/protocol/src/{upsampling,design}.rs`. The upsampler has no headroom of its
  own; `preset` and `design` are mutually exclusive, and with
  neither the engine runs `"recommended"`.
- Upsampler validation (`validate_upsampler`, also applied to an explicit
  `upsampler_response` config):
  - Lengths are checked at the largest integer ratio the target reaches, and at
    each rate of `rate.allowed_rates` for fractional and decimating ratios (at
    the measured `source_rate` for `upsampler_response`); the error names the
    rate and suggests removing it.
  - Every range is enforced, and building may use at most the design workspace
    (`status.limits.design_workspace_bytes`, also `max_kernel_taps`). The hard
    limits are the 8 388 608 output-tap ceiling, the 1 048 576-tap grid kernel
    cap and 800 M multiply-adds per second per channel (counted with the
    pipelines that can run at once: 2 during a swap, 4 with A/B); a refusal names
    the binding limit.
  - A `passband_end_hz` that does not fit the band at some rate falls back to
    `passband_end` there (`check_design` notes it); `preserve_samples` needs
    linear phase, a `fraction` cutoff of 1.0 and an output rate at or above the
    input.
  - At fractional and decimating ratios only single-kernel presets run (not
    `cascade_*`, the interpolators or `block_fft*`), some presets are integer
    only, `cascade_*` needs ratios of factors 2 and 3 and `block_fft*`
    power-of-two ratios; every integer ratio above ×1 must be one the preset
    supports.
  - A `tunable_cascade` design (`TunableCascade`) lists ×2 stages, input side
    first, one per doubling: it runs only at the power-of-two ratio its row
    count gives (1 row at ×2 to 6 rows at ×64), never at a fractional,
    decimating or other integer ratio. A row is `fixed` (`stage`: any
    `CascadeStage`), `kaiser` (`phase` `linear` or `minimum`, at most 1,023
    taps), `elliptic` or `inverse_chebyshev` (`order` 2 to 32, `ripple_db`
    0.001 to 0.1: peak to peak, or the loss at the passband end). Every
    adjustable row takes `passband_end` 0.5 to 0.98 of its own stage's input
    Nyquist, `stop_db` 60 to 140 from there to the stage's output Nyquist,
    and an optional `passband_end_hz` (1,000 to 750,000) that applies where
    it comes to 0.02 to 0.98 of that Nyquist (`check_design` notes the
    rates where it does not). Unknown fields (a stage factor, raw
    coefficients) are refused. Rows that are all the same `fixed` recipe are
    that `cascade_*` preset at the ratio and play bit for bit. Other lists
    are designed and checked off the audio thread (each stage's bands, the
    whole cascade's passband within 0.25 dB through its lowest pass edge,
    its images from the source Nyquist on at least as deep as its weakest
    row asks, or a warning below 60 dB with fixed rows, the safety gate,
    quiet within 65,536 frames per unit of ratio). A list whose checks fail
    at a rate it can land on (a `rate.allowed_rates` rate whose output, at
    the list's ratio, is an output rate) is refused; no config holds one.
    The checks run on worker threads, once per list and rate, before a
    change takes the control lock, so a cold design does not hold up other
    edits; the verdict, a refusal too, is kept for the config check, the
    rate masks, admission and the build.
  - A `match_output` budget resolves from the output bits and dither, capped at
    the 24-bit equivalent, against chain A's output (A/B shares chain A's) and
    capped to the negotiated container; an explicit `{"db": N}` may ask for more.
  - Validation covers every ratio the engine can build the target at, so a
    rational pair whose design fails or is over the limits is left off the ladder
    instead of failing the config; a graph rate outside `ALLOWED_RATES` is not
    covered (a failure there is a chain error at stream start). Designs are
    cached per process, and failure is an error, never a worse filter.
- Chain B is **materialised from chain A before validation** on every edit, so a
  chain A change never fails because of side B: a patch is re-applied and a full
  chain B has its upsampler target and limiter realigned. `ab set` with
  a differing full chain is realigned rather than rejected (an `AbStatus` plus
  `notes`); a stale chain B in the file is normalized with a warning, not treated
  as corrupt.
- `active_preset` and `active_part_presets` record the active preset names
  (`PresetState`, `PartPresetState`); they are config, not preset content.
- **Targeted setters.** `set_config` replaces the whole config, so a client copy
  read before another client's change writes the old value back (an app editing
  the output format right after `avdsp ctl volume --ceiling -20` would put
  the old ceiling back). Every edit has its own call that changes only its
  field (`set_output`, `set_formats`, `set_rate`, `set_device`, `set_eq`,
  `set_upsampler`, `set_dsp_enabled` and the rest); `set_config` stays for
  whole-file replacement.

### Keep DACs awake

On Linux, `outputs.keep_dac_awake` defaults to `false`. Set it with
`set_keep_dac_awake` and `{"enabled": true}`, or in the Output view beside
DAC format. The setting is stored in engine config and applies live. When
playback stops, the main DAC and configured followers play out their tails,
then feed exact zero samples at their last negotiated rates. The first open
uses the effective default rate. An idle preference change takes effect at
the next playback unless it invalidates the current landing. PipeWire can
idle while the DACs keep running. A later track that needs a different rate
can still require the DAC to relock. Some DACs also mute on digital silence.

While the setting is enabled, `release_device` yields the master and
followers, and returns after their PCM handles close. A higher-priority
ReserveDevice1 request for a follower yields that card, and a request for
the master yields the group. Released cards stay yielded through hotplug
and config edits until `acquire_device`. Idle PCM wakeups and USB traffic
can raise power use. The setting has no effect on the Windows backend.

### Browser output lead

Only the wasm browser output driver (`io-web`) supports `set_lead_mode`; other
daemons answer `BAD_STATE`. The browser UI's Device page exposes it beside the
browser output settings and keeps the choice in browser storage, reapplying a
non-default choice after the engine reconnects. `{"mode": "live"}` is 60 ms,
`{"mode": "safe"}` is 200 ms, and `{"mode": "render_ahead", "ms": N}` sets an
explicit render-ahead lead capped at 120 s and a 256 MB ring. Changing the mode
forces the driver to close and reopen the browser output ring at the new depth
(the engine's output request is bumped so an open in flight is superseded).
Live and Safe grow their effective lead by jitter on repeated worklet underruns
(10 ms per detected underrun, up to 120 ms and 250 ms respectively). Render
ahead and any deep lead wait for the ring to fill to the lead before the
worklet starts consuming; `PlayerState.buffering` is true with
`bufferingProgress` from 0 to 1 while it fills.

### Rate policy

Shape and field meanings: `RatePolicy` in `ipc/config.rs`. What matters beyond it:

- `follow_source` switches the graph to the playing stream's native rate, mapped
  to the nearest allowed rate at or above it, else the closest. Off: the graph
  stays at `default_rate`. `conflict` applies only while it is on (apps on
  Audivane Direct always decide); the rule and its timing are in
  [architecture.md](architecture.md#sample-rate-and-clock).
- `allowed_rates` may be any of 44.1k, 48k, 88.2k, 96k, 176.4k, 192k, 352.8k,
  384k, 705.6k and 768k; the default list stops at 192k, so 352.8k and up are
  explicit (e.g. to let DXD reach the DAC unresampled). Every edit and the file
  are normalized first: sorted, no duplicates, and a `default_rate` not in the
  list moves to the nearest allowed rate (same family first, then the closest,
  48 kHz on a tie), so turning the default off never fails. An empty list is
  rejected.
- What reaches PipeWire is the **effective** set: these rates restricted to what
  the open device plays (`Status.effective_rates`, "Device capabilities"); a
  stream at another rate is resampled by PipeWire into the graph rate.
- `bypass_resampler` picks who converts for Direct and DSP off ("The engine
  bypass resampler"). Native rates pass through at ×1. On
  Windows there is no PipeWire: `"engine"` converts where it can, and
  `"pipewire"` means native rates only, refusing any other rate with a reason
  (see [Windows rates](#windows-rates)).

#### Device capabilities

The device is probed on every open (start, device switch, re-acquire after a
release; not on rate switches), on the handle it is about to configure, so
nothing is opened twice and a held device is never `EBUSY`, and it is left
unconfigured. `DeviceCapabilities` documents what is kept, including ALSA's
significant bits, which are informational only.

- A graph rate `r` is playable when the device takes `r × k` in one of
  `formats` for some `k` on the ratio fallback ladder, from the wanted upsampling
  ratio down to 1 (halving powers of two, otherwise minus one); a fractional or
  decimating ratio's ladder is that ratio, then 1, and `max_rate_any` tries its
  rule's choice first, then the other families, then 1.
- Every ladder skips the ratios a configured chain cannot be built for (an
  integer-only preset at a fractional ratio, a design over the rational cost
  limit with the config's pipelines), on either A/B side, at every output rate
  the driver probes. A config change that changes those pairs (a preset change,
  A/B on or off) reopens the device when the running pair is no longer buildable
  or a fresh open would pick another ratio.
- With a device probe, `set_config` and every config edit reject a `{"rate": R}`
  target the open device does not play in one of the configured `formats` (empty:
  the driver's preference); without one (no device yet, or another device
  configured) anything else valid passes.
- If no allowed rate is playable the open falls back to every playable rate of
  the engine's full list (44.1k..768k), and if that is empty too it fails with an
  error naming the parameter the device rejects and what it does take.
- **Audivane Direct never runs the DSP chain** (bit-perfect, ×1), so it runs the
  graph only at `Status.direct_rates`, and when none is native and none can be
  converted it cannot play on the device: routing a stream to it puts the engine
  in `error`. DSP off plays ×1 bypass on the DSP sink the same way; only the DSP
  sink with DSP on runs the chain.

#### The engine bypass resampler

With `rate.bypass_resampler: "engine"` (the default), Direct and DSP off at a
graph rate `G` the DAC does not play natively keep the graph at `G`, and the
engine converts it to the native rate `O` PipeWire's move would have picked: the
configured allowed rate the DAC plays at or above `G` (the next higher), else the
closest. The conversion is a fixed ratio `O/G` (160/147 for 44.1 → 48 kHz) on the
direct polyphase path. How the landing is decided, and how the converted rates
are added to each sink, is in
[architecture.md](architecture.md#sample-rate-and-clock).

- **The design** is the app's Recommended one (Kaiser band, flat to 20 kHz,
  linear phase), fixed, one pipeline, no A/B. The chain is the upsampler, the
  digital volume and dither to `chain.output`; EQ, convolution and the other
  stages never run there.
- **The bypass mask.** A pair `G → O` is used only when that design builds for it
  within the rational length and cost limits
  (`control::config::bypass_buildable_rate_pairs`). Otherwise, and without a
  device probe, Direct and DSP off behave exactly as with `"pipewire"`.
- **Falling back and switches.** A pair whose chain failed to build, or is still
  building, is held back: the open lands at a native rate (PipeWire resamples)
  before anything resumes, and the pair comes back once the chain is built.
  Nothing plays silence meanwhile, and `Status.bypass_resampler.reason` says what
  happened. A DSP toggle at the same ratio swaps the chains without a reopen (the
  outgoing chain plays while the incoming one warms up, then they crossfade); a
  different ratio reopens, as does a switch between Direct and the DSP sink.
- **Bit-perfect.** A native rate is never converted. The converted path reports
  `upsampling` or `rate_conversion` and `dsp_active` in `passthrough`; a stream
  PipeWire still resamples keeps `resampled`.

#### Opens and rate moves

- On open the ratio is the first ladder step the device takes, with the first of
  `formats` it takes at that rate. There is no "nearest rate" fallback: the DAC
  runs at exactly graph rate × ratio, fed at exactly the output rate (the period
  arithmetic is in [architecture.md](architecture.md#rational-resampling)).
- A move PipeWire does not follow fails the open 3 s after its first attempt with
  a plain error naming both rates, the engine is in `error` and `passthrough`
  reports `no_output`; the DSP path keeps working and a landing that arrives
  later plays again. A failed reopen never sticks: a route or graph-rate change
  makes the engine retry, so a playable path recovers without a config apply.
- A config change alone (e.g. a new filter length) never reopens the device when
  it already fell back to a smaller ratio for the same request; an edit of the
  upsampler target, DSP on/off or the rate pairs the chain can run reopens only
  when a fresh open would land on another ratio, and a new device, format list,
  quantum or ALSA depth always reopens. ALSA errors say which parameter the device rejected and
  what it supports.
- Both sinks express the target as `node.latency = frames/graph_rate`.
  PipeWire or another client can negotiate a different duration. The ALSA
  period request uses the target on rate changes, and the driver paces the
  running graph to its negotiated quantum. A same-rate mismatch alone
  keeps the device open. `status.quantum` reports graph frames at
  `status.graph_rate`, with an estimate before negotiation. Filter latency
  follows the chain's block size and any active stage overlap.
- During Linux playback, `status.alsa_buffer` reports the negotiated
  `period_frames` and `buffer_frames` at `output_rate`. Devices may round
  either request. The driver samples delay before writing, so the steady
  queue is roughly capacity less one period. The status bar already counts
  that delay. Never add the graph cycle to `latency_ms` a second time.
  With live data, Device estimates alternative settings from the remaining
  measured delay, adjusting for block-dependent stages where known. The
  device offset, A/B alignment, CPU fallback and worker scheduling can change
  on reopen. Without live data, the menu estimates only the requested queue.

### Deferred writes

`config.json` is written by `control::persist` on a dedicated thread, not in the
request that changed the config:

- a change is queued and the reply is sent immediately (live EQ dragging at
  ~30 `set_eq`/s costs one small write, not thirty);
- at most one write per **300 ms**; a queued change is never held longer than
  **2 s** (from the first change of a burst);
- `shutdown` (IPC, SIGTERM/SIGINT and normal exit all end in `Daemon::shutdown`)
  writes whatever is still queued and waits for it, so a crash loses at most the
  last couple of seconds of config edits;
- writes stay atomic (temp file + fsync + rename + directory fsync).

A failing write cannot fail the mutation that queued it (the reply is already
gone). It is logged at error level, remembered, and reported as `Status.error`
when the engine has no error of its own; the next successful write clears it.
Preset files are *not* deferred: saving a preset is an explicit user action and
is written synchronously before the reply.

## Presets

`control::presets` stores parts of chain A's signal path as `Preset` files in
`presets/` **next to `config.json`**, so `--config PATH` moves the config and the
presets together; a page's preset lives in `presets/<part>/`. Each page of the
app has its own presets, holding that page's part only (the output-side pages
share one); global presets hold any set of parts. `Preset` and `PresetPart` in
`ipc/presets.rs` document the fields and what each part covers.

- One file per preset, written atomically and synchronously. A file holds only
  its parts' chain keys; keys it leaves out read as defaults and are never
  applied. A global preset without `parts` holds every part; saving with every
  part ticked writes no `parts`. A page's preset has `part`, and its directory
  (`presets/<part>/`) is authoritative. Unreadable files are logged and skipped.
- Names are trimmed, 1 to 64 characters, no control characters. The file name is
  a slug (lowercase ascii, digits, `-`); the `name` field is authoritative, so two
  names with the same slug get distinct files, and names are unique per directory.
- Loading applies the preset's parts to chain A and leaves the others exactly as
  they are. Device, formats, routing, rate policy, varispeed, A/B and the active
  names are machine settings. The room calibration's convolution item stays
  through a preset load and is never saved into a preset ("Room calibration
  bundles").
- `Status.preset` and `Status.part_presets` report the active presets; `modified`
  is chain A ≠ the saved preset **on the parts it holds**. The service caches
  them, so status never reads the preset directory. Loading a global preset
  clears the pages' active names of the parts it holds; the other pages keep
  theirs.

Every preset call takes an optional `part`: absent = the global presets. Reply
types are `PresetInfo` and `Preset` in `ipc/presets.rs`; beyond those:

- Errors: `INVALID_PARAMS` for an unknown `get_preset` or an empty `parts`,
  `BAD_STATE` when `save_preset` would overwrite without `overwrite` and for a
  `rename_preset` name collision.
- `load_preset` and `blank_preset` realign chain B and commit the active
  names with the chain. A global load clears `active_part_presets` for the
  parts it holds. `delete_preset` clears the name it held.
- If a client saves, imports, renames or deletes a preset during a staged
  load or blank, the pending call returns `STALE_REVISION`, even for an
  overwrite under the same name. This check also runs before falling back
  to a full apply. The daemon leaves concurrent level changes in place and
  does not retry the edit.
- `PresetInfo.bands` and `convolution` count only the parts a preset holds.
- `import_apo` parses the text with `dsp-core`'s `eq_apo` into an EQ preset and
  does not load it.

`avdsp ctl preset` covers all of them; `list_devices` and `assign_devices` are
described under "Devices".

A/B: the app's side B from a preset is chain A with the preset's parts applied
(a full chain, `AbB::Chain`), so a partial preset compares only what it holds.

## Devices

`list_devices` (and `avdsp ctl devices`) enumerate **playback** devices from
`/proc/asound/pcm`, with card ids from `/proc/asound/cards`; nothing is opened to
enumerate (`DeviceInfo` has the shape). `active` marks the configured device
(`hw:0,0`, `hw:CARD=USB`, `hw:CARD=USB,DEV=0` and the short forms all match) and
capture-only PCMs are skipped. `index` is the card's number now, so a stored
`hw:2,0` names the same device. `suffix` tells identical models apart (`serial`
when the card reports one, else the USB port chain without shared hubs).

On Windows the list is the active render endpoints except Audivane's own
inputs. `id` is the endpoint ID (`{0.0.0.00000000}.{guid}`), `name` its
friendly name, and `active` marks only an exact ID. Endpoint IDs match in any
case of their hex digits. A friendly name names an endpoint only when exactly
one active endpoint has it; two outputs with the same name are told apart by
ID. Clients compare devices the same way, never by name alone.

### Output channels

The engine plays two channels. A playback device with more (an interface that
plays 8 channels only, an HDMI output) opens at the **smallest channel count it
takes that holds the output pair and plays**: 2 when it has a stereo mode and the
pair is the first two, else the next count it offers. Channel count comes before
format and ratio: an open tries the narrowest count that holds the pair with the
configured formats and the whole ratio ladder before a wider one, also for a
follower (which probes its device on its first open and reuses that probe,
reporting the engine rates it plays in its status). A mono device is refused.

- `output_channels: [l, r]` (config, master; left out: `[0, 1]`): the device
  channels, from 0, the left and right play on, two different ones below 64;
  `[0, 1]` is stored as no setting. It belongs to the device: `set_device` with
  another device and no `output_channels` goes back to the first two; with the
  same device it is kept.
- `outputs.followers[].output_channels` (same shape): a follower's own pair, set
  with `set_follower` (`[0, 1]` resets it).
- Changing a pair reopens that device (the master, or only the follower), and an
  edit is checked against the count its own pair opens at; `status.device_caps`
  shows the count and rates of the pair in use.
- **Refused:** a pair naming one channel twice or a channel ≥ 64, at any edit; a
  pair past the device's channels, at the edit when the count is known
  (`status.device_caps.channels_max`, the follower's `device_channels_max`), else
  at the open, as an open error (the master's `status.error`, the follower's
  `error`, state `lost`).
- **Measurement and calibration use the engine's channels.** A `measure_play`
  route's `channel` is the engine's channel (0 left, 1 right): it plays on
  `output_channels[channel]` of that device. A bundle's `matrix[].out` (and a
  convolution `MatrixEntry.out`) is the chain's output channel, landing on that
  device's pair the same way; nothing in a bundle names device channels.

Card numbers depend on boot order, so the daemon names devices by card id: the
device it picks on first run is `hw:CARD=<id>,DEV=<n>`, and a numeric
`hw:<card>,<dev>[,<sub>]` in the config is rewritten to the card-id form (and
saved) at start-up while that device exists.

### Identical DACs

Two DACs of one model without USB serial numbers get card ids in probe order
(`USB`, `USB_1`), and a replug or a reboot can swap them. So the master and each
follower also record the USB device they are (`device_identity` next to `device`,
`identity` in each follower; USB cards only, set by the daemon, and
`DeviceIdentity` documents the fields). At start-up (before the engine opens
anything), whenever the cards change (twice a second) and after any edit of the
outputs' devices, the daemon finds each identity among the cards present:

- the only card of its model, for the only output of that model: that card,
  whatever its id;
- otherwise by serial, else by port; one output left over with one card of its
  model left over: that card (it moved ports, its `port` is updated).

An output found on a card with another id is renamed to it, logged, applied and
saved, and a loaded calibration's follower parts follow their follower. An
unplugged output whose id another card took waits under the id ALSA gives the next
card of its model, each output's card id being pinned while the engine looks for
it, so a name that now belongs to the other DAC is never opened in between. When
identical DACs without serials both moved ports, nothing is guessed: those
outputs stay closed and `status.unresolved_devices` lists them; `assign_devices`
settles all outputs at once, each taking the identity of the card it now names
(and `set_device`, `set_follower` or `set_config` records it the same way). A
calibration bundle's follower `device` resolves to the follower configured under
that id when it is loaded, and follows that follower's renames after.

**Device gone: the sinks stay.** When the configured device is not there, the
engine keeps both sinks in the graph on its own clock (see `waiting_for_device`
and "Waiting for the device" in
[architecture.md](architecture.md#playback-modes-and-reopens)), `status.state` is
`error` and `status.error` says `USB is not connected.` (the card name of a
`hw:CARD=…` id, else the id). What the music does is `device_lost`:

- `pause` (default): when the device goes while something plays through Audivane
  (the engine was `playing` up to 3 s before it started waiting), the daemon sends
  `Pause` to the MPRIS players that report `Playing` and play through Audivane,
  matching by the stream's or a parent process, or a sandboxed player's bus name.
  Players playing elsewhere keep playing; without the graph watcher every playing
  player is paused. Nothing is resumed, and a start-up without the device pauses
  nothing.
- `keep_playing`: nothing is paused.

A device that is there but fails to open after a loss is retried (1 s, doubling
to 30 s, `status.error` carrying the error with `(retrying)`), and
`list_devices`, `get_config` and `set_config` work while waiting, so another
device can be picked; a device change opens the new one at once.

`release_device` (or a ReserveDevice1 request) ends the wait: status no longer
says it waits, and `acquire_device` opens the device from scratch. A successful
acquire ends it as well.

**Device present but failing at start-up.** The daemon still starts and answers
on its socket with a stand-in engine: `status.state` is `error` and
`status.error` says `Cannot open output device ...: <ALSA error>`. `list_devices`,
`get_config` and `set_config` work; DSP calls that need the engine (`self_test`,
`ab_select`, `acquire_device`) fail with `BAD_STATE` and the same text. The
daemon replaces itself with a fresh copy (same arguments, same PID) once
`set_config` (or `set_device`) names another device that exists; the failing
device is not retried in a loop. The stand-in has no sinks.

**Audio thread ended.** When the engine's audio thread stops for a reason a
reopen cannot handle, the daemon replaces itself with a fresh copy within a
second (after 5 s when the device is still present). Clients see the socket close
and reconnect.

**PipeWire connection lost (Linux).** The engine keeps its control socket
open and sets `status.pipewire_reconnecting`. The app shows **Waiting for
PipeWire**. The graph watcher and the sink driver reconnect independently,
retrying from 250 ms up to 5 s between attempts. If the sink driver loses its
connection, the engine stops the master PCM and keeps it reserved. Followers
mute until they have a new master stream to lock to. Once both sinks are
registered again, the graph watcher takes the configured system default or
reapplies the app rules. Audio resumes as players reconnect and send audio.

`release_device` and ReserveDevice1 release requests still give the DAC back
and cancel automatic playback recovery. Once PipeWire is back, use
`acquire_device` to take the device again. Shutdown cancels retries. Dead
connections skip the PipeWire teardown acknowledgement. The settings and
default-sink journals are kept when a restore could not be acknowledged.
The settings journal records the PipeWire server cookie so a new server
keeps its own initial clock settings. Within one server the journal recovers
only values still owned by the old connection. The default-sink journal is
recovered once WirePlumber's default metadata has been read, even when
system-default routing is disabled. If a reconnect reaches a live server but
times out registering both sinks, the partial session tears down and attempts
to restore clock policy before the reconnect error is returned.

[PipeWire recovery check](../DEV.md#pipewire-recovery-check).

## Volume, balance, and mute

- Persisted in `EngineConfig.volume` (`VolumeConfig` in `ipc/volume.rs`). Validation:
  `volume_db` `-120..=0`, `balance_db` `±24`, `max_volume_db`
  and `guard.stream_max_db` `-120..=0`, `guard.max_rise_db_per_s` `0..=1000`
  (default 6). A `volume_db` above `max_volume_db` is stored as the ceiling,
  from any edit and the config file.
- **The level belongs to `set_volume`.** `set_config` ignores the incoming
  `volume_db`, `balance_db` and `muted`, keeps the live ones and does not
  validate them; other volume settings apply, and a lower ceiling still lowers
  the level. This includes changes made on another connection while the
  filters build. The accepted config persists the updated levels.
- `set_volume` (`Call::SetVolume`) sets those three absolutely, validates,
  persists, returns the `VolumeStatus`.
- `set_volume_guarded` (`Call::SetVolumeGuarded`): compare-and-set, only present
  fields change, none only checks. Foreign `if_instance` gives
  `STALE_INSTANCE` (3), stale `if_revision` `STALE_REVISION` (4), nothing
  changes. The check and write share the level lock. A separate method so an
  older daemon refuses it instead of applying it unconditionally; clients treat
  that as stale and never fall back to `set_volume`. Both methods cap an
  above-ceiling request and log it as blocked.
- `Status.volume` is a `VolumeStatus` (`ipc/volume.rs`): `volume_db` the knob after the
  ceiling, `software_db` the digital gain (the knob), `hardware_muted` (left
  out when false) that the master DAC's own playback switch was off at its
  last open, so nothing plays until it is turned on in the system mixer.
  `amp_clip_db` is the master volume at which the playing chain's
  Harmonics amp starts to clip (the selected A/B side's, its level gain
  counted: a side cut 3 dB clips 3 dB higher; moved up by the learned
  virtual DAC headroom `h`: with the volume `digital` only when it sits in
  the top `h` dB of travel, where the knob cannot cover it, and always with
  the volume at a pot or a device's pot, where it is a cut that stays; none
  with the volume after the path), for
  the slider's marker:
  informational, nothing stops the volume there. The engine measures it in
  the background by driving both channels of a copy of the path at the
  negotiated output rate. The cache distinguishes the wiring, rate and
  channel count. An edit or rate change invalidates pending results.
  Output compensation alone leaves the marker in place. The marker is
  absent without such an amp, until measured, at or above `max_db`
  (the ceiling), and while a blind test runs.
  Known limitation: the guarded check and the
  engine's apply are not one step, so a change landing between them (a few
  ms) can let a stale write through. Without `instance` and `revision` clients
  must not write the volume.
- **The volume is software, always:** `f64`, before the quantizer, on DSP,
  Direct and bypass. Where it sits in the chain:
  - Harmonics playing: where `volume_position` puts it (default at the
    Source point, the virtual DAC at the Harmonics entry), so the knob drives
    the stages after it (an amp distorts more and clips as it goes up); with
    `after_harmonics`, at the end of the chain.
  - Otherwise: at the end of the chain, before the limiter.
  The knob ramps its linear gain over 10 ms (a raised cosine inside
  Harmonics, the chain's gain ramp elsewhere). A Harmonics stage that has
  played nothing yet takes a new level at once; a chain whose knob was never
  given plays silence. Balance and mute are always at the end, ramped, on
  every path (Direct and bypass included); digital silence stays exact
  zeros, so a DAC's auto-mute sees it. Direct and bypass dither a non-unity
  digital gain below 32 bits.
- **One volume value.** Only the ceiling limits the volume. Every part of
  the engine that follows it (each chain's learned headroom, the A/B sides'
  offsets and meter, Harmonics Live, the followers, readouts) sees the
  same level, the one that plays.
- **The engine never writes a DAC's mixer.** No volume, mute or switch
  write on open, release, device switch, shutdown or a crash: each DAC
  stays at whatever level it was last given. The engine only reads the
  master DAC's playback switch when it opens the device, for
  `hardware_muted`. The one writer is the user's hardware slider below.
- **Hardware volume** (`get_hardware_volume`, `set_hardware_volume`,
  `step_hardware_volume`,
  `avdsp ctl hw-volume`; Linux): a plain mixer slider per DAC, read and
  written on the connection thread, never the audio thread. The mixer is
  its own ALSA interface, so it works whether or not Audivane holds the
  PCM. `get_hardware_volume` returns one `HardwareVolume`
  (`ipc/volume.rs`) per card: the master's first, then the followers' in
  config order; outputs on one card share one entry (`outputs`), addressed
  by its first (`device`). Each has `available`, else a one-line `reason`
  (no usable volume element, not a card, not connected, awaiting device
  assignment, a mixer error),
  and the element (`control`, the same one the old trim used: `Master`,
  `PCM`, `Headphone`, `Speaker`, else the card's only one), its audible
  range `min_db`..`max_db` (a mute step at the bottom is left out) and
  `level_db`, its quietest channel. `set_hardware_volume {device,
  card_token, level_db}` takes the master's or a follower's device (another device is
  `INVALID_PARAMS`), clamps to the range, rounds down to a card step (a
  raise never lands above the level asked for), never writes the mute step
  or the playback switch, sets every channel, and replies with the card
  read back (`BAD_STATE` with the reason when the write fails).
  `step_hardware_volume {device, card_token, up}` moves one audible
  hardware dB step from the card's quietest channel and has the same
  reply. Both writes require the opaque `card_token` from the mixer row.
  A token for a previous assignment is rejected with `BAD_STATE`.
  The current device identity and pin are checked at the mixer before each operation,
  including a write that waited for the previous one. Per card one write
  runs at a time. Calls that arrive meanwhile wait up to 2 s for the batch
  to finish, with only the newest pending change applied. All replies carry
  the final readback and a write that was replaced by a different change
  has `superseded: true`. Nothing is stored or restored: no write on start,
  open, release or a device switch. Independent of the software volume
  and of a follower's `follow_volume`.
- **Migration** from the older volume modes (`volume.mode`,
  `volume.hardware_db`): the knob becomes the level the old mode was heard
  at (`software`: its fixed hardware level plus the volume; the others: the
  volume), after the ceiling; the ceiling maps the same way, and a following
  output keeps its level (its `follow_ref_db` moves with the master). The
  mixer stays as it was, so nothing is heard louder (quieter where the mixer
  still holds a level of its own; turn it up in the system mixer).
- **Followers** with `follow_volume` follow the knob (see Multi-device output).
  **Ceiling:** `max_volume_db` bounds the knob; no path exceeds it.
- **Direct** is bit-exact while the digital gain is unity and unmuted. A
  non-unity gain sets `dsp_active`
  (`DspActive`), as does an active chain on the DSP sink and the bypass
  resampler while converting.

### Sink volume (`sink_volume`)

On Linux our sinks are `pw_stream`s. PipeWire's adapter applies node volume in `f32`
before the engine sees a sample.

- `ignore` (default): left alone; `passthrough` reports a `volume` break.
- `follow`: the engine owns it.
  - Every external `Props` write is answered at once with a complete write: the
    requested `channelVolumes` and `mute` shown, `softVolumes` 1, `softMute`
    false, `volume` 1 and `channelmix.max-volume` 1.0, so PipeWire passes unity
    and never above it in the cycle before. The request (loudest channel =
    volume, difference = balance, mute) goes through the ceiling and guard into
    `volume`, persisted; stream writes are not echoed back.
  - 100 % on the desktop is the ceiling (0 dB without one), both ways; the sink
    never shows above 100 %, silence is the floor, and `audivane_direct` stays
    at 100 %. A request not taken as asked is answered with the level in force,
    and changing the ceiling keeps the dB level (lowering it below lowers it).
  - `audivane_direct` is put back to 100 % at once (`direct_bit_perfect`); its
    mute is the engine mute. Both sinks carry `state.restore-props = false`.
  - Entering `follow` lowers `volume_db` to the sink being listened through
    (the DAC's, else the DSP sink) and mutes when it is muted; leaving sets both
    to 100 % once and restores `channelmix.max-volume`.

On Windows, `ignore` is the default. The Audivane endpoint sliders have
no effect on playback, and Audivane's own controls and shortcuts remain
available. With `follow`, both DSP and Direct endpoint sliders request engine
volume through the same ceiling and guard and show the same volume and mute.
100 % is the ceiling (0 dB without one). The driver forwards samples unchanged.
`status.windows_endpoints` reports
whether the engine owns the Windows virtual endpoints (`attached`) and the
most recent connection error, if any (`last_error`). The Windows DAC can be
ready while the engine is still attaching to the virtual endpoints.
`driver` says whether the Audivane driver is there, from setup's record
(`HKLM\SOFTWARE\Audivane\DriverSetup`) and the attach result:

- `{"state": "installed"}`: the driver runs. A client holding the control
  device or a contract mismatch still reads as installed; `last_error` says
  why the engine is not attached.
- `{"state": "not_installed"}`: the limited version, installed without the
  driver. Windows outputs, routing and endpoint volume are unavailable; the
  DAC output works as usual, and players play through the player outputs
  ("Audivane DSP", "Audivane Direct"), which feed the same two endpoints.
  `last_error` stays `null`.
- `{"state": "not_loaded", "reason": "..."}`: setup installed the driver but
  Windows does not run it, for example a test-signed driver after Windows
  Test Mode was turned off. Nothing is removed; `reason` says what to do.
- `{"state": "pending"}`: a driver install, update or removal finishes after
  a restart.

Engines that predate `driver` read as `installed`.

Players can also play through the player outputs ("Audivane DSP",
"Audivane Direct") in both versions; `player_outputs` is true when the engine
set them up. Four inputs share the DAC: the Windows outputs ("DSP (Audivane)",
"Direct (Audivane)") and the player outputs. One plays at a time, first come,
first served: the input that started first keeps the DAC until it has been
silent for 1.5 s (a gap between tracks keeps it), then the input that has
waited longest plays. The others are muted: the engine consumes them at their
own rate and discards the audio, so their apps keep running. `inputs` lists
the inputs with audio now:

```json
"inputs": [
  {"sink": "dsp", "source": "windows", "heard": true},
  {"sink": "direct", "source": "player", "heard": false}
]
```

`play_windows_input` with `{"sink": "direct", "source": "player"}` makes a
muted input play instead; it then keeps the DAC under the same rule. An input
with no audio is ignored. Off Windows the call fails with `BAD_STATE`. Engines
that predate these fields read as `player_outputs: false` and no inputs.

`followers_supported` says whether the engine plays extra outputs on Windows
([Windows followers](control-plane/multi-device.md#windows-followers)), and `rates` lists what each input
plays now ([Windows rates](#windows-rates)). Both are absent from older
engines.

`status.endpoint_volume_keys` is
true when Windows handles the keys through a default Audivane endpoint.
While it is true, the desktop app releases its global volume-key grabs.
`status.direct_note` reports that an active 32-bit integer Direct input is
rounded to float32 precision. An integer path to preserve those low bits
is a follow-up.

### Volume guard (`guard`)

Against an app (or the desktop) suddenly raising its stream or sink volume.

- `off`: nothing.
- `lock`: sink requests are refused (the sink shows the engine's volume, mute
  passes). Each stream is held at its settled level (1 s after its node
  appeared, or when the guard came on): a rise is written back, a fall becomes
  the new held level. Never held up against the app turning it down.
- `limit`: falls pass; rises are capped (`max_volume_db` sink, `stream_max_db`
  streams, default 0 dB) and raised at most `max_rise_db_per_s` (50 ms steps;
  0 = cap only). A starting level
  is capped, not slowed; a repeated request moves the target. `set_volume` is
  never slowed and cancels a sink rise.
- Guarded from linking to one of our sinks (node appearance time), forgotten
  when moved away. Writes at most every 50 ms per stream (a revert lands up to
  ~100 ms late); blocked-change logs at most once a second per source. `off`
  forgets every stream; a mode change holds every settled stream at its level.
  An app master `volume` of 0 is left alone, and a stream in its settle second
  is capped at `stream_max_db`.
- The guard judges `channelVolumes` × the app's master and writes only
  `channelVolumes`: balance and the master are kept, no channel above 1.0. A
  stream first seen at master 0 starts from silence, so its first rise is
  slowed too.
- Each blocked change is recorded in `Status.volume` (`blocked`/`last_blocked`).

### Stream volume (`set_stream_volume`)

`Call::SetStreamVolume { node, volume_db?, muted? }` sets one app stream's level
and/or mute by PipeWire node id. Only present fields change; with neither the
call only reports. The reply is a `StreamVolume` (`ipc/status.rs`): the playing level,
`muted`, `max_db` and, when the request was not met, `limited_by`.

- Written as the guard writes: `channelVolumes` scaled so the loudest channel
  times the app's master plays at the level, balance kept, the master never
  written, no channel above 1.0, so the app's own volume bounds the level.
  `list_streams` and `streams` show the new level at once.
- **Guard:** capped by `stream_max_db` (0 dB without one) in every mode, `off`
  included (applied at the cap, logged and recorded). Under `limit` the call is
  not slowed and a rise in progress is dropped; under `lock` the level becomes
  the held level; both settle the stream.
- **Late echoes:** the guard keeps the last 8 levels it or this call wrote per
  stream for 1 s; an older level seen again is ignored, and the newest write's
  echo clears the older ones.
- **Removal:** a node being removed is refused with `BAD_STATE`; a removal after
  the write still reports success.
- **Timeout:** 2 s; a queued request is dropped (never applied later) and the
  call fails with `IO` ("nothing was changed"); a started one is waited for.
- **Logging:** each set at debug, the settled level once at info, capped
  requests at info (once a second per stream), refusals each.
- **Errors:** `INVALID_PARAMS` (bad `volume_db`, unknown node, not
  `Stream/Output/Audio`); `BAD_STATE` (no graph, going away, not on our sinks,
  no volume reported yet, a level asked at master 0); `IO` (timeout, write).
- CLI: `avdsp ctl stream volume NODE [DB]`.

## PipeWire watcher and routing

`control::graph` runs a private PipeWire loop on its own thread. It tracks
`Stream/Output/Audio` nodes (name, binary, media name, format, `Props`), links
by registry properties, our two sinks by `node.name` with their `object.serial`,
and the `default` metadata, and publishes one comparable `Facts` value; the
event pump uses it to decide when `status`/`streams` changed.

- **System** (`RoutingMode::System`): writes `default.audio.sink` and
  `default.configured.audio.sink` as `Spa:String:JSON`
  `{"name":"audivane_dsp"}`. Both are snapshotted independently (raw or
  "absent") before the first write and persisted to
  `$XDG_RUNTIME_DIR/audivane-dsp/default-sink-restore.json` (temp, fsync,
  rename); on leaving or shutdown each is restored only while it still points
  at one of our sinks, so a user's later choice is left alone. A crashed run's
  file is repaired at the next start. Releasing the device leaves system mode
  first, and with no device the default is not asserted; acquiring re-applies
  it. A supervisor re-asserts it if WirePlumber picks another output (at most
  every 500 ms, only while the DSP sink exists) and hands it back when the sink
  disappears without a release.
- **Apps** (`RoutingMode::Apps { rules }`): writes the `default` metadata for
  the stream's subject: `target.object` (`Spa:Id`, the sink's
  **`object.serial`**) and `target.node` (registry node id);
  `SinkChoice::Default` deletes both. Rules match `application.name` or
  `application.process.binary` case-insensitively, exactly, for new and
  already-playing streams; replacing the rules first clears the old keys, so no
  stream is pinned. WirePlumber only relinks on `target.object` as the serial,
  not a `{"name": ...}` value.

The watcher touches only the streams it routes and its own two sinks.

### Windows: audio sessions

On Windows `control::graph` is the session watcher (`control::sessions`, COM
backend in `control/sessions/backend.rs`). The facts and calls are the same:

- **Streams** are the audio sessions of the render endpoints, one per process
  (its sessions grouped; the active one, else the most recently active, tells
  where it plays). `node` is a watcher-assigned id, stable while the process
  has sessions; `binary` is the executable without `.exe`, `app_name` the
  session display name (else the binary). `rate`/`channels`/`format` are the
  endpoint's shared mix format, not the app's own (Windows resamples shared
  streams before the endpoint and does not report their rate). The system
  sounds session is not listed.
- The configured `rate.default_rate` selects a stereo float32 shared format
  of 44.1 or 48 kHz on Audivane DSP and Direct. The session watcher applies
  the latest edit without waiting for idle, so existing shared clients can
  be interrupted. Exclusive clients negotiate their own formats.
  `Status.windows_shared_format` reports the requested rate and each
  endpoint's actual shared rate, format, override flag and any error.
  The watcher applies a pending rate when an endpoint becomes available.
  A format Windows changes after a verified write is shown as an override
  until the next default-rate edit, including after reconnect or daemon
  restart. Other configured rates remain available to the engine and are
  reported as unsupported for the shared default.
- **Our sinks** are the DSP and Direct render endpoints, identified by their
  KS circuits. For routing tests, `AUDIVANE_DSP_ENDPOINT` and
  `AUDIVANE_DIRECT_ENDPOINT` name stand-ins (an endpoint id or a piece of
  the friendly name). Shared format writes target the Audivane circuits.
- **System**: makes our DSP endpoint the default for the console and
  multimedia roles (`IPolicyConfig`), after saving the previous defaults to
  `%LOCALAPPDATA%\Audivane\DSP\default-endpoint-restore.json`. Each role is
  given back on leaving, at shutdown or when our endpoint goes, only while it
  still points at ours. It is taken back when something else becomes the
  default, as on Linux. A crashed run's file is applied at the next start.
- **Apps**: persists an app's endpoint (`IAudioPolicyConfigFactory`, what
  Settings' per-app device page uses; Windows keeps it per executable) for
  the console and multimedia roles. Every executable set is journaled in
  `app-routes-restore.json` next to the default file, with what it had
  before, and given back (only while still ours) when no rule or explicit
  route wants it, at shutdown, and, for an app not running then, the next time
  it plays. Rules match the display name or the executable, with or without
  `.exe`. A `route` to a sink is kept for that executable until the rules or
  the mode change.
- Both interfaces are undocumented. When the per-app one is missing, `route`
  fails with the reason, per-app mode routes system-wide instead, and
  `Status.routing_note` says so; when the default cannot be set, the note
  gives that reason.
- Changes come from device, session, session volume and endpoint volume
  notifications, plus a full look every 5 s (an exited process leaves an
  inactive session behind without one).
- Stream volumes and the volume guard use the session's simple volume (one
  level, no channel balance).
- Now playing comes from the system media transport controls: `player` is
  the app id's executable or app name, `status` as in MPRIS, no rate, bits or
  track id. On device loss (`device_lost: pause`) the players whose name
  matches a stream on our endpoints are paused, or every playing one when none
  matches.

Calls: `route { target, sink }` (reply `null`) moves one stream
(`{"node": 83}`) or every stream of an app to `"dsp"`, `"direct"` or
`"default"` (unroute). `set_routing_mode` takes `"system"` (the default) or
`{"apps": {"rules": [{"app": "name", "sink": "dsp" | "direct" | "default"}]}}`.

### Windows rates

`status.windows_endpoints.rates` lists, in Hz, the rates each Windows input
can use with the configured DAC, output pair and chain. The engine uses the
same rate selection rules when opening the DAC. The actual device period and
processing cost are checked during the open.

```json
"rates": {
  "windows_dsp": [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000],
  "windows_direct": [44100, 48000, 96000, 192000],
  "player_dsp": [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000, 705600, 768000],
  "player_direct": [48000, 96000, 192000]
}
```

- A missing `rates`, or a missing list, is unknown (not probed yet); `[]`
  means none. Engines that predate it send no `rates`.
- `windows_*` are apps on the Windows outputs ("DSP (Audivane)", "Direct
  (Audivane)"), System-wide mode only. A shared app reaches the engine at the
  Windows mix rate (`windows_shared_format`), whatever its file's rate. An
  exclusive app opens its own format, up to 384 kHz; Windows may let it open
  a rate the list lacks. In that case Audivane reports the reason in
  `status.error`. The app may still indicate playback.
- `player_*` are the player outputs, in both modes, up to 768 kHz. Players
  negotiate the format, so a rate outside the list is refused to the player.
  Player Direct is always native only.
- `windows_direct` follows `rate.bypass_resampler`: `"engine"` adds the rates
  the engine converts to one the DAC plays, `"pipewire"` lists native rates
  only.
- The lists are not limited to `rate.allowed_rates`. The stored policy still
  shapes planning, and every rate is checked against the chain and the CPU
  budget before use.

While playing, the entry with `heard: true` in `inputs` identifies the selected
source. `graph_rate` and `output_rate` give its input and output rates.

The Windows mix rate is chosen by hand (`rate.default_rate`, 44.1 or 48 kHz;
`avdsp ctl rates --default 48000`) and only applies in System-wide mode. The
engine never changes it on its own, since a change can interrupt other apps.
Its Communications role is left alone.

## Passthrough status

`control::passthrough::compute(snapshot, streams feeding the active sink, sink,
source_bits)` is pure. Breaks, in report order:

1. `NotPlaying` (no stream feeds our sink)
2. `NoOutput` (streams linked but nothing written; never `intact`)
3. `DspActive`
4. `Upsampling { ratio }` (integer > 1) or `RateConversion { graph_rate,
   output_rate }` (fractional or decimating)
5. `Varispeed { speed }` (the applied speed, unity included; always with
   `DspActive`)
6. `Volume { node, volume }` (sink first, then streams by node id; linear, 0
   when muted)
7. `Mixing { streams }`
8. `Resampled { stream_rate, graph_rate }`
9. `ChannelMix { stream_channels, sink_channels }`
10. `SourceOver24Bit` (only when the player reported more than 24 bits)
11. `Truncated { source_bits, output_bits }`

A negotiated PipeWire format is a container width, not a source precision
(`pw-play` opens a 24-bit WAV as `S32LE`), so such a stream gets a **caveat**
instead of a break: `Passthrough::caveats` carries `UnknownSourcePrecision {
format }` and `intact` stays true. Caveats are `#[serde(default)]`, never in
`broken_because`, and `avdsp ctl status` renders e.g. `source precision
unknown: S32LE container`.

`Status::source_bits` is the known depth of the one stream on the sink (none
while several mix), with the MPRIS hint used only when the playing player is
that stream's app (`passthrough::source_bits_of`). The Harmonics spectrum's
floor uses it.

`intact` means "no breaks". The output word length is the negotiated ALSA
format, not the dither target, so a 24-bit source dithered to 16 bits inside a
32-bit container is not reported as truncated.

## Output format and dither

The `OutputConfig` type in `output.rs` describes `chain.output`.
`set_output` sets chain A's quantizer. A side-B patch can set its own
`bits` and `dither`; both sides use A's output settings for filter design.
The bit target is capped at the negotiated container width.
`Status.dither_bits` reports A's effective target and `Status.dither_bits_b`
reports B's (`ab.chain_b.output.bits`) under the same cap when A/B is
configured. The device opens the
first supported format from `formats` at the selected rate, so a 24-bit
target on an S16-only device dithers to 16 bits.

`chain.output.dither` accepts the `DitherKind` variants in `output.rs` and
defaults to `tpdf`. An enabled DSP path keeps the output quantizer with all
optional stages off. The quantizer rounds to nearest with ties to even. Input
clamps and output saturations increment the clip counters. The
master DSP switch and Direct bypass the configured dither, except that the
engine bypass resampler's resample-only chain quantizes to the output section's
bits with its dither.

## MPRIS

`control::mpris` polls the session bus every 500 ms (`zbus::block_on`, no
tokio): it lists `org.mpris.MediaPlayer2.*`, reads `PlaybackStatus` and
`Metadata`, and keeps the most recently *started* `Playing` player as current.
A paused current player stays current; if it leaves the bus the next most recent
takes over, and with no history any readable player is shown. `now_playing` and
the event carry it. When the output device goes while playing and `device_lost`
is `pause`, `mpris::pause_playing` pauses the `Playing` players whose streams go
through Audivane (see "Devices").

Windows uses GSMTC and asks only unambiguously matched playing sessions on
Audivane endpoints to pause. It first tries the full application ID, then the
package family for packaged apps. For desktop apps without process identity
it matches by name. If no player pauses, the daemon logs the candidate and
playing-session counts. While the physical DAC is absent, including at startup,
the virtual driver keeps its endpoints present and discards audio at the
nominal rate. A player that ignored the pause request keeps running. The
daemon leaves paused players paused when the DAC returns.

Native format keys are not standard; accepted case-, `-` and `_`-insensitively
(integer or numeric string values):

| field | keys |
| --- | --- |
| rate | `xesam:audioSampleRate`, `audio-samplerate`, `audioSampleRate`, `samplerate`, `samplerateHz` |
| bits | `xesam:audioBitDepth`, `audio-bitdepth`, `audioBitDepth`, `bitsPerSample`, `audioBits` |

## systemd user unit

`packaging/audivane-dsp.service`: `Type=simple`, `Restart=on-failure`; the
daemon never forks (`--foreground` implied). Real-time priority comes from
**rtkit** (`MakeThreadRealtime`, which raises `RLIMIT_RTTIME` itself), so
`LimitRTPRIO` is only shown commented out; `LimitMEMLOCK=64M` covers the
buffers.

ALSA, the PipeWire socket and D-Bus keep working under `ProtectSystem=strict`,
`ProtectHome=read-only`, `ConfigurationDirectory=audivane-dsp` and
`StateDirectory=audivane-dsp` (mounted writable before the sandbox; a missing
`ReadWritePaths` directory is skipped, so a fresh install could not save), and
`ReadWritePaths=%t` (the socket, `default-sink-restore.json`); impulse responses
and EQ profiles are read-only. The rest is `RestrictAddressFamilies=AF_UNIX
AF_INET AF_INET6` and the usual `PrivateTmp`, kernel, namespace and personality
hardening.

## EQ layout

`EqProfile` is layered (`version: 2`): a global `preamp_db`, a linked section
(`bands`, switchable with `linked_enabled`) on every channel, and optional
`left` / `right` (`ChannelEq`) for channel 0 / 1. Channel 0 = preamp + linked
bands (if enabled) + `left` (if present and enabled); channel 1 likewise with
`right`; channels >= 2 get preamp and linked only. APO / AutoEQ import fills the
linked section (`Channel:` directives warn).

- Auto preamp and analytic level matching use each channel's combined response,
  tilt, `tilt_high` and tone included. Auto preamp searches from 10 Hz (or 3
  octaves below the lowest band or tilt section) to Nyquist, densely around band
  centres and tilt corners; only enabled sections count as active.
- `avdsp ctl eq`: `--section linked|left|right` on band edits,
  `eq section <...> on|off|clear`.
- Optional `tilt` (`TiltConfig`, all channels): exactly one of
  `slope_db_per_oct` (`|slope| <= 6`) or `total_db` (`|total| <= 24`), and the
  implied slope and total must both satisfy those limits. `end_hz` is clamped to
  `0.45 * fs` at build; bands must span at least 1/6 octave after clamping and
  an Hz pivot must lie inside them. `|total| < 0.001` dB is identity. `set_eq`
  designs it at the stream rate and rejects one that cannot be built.
- Optional `tilt_high` (`TiltConfig`): the treble section of a two-section tilt,
  0 dB between `tilt.end_hz` and `tilt_high.start_hz`. Whenever both are present
  (on or off), validation requires `tilt.end_hz <= tilt_high.start_hz`,
  `tilt.pivot == "end"` and `tilt_high.pivot == "start"`; each keeps the
  single-section rules (errors name `tilt_high`), they run as one cascade
  checked against the sum, and `tilt_high` needs `tilt`.
- Optional `tone` (`ToneConfig`, all channels): `bass_db` and `treble_db`
  (±6 dB, default 0; the shelves are in `eq.rs`). A knob at 0 dB adds no
  filter, so 0/0 is no `tone`. They run after every channel's bands and are not
  in any band list. APO export writes them as the last two linked filters; an
  import ending in exactly those shelves reads them back as the tone.
- `Status.eq_tilt` / `eq_tilt_b` describe the enabled tilt stage (both
  sections) in chains A and B at the current `graph_rate` (`null` when
  absent/disabled), as `TiltStatus` in `ipc/status.rs`: first enabled start, effective
  last end, one `; `-joined clamp note per clamped section, and the first error.
  Recomputed every snapshot, using the configured default rate while none is
  known; this describes the configuration, not that DSP runs. `set_eq` returns
  `null`.

## Post-volume limiter

`ChainConfig.limiter` is `LimiterConfig` (`output.rs`), default `auto_headroom` (a
stored mode is kept; only a missing `limiter` or `mode` takes the default).
`off` bypasses output limiting and automatic headroom with no look-ahead delay. Peaks above full scale clip at conversion.
`set_limiter` replaces chain A's configuration through the usual validated,
persisted edit and returns `null`. Chain B's limiter follows chain A: one shared
limiter runs after A/B mixing and level matching.

```json
{"id":1,"method":"set_limiter","params":{"mode":"auto_headroom","ceiling_dbfs":-0.5,"lookahead_ms":5.0,"release_ms":100.0}}
```

- Order: ... → harmonics → A/B mix/level match → digital volume/balance →
  limiter → quantizer/dither. All channels share one gain. Both enabled modes
  break passthrough; Direct and DSP-off bypass it. The ceiling applies to the
  `f64` samples entering the quantizer, before dither and rounding.
- Two jobs, two places. The **output limiter** runs last, on every path and
  every A/B side, always (no skipping for an amp; the
  dropped `with_amp` setting is ignored), and only keeps the DAC under its
  ceiling. The **virtual DAC headroom** (`auto_headroom`) holds a gain down for
  overs from EQ, room correction and the upsampler. Digital volume ahead of
  the virtual DAC covers the cut as it turns down. The cut applies at the end of a chain
  without Harmonics, before the limiter, at a Harmonics path's Source point
  otherwise (see "Harmonic distortion"). The limiter holds nothing learnt in
  any mode: `auto_headroom` is `limit` plus the virtual DAC headroom. Amp
  protection (Harmonics, before the amp) is the third and separate control:
  it decides whether the amp clips.
- **One owner per output.** The need lives with the output (the main output
  and each follower), not with a chain: every chain the output plays reads
  and raises the same need, so a rebuild, an edit, a volume position change,
  a preset load and A/B turning on or off keep it without copying it. It is
  learnt **before** the digital volume/balance gain, per channel, in 0.5 dB
  steps when a peak would cross the reserved ceiling (a chain's end: the
  limiter's detector, samples and the points between them; a Source point:
  its input samples against full scale). The need never decreases within a
  stream (no pumping): a stream stop (playback idle), a device reopen (at
  any rate) or an output rate change clears it, an xrun recovery does not; a pause that keeps the stream and a gapless
  track change keep it; a warming-up parallel chain does not learn.
- At a chain's end the applied cut is the largest channel need plus that
  channel's volume/balance gain (dB), floored at 0 and capped at 12 dB
  (beyond it the limiter does the rest), evaluated frame by frame on the
  volume's ramp, so lowering the volume gives it back at once and a step
  down never lifts a sample. A rising need reaches it over 10 ms; the
  limiter catches the first over meanwhile.
- **A switch never steps up.** Where a chain swap changes the rule (A/B on
  or off, a volume position change, a preset load) and the new chain would
  cut less than the one heard (a cut that stays becoming one the volume
  gives back), the new chain starts from the cut heard and falls to its own
  over 500 ms (a raised cosine), whatever the limiter mode and the A/B
  headroom (`auto` or fixed); a larger cut applies at once (with the
  swap's crossfade).
- `avdsp ctl limiter` inspects and changes it.

## Meters

`Meters` (`ipc/status.rs`) carries per-channel levels for the window since the last
report and cumulative clip counters. `peak_db` / `rms_db` are after the master
volume and before the quantizer; `chain_peak_db` is empty when no float signal
went through the chain.

- `limiter` (`LimiterStatus` in `output.rs`) is optional: `headroom_db` the virtual
  DAC headroom applied after the latest block (the cut heard: the need
  minus the volume's attenuation, floored at 0, where the volume sits
  before the virtual DAC; the whole need with a Harmonics volume at a pot,
  a device's pot or after the path; with a switch's fall in it while one
  runs), `learned_db` the output's need, before the volume,
  `gain_reduction_db` the limiter's largest attenuation of the report
  window (the virtual DAC headroom is applied before it and not counted),
  reset by each read, and `events` a running
  total since daemon start across rebuilds (reads do not clear it): steps
  of the need that pulled the level down in `auto_headroom` (a need the
  volume already covers is not an event), and limiting onsets in `limit`. Direct/bypass blocks clear `active`
  and `headroom_db`, keeping events.
- `circuit` (`CircuitMeters`) is optional, absent until a chain with a
  harmonics circuit played: running totals since daemon start, summed over
  channels (and over both sides in A/B), of solver samples `clipped` (a
  class AB output stage within 12 % of a rail, or its bounded overload
  estimate) and `fallback` (a missed or skipped solve: the bounded
  estimate near a rail, else the held sample or a short fade).

`Status.filter_latency_ms` is the filter-delay part of `latency_ms`
(upsampler, convolution, limiter); 0 on Direct or DSP off at x1, and the bypass
resampler's chain delay while it converts. At a rational ratio it is the exact
sum of the stage delays in output frames, rounded once.
`Status.conv_latency_ms` is the convolution's own delay at the graph rate (bulk
delay plus partition block; the block is in `filter_latency_ms`, the bulk delay
is not); 0 without convolution, on Direct or DSP off. With a calibration bundle
it is the master's, and in A/B the playing side's. Room convolution uses a
128-frame partition at the graph rate (2.67 ms at 48 kHz) independently of
the buffer setting. Admission prices the worst single PCM callback for
partitioned stages, including the FFT upsampler and any buffered input.
The estimate includes a 5% margin. The realized chain must fit its
negotiated period at every ratio. An edit uses a serial fade when both chains together would exceed the
callback budget. State copies share the period with the render. The fixed
partition applies to ordinary convolution and matrix paths
on the master and followers. Upsampling and measured binaural crossfeed use
their own partition schedules.

## Status: device and rate fields

All `#[serde(default)]`; the fields' shapes are in `ipc/status.rs`.

- `waiting_for_device`: the configured device is missing; `state` is `error`
  and the sinks run on the engine's clock (see "Devices").
- `unresolved_devices`: outputs held closed for identical DACs that moved ports
  (see "Identical DACs").
- `device_caps`: the last probe of the configured device, kept when it turned
  out unusable (`rates` empty then).
- `effective_rates`: graph rates offered to PipeWire; empty before the first
  open and after a failed open.
- `active_sink`: which sink feeds the DAC now.
- `direct_rates`: the native effective rates (widened to the device's own when
  none is native), plus, with `bypass_resampler: "engine"`, the rates the engine
  converts.
- `playable_rates`: every engine rate (allowed or not) the device plays with the
  current settings; one here but not in `allowed_rates` would be offered once
  allowed, one in `allowed_rates` but not here is resampled by PipeWire. On
  Windows read `windows_endpoints.rates` instead ([Windows rates](#windows-rates)).
- `bypass_resampler`: `active` while it converts, `reason` when it does not
  where it could; `null` while no device is open.
- `effective_default_rate` is `null` like `effective_rates`. `format`,
  `dither_bits` and `dither_bits_b` are `null` while no format is negotiated,
  including in `error` after a failed open or switch: status never shows the
  previous negotiation. `dither_bits_b` is also `null` when A/B is off.
- `limiter_held_db`: the same value as `meters.limiter.headroom_db`, read
  without resetting the meters.
- `normal_output`: the session default's `node.description` when it is not one
  of ours (where a stream routed to `default` plays in per-app routing); `null`
  in system-wide routing and when there is no other output.
- `routing_note`: present only when routing cannot work as configured. On
  Windows both routing mechanisms are undocumented system interfaces: when
  per-app routing is missing, per-app mode routes system-wide instead and the
  note says so; when the default output cannot be set, the note gives the
  reason.
- `ratio` / `output_rate` are what the device was opened at, so a fallback
  shows (e.g. `ratio: 1`); `rate_ratio` is output rate / graph rate, reduced.
- `rt_load_max`: peak RT load per period over the last one to two seconds.
- `varispeed`: the applied state from the audio thread (see
  [Varispeed](#varispeed)); `null` from daemons that predate it.
- `limits`: `EngineLimits` in `ipc/status.rs`, fixed for the daemon's lifetime.
  `cpu_share` is what the CPU admission check lets the upsampler take (see "DSP
  overload").

## Varispeed

Variable-speed playback (tempo and pitch together) sits before the chains, so
one stage feeds both A/B sides. It runs on the DSP sink with DSP on only;
Direct and DSP off stay bit-perfect.

**Config** (top level of `EngineConfig`, `#[serde(default)]`, off by default):
`VarispeedConfig` in `ipc/varispeed.rs`. Beyond its doc comments:

- `keep_pitch`: a key-locked time stretch takes the stage's place (same slot,
  pull contract, envelope, cap, underfeed handling and holds), at about three
  times varispeed's CPU, and holds exactly `1.0` while on. Off, tempo and pitch
  move together as on a tape machine; `chain.pitch` works on top in both.
  Transients soften beyond about ±25 %.
- `ramp_ms`: raised to the envelope's curvature-bounded minimum `T_min`
  (`≥ 20 ms`); `0` selects `T_min`.
- **Quantum rule:** small quanta down to `32` stay allowed (`32..=8192` power
  of two, enforced identically by validation and the engine). The live
  speed range depends on the negotiated period, graph quantum, ring
  allocation and RT budget. The driver publishes `speed_limit` and
  `cap_reason`. If the available graph cycles set a limit below unity,
  the driver reports `quantum_too_small` with a speed limit of 1×.
- **Budgets:** `check_varispeed_budget` runs at every allowed rate and
  buildable landing (the stage at speed 2 plus the rational chains' concurrent
  pipelines within 800 M MAC/s per channel; integer FFT upsampling not
  counted), and `set_varispeed` and same-rate chain edits also check the
  negotiated graph and in-flight swap chains. A config edit that disables
  varispeed beside a heavier chain publishes only after the stage retires.
  Keep pitch counts at the running graph rate only and exceeds the budget at
  176.4 kHz and above (fits to 96 kHz): enabling it there is refused, and a
  negotiation to such a rate keeps the request, plays at 1× and sets
  `status.varispeed.error`, cleared at a rate where it fits.

**Live call (`set_varispeed`):** changes `enabled`, `speed`, `ramp_ms` and/or
`keep_pitch` without rebuilding the chains; all optional, `null` rejected, and
every call (even `{}`) takes the normal request path. Read `status` to inspect
without side effects.

- Toggling `enabled` installs or retires the stage under a 5 ms cross-fade
  without dropping audio; a `speed` change starts a C¹ log-speed ramp from the
  applied speed and slope.
- Toggling `keep_pitch` while the stage plays cannot cross-fade (the stretch's
  delay would repeat music): the playing stage fades out over 5 ms, the other
  starts with its source faded in, and its output arrives after its delay
  (about 100 ms of gap into Keep pitch, 10 ms out of it). Followers re-sync
  once.
- Persists to `config.json` and emits `Event::Config` / `Event::Status`. Every
  `set_varispeed`, or a `set_config` that changes `varispeed`, clears any
  underfeed hold and ends an active varispeed overload step
  (`varispeed_budget`, `varispeed_unity`, `varispeed_off`); chain steps
  (`ab_off`, `reverted`, `upsampler_off`, `bypass`, `light_upsampler`) stay
  and keep the stage retired.
- A `set_config` that turns varispeed off and installs a chain that only fits
  without it holds the chain until the stage retired, at most 1 s (then it
  plays anyway, logged).

**Status (`Status.varispeed: VarispeedStatus | null`):** `VarispeedStatus` in
`ipc/varispeed.rs`; `requested` survives idle, Direct, DSP off and holds.

**Errors (`INVALID_PARAMS`, code −32602):** the speed and ramp ranges
(`varispeed.speed must be between 0.5 and 2 (got <value>)`, `varispeed.ramp_ms
must be between 0 and 10000 ms (got <value>)`) and budget refusals, which name
the rate and costs and end `... more than the 800 M budget; use a shorter
filter or a lower output rate` (`Keep pitch is not available at <rate> Hz:
...`).

## Spectrum

`spectrum` events arrive at about 10 to 20 Hz (one per analysis hop) and are
computed only while a client subscribes. The RT thread copies samples into
preallocated wait-free rings (whole frames dropped when full: no allocation, no
lock) and a non-RT thread analyses them. A drop starts the tap afresh, so a
spectrum is never computed across a gap.

`post` is the chain output before the quantizer and dither (the quantized
output on Direct and bypass paths). It is empty when the post tap has had no
analysis for 400 ms while `pre` has (its audio keeps being cut by gaps), so
`pre` is sent alone. A rate epoch on the queued samples resets the analyser:
pre-switch samples are never analysed at the new rate. Frames, bins and levels
are `Spectrum` in `ipc/analysis.rs`.

The optional `stereo` object describes the latest 4096 synchronized output
frames at the base FFT rate (normally 44.1 or 48 kHz). The worker removes
each channel's mean first. No PCM is sent.

- `correlation` is the Pearson correlation of L and R, from −1 to +1. It is
  `null` when either channel is at or below −100 dBFS RMS.
- `side_fraction` is ΣS² / (ΣM² + ΣS²), with M = L + R and S = R − L.
  Both channels silent give `null` and a blank density grid. A single active
  channel gives 0.5 and a diagonal trace.
- `density` contains 1024 byte intensities in row-major order on a 32 × 32
  grid. Positive M points up and positive S points right. Both axes use
  the same peak gain. Intensities are proportional to the square root of
  the hit count, with the busiest cell at 255.
- `epoch` is the output tap's continuity tag. Clear visual history on a
  change, including after a drop or rate switch. Clear the scope when
  `stereo` is absent or reports stop. The worker omits it without a fresh
  stereo window, including on pre-only reports and nonfinite input.

The same thread runs the tuning scan ([`detect_tuning`](control-plane/chain.md)),
independently of subscriptions, from a third ring that the RT thread fills
only while a scan listens.

## Filter designs

Two calls let the app edit a design before it is applied; neither changes the
config. `resolve_design { preset }` expands a catalogue preset (any
`FilterPreset` name or `"recommended"`) into a `FilterDesign` for "Edit as
custom", `based_on` naming it; an unknown name is `INVALID_PARAMS`.
`check_design { design, target?, source_rate? }` returns `DesignCheck` (`ipc/analysis.rs`):
field bounds and, at each rate, the ratio rules and budgets (`feasibility`), no
kernel designed, so it answers in well under a millisecond and can run as the
user types. An adjustable tunable cascade is the exception: its gates design
the list at each rate checked (kept per list and rate, so a repeat check is
fast), and each plan carries `tunable` (`TunableReport` in `design.rs`): the
achieved image depth (`image_db`, `image_hz`) and the stage that limits it
(`image_stage`), the weakest depth the rows ask for (`requested_db`,
`requested_stage`), the passband deviation and its stage, the bounded-input
peak (`bounded_peak_db`, also on the plan), delay and span, the image warning
a list with fixed rows gets (`image_warning`), pin notes and one
`TunableStageReport` per stage (its input rate, order or taps, bands and
bounded-input peak).

It checks `rate.allowed_rates`, or only `source_rate` (8000..=3072000), skipping
rates the target resolves to x1; `match_output` resolves against chain A's
output, its dither bits capped at the negotiated format. A passing design is
planned where the probed device lands each rate: `ratio` from the driver's
policy and ladder, which skips a rung it does not build at, as
`upsampler_response` resolves it. A rate the device does not offer, or one that
lands 1:1, has no plan.

`errors[].path` names the field: `design.window.beta` for a bound, `target` or
`source_rate` for the context, `design.rates` for a ratio the design does not
run at, `design.length` (`lobes`, `block`) for a budget,
`design.preserve_samples` at a decimating ratio, `design.cutoff`, `phase` or
`window` for a band, phase or attenuation it cannot keep, `design.stages` for
a tunable cascade's list and `design.stages[i].field` for one of its rows
(`design.stages[1].order`: "Stage 2 needs a higher order or a lower passband
end ..."), `design` otherwise.
No rate is checked after a bound fails; a design that builds nowhere gets one
plain refusal under its first rate's field. `notes` and `advice`/`fixes` are
`RateNote` and `DesignAdvice` in `ipc/analysis.rs`; a failing fix is not offered.

`set_upsampler`, `set_config` and `upsampler_response` name the field the same
way in a refusal (`chain.upsampler.design.length: 1,279 taps is too short ...`).

## Upsampler response

`upsampler_response` builds the real `dsp_core::upsampling::resample::Upsampler` for a
design (default: chain A's upsampler at the current graph rate, else 44.1 kHz),
pushes a full-scale impulse through it and reports the measured response; every
field is on `UpsamplerResponse` in `ipc/analysis.rs`.

- `latency_samples` is the delay the live engine adds, what
  `status.filter_latency_ms` shows for a chain with no other delayed stage. Its
  partition block is the chain's largest block at that rate, capped at 1024
  frames.
- With `preset` set, `taps` is the measured non-zero impulse span,
  `stopband_start_hz` uses a fixed -150 dB threshold, `filter_window`,
  `effective_cutoff` and `effective_kaiser_beta` carry neutral placeholders, and
  a time-varying `block_fft*` preset reports one block position. A `block_fft*`
  preset's `stopband_start_hz` is 1.1x the source Nyquist instead: its brick
  wall keeps that bin at passband level, so its own edge is not the stopband.
- `stage` (a tunable cascade's stage index, from 0) measures that stage alone,
  as the whole list from `source_rate` designs it, at the rates it runs at:
  `source_rate` in the reply is the stage's input rate (`source_rate x
  2^stage`), `ratio` is 2, `latency_samples` is its own peak plus a FIR
  stage's block buffering, `design` is the whole list and `stage` echoes the
  index. A `window` runs to the stage's output Nyquist. A stage past the
  list, or a design that is not a tunable cascade, is `INVALID_PARAMS`. The
  reply has no `plan`.
- The response is the filter's own.
  `design` and `plan` (its `DesignPlan`) are omitted at x1; `bounded_peak_db`
  needs the designed kernel, so only this reply has it (and `check_design`'s
  plans for an adjustable tunable cascade, which carry `tunable` here too). With upsampling off the
  reply is flat (`ratio 1`, impulse `[1.0]`).
- At a fractional or decimating ratio `ratio` is 0 and `rate_ratio` is the
  external ratio. The response runs to the Nyquist of the external
  prototype grid (`source_rate * rate_ratio.up`). With an FFT primary and
  bridge, the response combines the two FIRs and accounts for the samples
  retained on that grid. For presets with the -150 dB threshold, the
  staged response searches the combined response for the last lobe above
  it and refines the trailing crossing with the exact factored response.
  `latency_samples` includes the primary FIFO, FIR and bridge delay,
  rounded once in DAC frames.
- A staged `DesignPlan` reports primary grid terms and taps, with a
  `bridge` object giving the intermediate rate, reduced ratio from there
  to the DAC, taps and delay in intermediate frames. The memory and CPU
  fields cover both stages. `status.fractional_bridges` gives the active
  geometry for sides A and B, with null entries for sides without a bridge.
- Saved designs keep their configured lengths. A design that exceeds the
  direct limits can play at its saved length where the staged path fits.
  The per-rate fallback and reason still apply when the design cannot build.

## A/B, self-test and device release

- `set_ab` configures side B (or disables A/B with `null`); `AbConfig` is in
  `ipc/ab.rs`. Both chains run all the time; `ab_select` switches with a crossfade
  (default 10 ms). The reply is `AbStatus` plus optional `notes`.
  Enabling A/B starts on A. When A/B stays enabled, `set_ab` and `set_config`
  keep the latest selection, including a switch during construction.
  Disabling A/B returns to A.

**Side B.** **Patch.** `{"patch": ...}` (RFC 7386) on chain A, re-applied on
every config edit and load, so B follows later edits to A outside the patched
fields. A patch that only removes fields from a stage A lacks leaves it absent;
arrays (`convolution`, `eq.bands`) are replaced whole, a non-empty replacement
staying when A's changes (`notes` say so). **Chain.** `{"chain": ...}`, a full
chain (a stored preset), keeps its own stages and filter at A's ratio, while
`upsampler.target`, `limiter` and the whole `output` are realigned with A
(stored realigned, `notes` say so), so only a patch sets B's bits and dither.
What must match A: the upsampler target (one ratio, one device open) and the
limiter (one after the mix); the device, formats and
rate are the engine's. A patch touching those, an `output` field other than
`bits`/`dither`, `device`, `formats`, `format` or `rate`, not an object, or
inapplicable to chain A is `INVALID_PARAMS` naming the patch path, in `set_ab`
and `set_config`; the filter design may differ. A B that stops applying after a
load turns A/B off with a note rather than failing.

**Output compare.** A patch may set B's `output.bits` and `output.dither` (the
noise shaper is a dither kind), capped to the negotiated container. When they
differ from A's, the pair runs a second quantizer with B's settings, the shared
volume and limiter stay before both, and B's stages are built with A's bits and
dither so an automatic filter budget resolves the same on both sides. Two
quantized streams cannot be crossfaded, so a switch is a **hard cut** at the
**middle of the crossfade**: a frame is B's when its crossfade B weight (as it
leaves the limiter) is at least one half (with `crossfade_ms` 0, the first
frame). Both quantizers run on every block, so neither starts cold. The step is
their quantization noise plus a fixed-coefficient mode's reserved headroom. The
same bits and dither give one quantizer and an unchanged output, at no extra
CPU; the admission check charges the second one otherwise.

**Level match.** **Never boost.** A plays at `gain_a = min(0, -o)`, B at
`gain_b = gain_a + o`; the shared headroom `H` (0 to 12 dB) then cuts both
equally. Each side's level gain is static per comparison. An offset change
ramps over 50 ms.

**A side with the volume in its amp.** A side whose Harmonics path carries
the knob (see "Volume, balance, and mute") takes `knob + gain` at its volume
point, so its amp is driven by the master volume less its level gain, and
its level gain is unity in the mix; a plain side (and a Harmonics side with
the volume after its path) takes both after its chain. A Harmonics side's
loudness for the offset is its level against Harmonics off (the reference
played 30 dB down with the volume fully up, 30 dB added back), so a level
offset found at one setting holds as the volume moves; the amp's own
compression near clipping is part of the sound being compared. Every side
runs through the one output limiter, and no side takes a cut of its own: the
measured offset (never a boost) cuts the louder side at its own volume
point, the amp is driven as it would be at the matched level, and turning
the master down never raises either side.

**Shared headroom.** `H` is there for fairness: a virtual DAC's headroom, the
limiter or the quantizer must not act on one side only.
`{"mode": "fixed", "db": x}` is a fixed cut. `auto` (default) is the pair's
one virtual DAC headroom, learned from the music on each side where its
virtual DAC is and covered by the volume where it sits before the virtual
DAC (a pair with a Harmonics side whose volume sits after its Source point
cuts the whole need on both sides, whatever the volume):

- The pair's need is the output's one need (see "Limiter"), whichever side
  learns it: a plain side's output, after its level gain, feeds a peak
  detector like the chain end's (per channel, the samples and the points
  between them, 0.5 dB steps over the limiter's detector ceiling). A
  Harmonics side learns at its Source point (its input peaks,
  before the knob and its level offset; see "Harmonic distortion"), in
  every limiter mode with `auto`.
- Both sides apply the same cut: a plain side at the mix, a Harmonics side
  at its Source point. With `N_c` channel `c`'s need and `b_c` its balance
  (dB <= 0), the need as the pair applies it is `max_c(N_c + b_c)`; the cut
  `H` is that less the volume's attenuation, floored at 0 and capped at 12
  dB (lowering the volume gives it back at once), or that whole need
  whatever the volume when a Harmonics side has its volume after its
  Source point. On hot material both sides are cut alike at the top of the
  volume. When the volume sits ahead of both virtual DACs, lowering it
  enough covers the cut. `ab.headroom_db` is the cut both sides apply.
- `H` is evaluated frame by frame from the frame's level gains and digital
  volume while any of them moves, so a volume raise or an offset ramp never
  runs ahead of it. A need that rises reaches `H` over a raised-cosine ramp
  in dB over 10 ms. The output limiter handles the new peak while `H`
  rises. A fresh stream starts at 0.
- The limiter after the mix only limits (it learns nothing).
- `AbStatus.headroom_db` is the shared cut heard (both sides) after the
  pair's last block
  (live, from the audio thread; a newly installed or reset pair reports its
  own until it plays); `headroom_bound_db` is the cut each side's certified sine
  worst-case peak gain (EQ, convolution, crossfeed, upsampler, harmonics)
  would ask for at full volume, a readout only: no mode applies it (`null`
  when a built pair did not compute it: a fixed offset with a fixed
  headroom).

- **The analytic offset** integrates each side's power response over a
  20 Hz-20 kHz pink reference, K-weighted (BS.1770, as LUFS) or A-weighted,
  through every stage. A built pair uses its own stages and IRs; before a build,
  status and `ab_select` estimate from the configs (convolution by `gain_db`
  only). Both paths probe Harmonics at its post-upsampling rate and report
  probe failures. A manual offset or fixed headroom is never reported bit-perfect.
- `level` and `headroom` are `LevelMatch` and `AbHeadroom` in `ipc/ab.rs`; manual and
  measured offsets are -60 to 60 dB. `overs` counts each limiter event and
  clipped frame since the last `set_ab` or `ab_select`, fractional across the
  crossfade (an output-compare clip counts whole to its quantizer's side).

**Measured matching ("Match to this track").** `ab_measure` starts
(`{"max_seconds": 60}`), locks the running value (`{"accept": true}`) or stops
and keeps the level (`{"cancel": true}`). `INVALID_PARAMS` without A/B or with
`max_seconds` out of range; `accept` is `BAD_STATE` with nothing measured; a
start while one runs restarts it.

- The run waits until the requested pair is audible and its handover and
  any temporary attenuation ramp have finished. The meter and `accept` use
  only that pair's hops. Replacing the metered pair ends the run.
- Playback continues at the current offset; the audio thread meters both sides
  time-aligned, each as it plays (its own gains as applied: the shared cut,
  a Harmonics side's knob), less the volume and its level
  offset as they play now, and the output is unchanged. A hop during which
  the output limiter reduced the level is marked
  limited: the level heard is then not the side's level, and no offset
  matches a limited side, so such a measurement does not lock. It ends with
  `measure_error: "not locked: the output limiter was reducing the level
  ..."`. An `accept` of that measurement is `BAD_STATE` with the same
  message. When a Harmonics side carries the knob, its level gain acts
  there. The mixer follows that gain ramp through the downstream delay.
  The daemon gates the measurement blocks **on A** (absolute -70 LUFS,
  relative 10 LU) and uses the same blocks for B. The offset is A's gated
  loudness minus B's.
- **Lock rule.** At least 20 s contributing and under 0.1 dB movement (max - min)
  over the last 10 s, or `max_seconds`: the daemon writes
  `level: {"mode": "measured", ...}` (0.01 dB) and it never moves. At
  `max_seconds` without an offset (B silent) the run ends with
  `measure_error: "no match: ..."`.
- **Without a rebuild.** An edit that only changes the level to a fixed offset
  reaches the running pair as a 50 ms gain ramp.
- **Cancelled** (`measure_error: "cancelled: ..."`) by another track (a pause is
  not one), another graph or output rate, or a change to chain A or A/B except
  its level and label; A/B off ends it. An `accept` after such a change is
  `BAD_STATE`.

**Blind tests.** `ab_blind {"enabled": true}` sets a mask that is not persisted;
the app runs the test and the mask only keeps other clients from showing the
side. While set, `current` is `null` and `blind` true in every reply, `overs`
read 0, `ab_measure` cannot start (`BAD_STATE`), and the app shows no side
(`avdsp ctl` prints `hidden`). Cleared by `{"enabled": false}`, any `set_ab`,
or A/B turning off (`INVALID_PARAMS` without A/B).

- `self_test` converts 1,024 deterministic stereo frames on the audio
  thread and compares the FNV-1a hashes of the converted and expected words
  (`SelfTestResult`). The conversion test works in memory.
- `release_device` gives the DAC back to WirePlumber and idles the engine;
  `acquire_device` takes it again; both complete after the hand-off (see
  [pipewire-driver.md](pipewire-driver.md)).
- `list_streams` returns the playback streams (`StreamInfo`), as the `streams`
  event does; `volume_db` is the level `set_stream_volume` sets.

## CLI

`avdsp ctl upsample` and `avdsp ctl design resolve` / `design check`; their
`--help` lists the flags. `design check` prints each refusal, the advice, the
fixes and each rate's plan, and exits 1 when the design is refused. `status`
prints when a rate plays Recommended instead of the requested filter, and lists
the rates that do.

On Unix, `avdsp` exits successfully and quietly when a consumer closes its
standard-output pipe early, for example when piping status output to
`head`.

## Tests

How to run the daemon and IPC/CLI suites (and what they cover):
[DEV.md](../DEV.md#build-and-test).

The Linux rig’s simulated stall and unplug hooks require the daemon's
opt-in `pipewire-test-faults` build feature, which enables the matching
`audivane-io-pw` feature. The engine pause hooks used by daemon unit tests are
compiled only under `cfg(test)`.

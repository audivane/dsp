# Daemon control plane

This note explains how the `audivane-dsp` daemon implements the types in
[the protocol IPC module](../crates/protocol/src/ipc) and why it makes some
of its control decisions. The daemon reaches the engine (ALSA, PipeWire and
DSP) through `crates/daemon/src/api.rs::Engine`, so a mock engine can exercise
the control plane.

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
| Devices and routing | [Devices](#devices), [rate policy](#rate-policy), [PipeWire](#pipewire-watcher-and-routing), [followers](#multi-device-output), [room calibration](#room-calibration-bundles) |
| Signal path | [Chain and stage config](#chain-wire-shapes-eq--convolution), [volume](#volume-balance-and-mute), [passthrough](#passthrough-status), [output format](#output-format-and-dither), [limiter](#post-volume-limiter), [varispeed](#varispeed) |
| Filters and analysis | [EQ](#eq-layout), [filter designs](#filter-designs), [upsampler response](#upsampler-response), [spectrum](#spectrum), [measurement](#measurement) |
| Runtime status | [Meters](#meters), [device and rate fields](#status-device-and-rate-fields), [DSP overload](#dsp-overload), [A/B and self-test](#ab-self-test-and-device-release) |

## Socket

- Path: `--socket`, else `$AUDIVANE_DSP_SOCKET`, else
  `$XDG_RUNTIME_DIR/audivane-dsp.sock`, else `/tmp/audivane-dsp-<uid>.sock`;
  longer than 107 bytes is rejected (`sun_path`). Mode `0600`.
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
- `subscribe` takes any subset of `meters`, `status`, `streams`, `now_playing`,
  `config`, `presets`, `spectrum`, `devices`. A snapshot of the change-driven
  topics follows the reply, then meters at 30 Hz and the rest only on change. A
  connection's outbound queue holds 256 lines, so a client that stops reading is
  disconnected instead of stalling the daemon.
- `config` events carry the whole `EngineConfig` after any change from any
  client (preset load/save included); `presets` events carry the whole list (as
  `list_presets`); both use generation counters, so a new subscriber may see one
  duplicate. `devices` events carry `DeviceInfo[]` when a card comes or goes or
  the configured device changes. `status` subscribers also get `overload`
  (`OverloadReport`) per DSP overload fallback ("DSP overload").
- Requests are answered in order on their connection, except the slow read-only
  calls below; clients may pipeline and must match replies by `id`. `shutdown`
  replies first, waits ~20 ms, then stops the daemon.
- A call that designs a filter (`set_upsampler`, and `set_config`,
  `load_preset`, `set_ab` when they bring a new upsampler or side-B design) is
  answered once the design is built and in place; what played before plays until
  then. There is no build limit: most take a fraction of a second, the longest
  tens of seconds. Later calls on any connection wait (changes apply one at a
  time) and builds run in order, the last staying. A client that must stay live
  uses its own connection and allows minutes before calling one lost.
- Slow read-only calls (`harmonics_readout`, `harmonics_spectrum`,
  `upsampler_response`, `conv_response`) run on a worker per connection and
  method, so later calls answer without waiting and may overtake their replies,
  while each still sees every call sent before it. Per connection and method one
  runs and one waits: a newer call answers the waiting one at once with
  `SUPERSEDED` and replaces it. Replies of one method keep their order; calls
  already sent are answered after the client half-closes.

## Config file

`$XDG_CONFIG_HOME/audivane-dsp/config.json` (override `--config`), written
atomically: temp file in the same directory, `fsync`, `rename`, directory
`fsync` (best effort). The file is `{ "version": 1, "config": { ... } }`.

- A bare `EngineConfig` (no envelope) is accepted, so hand-written files keep
  working. Unknown fields are ignored at both levels, a newer version is read
  with a warning, and a file that is not valid JSON or fails validation is moved
  to `config.json.corrupt-<unix-seconds>` with the defaults used (logged): old
  content is never silently discarded.
- Defaults are `EngineConfig::default` in `ipc/config.rs` (quantum 1024, rates 44.1k to
  192k at 48 kHz, formats `S32, S24, S24_3, S16`, `device_lost` `pause`,
  `channel_workers` on, `convolution_safety` 12 dB (20 dB for a measured
  binaural crossfeed) and 20 Hz).
- `quantum` sets the target buffer duration in frames at 48 kHz. It accepts
  powers of two from 32 through 8192. At each graph rate the engine requests
  the power of two closest in time, rounding ties up and using the same
  frame bounds. The default requests 1024 frames at 44.1 and 48 kHz, and
  2048 at 88.2 and 96 kHz. The stored value keeps its 48 kHz units.
- `channel_workers` runs the per-channel stages after the stereo image stage
  (EQ, convolution, upsampler, harmonics) on a thread per channel, with
  the same output bit for bit. A change rebuilds the chain. Enabled
  followers get their own workers in config order when cores are free, and
  reopen when their allocation changes. Followers prime inline and use a
  worker only while it has real-time priority. A lane still held by a late
  worker can mute the chain until it returns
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
- Upsampler `target` is a `RateTarget` (`crates/protocol/src/lib.rs`). Direct
  fractional conversion limits both reduced ratio terms to 4096. An FFT
  primary and a fractional bridge can also reach 1.536 and 3.072 MHz from
  44.1 kHz and 3.072 MHz from 88.2 kHz.
  Above 768 kHz the ladder uses the four high output
  rates and requires the DAC to report support for the selected rate.
- Wire shape: `UpsamplerConfig` and `FilterDesign`, each field documented in
  `crates/protocol/src/{lib,design}.rs`. The upsampler has no headroom of its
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
  bypass resampler"). A native rate always stays ×1 and bit-perfect.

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
  when a fresh open would land on another ratio, and a new device, format list or
  quantum always reopens. ALSA errors say which parameter the device rejected and
  what it supports.
- Both sinks express the target as `node.latency = frames/graph_rate`.
  PipeWire or another client can negotiate a different duration. The ALSA
  period request uses the target on rate changes, and the driver paces the
  running graph to its negotiated quantum. A same-rate mismatch alone
  keeps the device open. `status.quantum` reports graph frames at
  `status.graph_rate`, with an estimate before negotiation. Filter latency
  follows the chain's block size and any active stage overlap.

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
- `load_preset` and `blank_preset` go through the normal edit path (chain B is
  still realigned); a global load clears `active_part_presets` of the parts it
  holds, and `delete_preset` clears the name it held.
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
acquire ends it as well. `AUDIVANE_TEST_UNPLUG=<file>` makes the device count as
unplugged while the file holds `1`, for rig tests.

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
system-default routing is disabled.

#### Laptop check for PipeWire recovery

With this build installed on a laptop, start playback at a comfortable
volume in a player that reconnects to PipeWire. Enable a follower if one is
configured. Open the app and run:

```sh
avdsp ctl mode system
avdsp ctl status
wpctl status
systemctl --user show audivane-dsp.service -p MainPID
systemctl --user restart pipewire.service pipewire-pulse.service wireplumber.service
avdsp ctl status
wpctl status
systemctl --user show audivane-dsp.service -p MainPID
```

Check that the daemon PID stays the same, both Audivane sinks return, the
DSP sink is the default again, and the master and follower play. Use
`avdsp ctl streams` to find the player's app name or binary and repeat the
restart in app mode with `avdsp ctl mode apps --rule 'PLAYER=dsp'` (replace
`PLAYER` with that name). Check that the rule routes the player's new stream
and the normal default remains in place.

For a sustained outage, stop the sockets as well as the services to prevent
socket activation:

```sh
systemctl --user stop pipewire-pulse.socket pipewire.socket pipewire-pulse.service wireplumber.service pipewire.service
avdsp ctl --json status
avdsp ctl release
systemctl --user start pipewire.socket pipewire-pulse.socket pipewire.service pipewire-pulse.service wireplumber.service
avdsp ctl status
avdsp ctl acquire
```

Before release, check for `pipewire_reconnecting: true` in the JSON and
**Waiting for PipeWire** in the app. The DAC should be silent throughout
the outage. Release should succeed, with the engine still idle when
PipeWire comes back. After acquire, check playback returns. To check quit,
repeat the stop command, run `avdsp ctl shutdown`, and check
`systemctl --user is-active audivane-dsp.service` reports `inactive`. Run
the same start command to restore the audio services. With the engine
stopped, record `pw-metadata -n settings 0 clock.force-rate` and
`pw-metadata -n settings 0 clock.allowed-rates`. Start the engine with
`systemctl --user start audivane-dsp.service`, then run `avdsp ctl release`
and check both values match what you recorded.

### Chain wire shapes (EQ & convolution)

DC block, pitch, stereo image, EQ, convolution, upsampling and Harmonics can
be switched off or left out of the chain. DSP playback always applies the
output limiter, volume and output quantizer, with the configured dither.

- **Per-channel EQ (`EqProfile`):** shape in `lib.rs`: a linked section
  (`bands`, `linked_enabled`) plus optional `left`/`right` `ChannelEq`, which
  apply only to channels 0 and 1 (channels 2 and up get the preamp and the
  linked section only). Analytic A/B level matching uses the mean power
  response of left and right. See "EQ layout".
- **DC blocker (`ChainConfig.dc_block`, `set_dc_block`):** first stage, at
  the source rate before pitch and the stereo image; `null` or
  `enabled: false` is off, absent by default. Shape: `DcBlockConfig` in
  `lib.rs` (`{}` enables it at 5 Hz). `set_dc_block` updates chain A, accepts
  `null` to clear, returns `null`. Zero latency. Its worst-case peak gain is
  +7.7 dB with no gain compensation, so the limiter has to catch it. It breaks passthrough when enabled; Direct and DSP-off
  paths skip it. CLI: `avdsp ctl dc-block`.
- **Stereo image (`ChainConfig.crossfeed`, `set_crossfeed`):** stereo only
  (2 channels required when active), before the EQ: headphone crossfeed plus
  a width control. Shape: `CrossfeedConfig` in `lib.rs`. `mode` is
  `bs2b_default` (700 Hz, 4.5 dB), `bs2b_chu_moy` (700 Hz, 6.0 dB),
  `bs2b_jan_meier` (650 Hz, 9.5 dB), `bs2b_custom` (uses `cutoff_hz` and
  `feed_db`), `linkwitz` (796.4 Hz, 6.0 dB, mono-flat, 0.3 ms delay) or
  `none` (the stage runs for its width alone). Active when `enabled` and
  (`mode` is not `none` or `width` is not 1); width 1 with a crossfeed mode is
  the crossfeed alone, bit for bit, and the mid is never touched, so mono
  passes bit-exact at every width. `width` is the side gain `k`, never
  loudness-compensated (wider is louder); `width_shape: above_bass` applies
  the change above `width_corner_hz` only. A width change rebuilds the chain
  and crossfades like any other crossfeed edit.

  **Measured binaural (`mode: binaural`).** Instead of the filter model,
  four measured responses run through the convolution engine's matrix
  convolver: left speaker to left ear (`LL`), left to right (`LR`), right to
  left (`RL`) and right to right (`RR`); output left is `LL·L + RL·R`, output
  right `LR·L + RR·R`. `binaural_path` names one of:
  - a SOFA file (`SimpleFreeFieldHRIR`, `SingleRoomSRIR` or
    `MultiSpeakerBRIR`; pure-Rust HDF5 reader, contiguous and chunked/deflate
    storage), or
  - a HeSuVi 14-channel `hesuvi.wav` (channel order as HeSuVi documents it) or
    an Impulcifer 16-channel `hrir.wav`; the 14/16 counts are distinguished
    automatically and only the front left/right pair is used.

  `speaker_azimuth_deg` (default 30, each side of the centre; the left
  speaker is `+`, the right `-`) and `speaker_elevation_deg` (default 0) are
  the requested angles. For SOFA the measurement nearest each requested angle
  is used, judged by great-circle distance on the position data (a
  `MultiSpeakerBRIR` uses the two emitters nearest the angles and the
  measurement whose listener view faces front; a `SingleRoomSRIR` uses its two
  receivers as the ears, and is accepted only with exactly 2). The pick is
  refused when both speakers resolve to the same measurement (the image would
  collapse to mono) or when either misses the requested angle by more than
  15 degrees (the set has nothing like a pair of speakers there); the error
  says which. `avdsp ctl crossfeed show` reports the chosen positions, their
  distance to the request, the file's sample rate, the response length, the
  stage's level and worst case, and the loudest row's sine peak (the value the
  boost cap holds). A WAV carries no positions: the front pair is taken at
  the requested angles.

  The responses are resampled to the stream rate with `resample_ir` (the
  convolution IRs' resampler, the filter kept). One constant scales them so
  that a centred mono signal plays at the same A-weighted loudness as with
  crossfeed off: measured on the stage's centre path, 20 Hz to 20 kHz, pink
  noise, the two ears at equal weight (their mean power).
  `binaural_left_trim_db` and `binaural_right_trim_db` are independent ear
  gains, each finite and in -12..=12 dB, with a default of 0 dB. In measured
  binaural mode the gains apply after the common level and stereo width.
  They count towards frequency response, A/B level matching, and the
  time-domain peak bound. The stage adds the matrix convolver's latency (its
  base block) and IR tail to the chain's readouts. It can hand over its history
  on a chain swap when the four responses are unchanged and the copy fits the
  swap's budget (`conv_state_bytes` counts it beside the room convolution's):
  over the budget the stage starts fresh and the chain warms up for its tail
  instead, as for a room convolution. A trim edit can retain the measured
  response history within that budget. With an unchanged room convolver,
  a compatible trim edit can fade at the room input while one downstream
  chain keeps playing, including with the PP triode circuit active. The room
  IR's fade bound sets the ramp length. If the bound refuses the edit, the
  measured history does not fit the copy budget, or the room IR, measured
  response or upstream DC filter changes, the incoming room warms up for
  its tail under the ordinary swap's one-second ring cap. Compatible copied
  binaural history can also carry the EQ's state scaled by the ear gains.
  Fresh upstream EQ settles before delayed room taps have finished warming
  up. Push-pull circuit swaps warm up at silence when they need the fallback.

  A measured crossfeed is convolution, so `convolution_safety` holds it: the
  subsonic warnings apply, and a row over
  `binaural_max_boost_db` (default 20, 0..=30) is refused. Row checks include
  the common level and ear trims, with width off. That cap is its own
  because an uncompensated HRTF carries the ear's own resonance at 2.3 to
  2.5 kHz: the public sets all reach +12 dB or more after the level rule (MIT
  KEMAR +12.0, Impulcifer's demo +12.1), which the
  room cap (default 12) reads as a fault although the resonance belongs to the
  ear. The cap still catches a real one: a 1e-3 DC offset in the responses
  reads +27 dB. With headphone compensation in the chain (a later step) that
  resonance is equalised away, and the room cap applies again. The raw file's
  A-weighted ear levels are compared before trim. A difference greater than
  3 dB warns of an off-centre image, and a difference greater than 10 dB is
  refused as an invalid two-ear measurement. `avdsp ctl conv safety --binaural-max-boost-db`
  moves the cap.
  No headphone compensation is applied in this step: Impulcifer's
  `headphone-responses.wav` and similar are ignored for now.
  In the app, choose **Binaural (measured)** in **Stereo image**, select the
  response file, then apply it. SOFA speaker angles are applied with the
  file, and WAV uses the recorded front pair. **Left ear trim** and
  **Right ear trim** are available once the measured response is configured.
  The CLI accepts `avdsp ctl crossfeed binaural --file <path> [--azimuth-deg 30]
  [--elevation-deg 0] [--left-trim-db <dB>] [--right-trim-db <dB>]`.
  It stores the path as absolute.

  Known limits of the measured mode: a width change keeps the convolution
  history but resets the width's one-pole state, so the swap fades the width
  step briefly; `SingleRoomSRIR` translates by `ListenerPosition` but does not
  rotate by `ListenerView`; an HDF5 user block before the signature is not
  recognised; with a filter matrix after the crossfeed the A/B analytic
  offset uses the crossfeed's power factor without its phase into the matrix;
  and `Data.Delay` is read for the scalar, (M, R) and (M, R, E) layouts only,
  in samples unless its `Units` says seconds.

  The stage's constant gain, computed when the chain is built, keeps the
  same A-weighted loudness with crossfeed on and off for stereo pink noise at
  correlation 0.5 (within ±0.5 dB of unity). Worst-case signals still reach
  +5.6 dB over the input's peak (+4.3 dB for `bs2b_default`), and the width's
  own worst case comes on top. The stage leaves the EQ preamp alone. The
  final limiter handles remaining overs during DSP playback. Analytic A/B
  level matching includes the stage and its width, with its
  worst-case bound entering the A/B `headroom_bound_db` readout. CLI: `avdsp ctl crossfeed`;
  preset commands keep the current width.
- **Harmonic distortion (`ChainConfig.harmonics`, `set_harmonics`):** after
  the upsampler. The engine compiles the device graph for playback and
  analysis. When loading a saved configuration or preset from before device
  wiring, the daemon converts its Harmonics settings to a graph.
  `HarmonicsConfig` has `devices`, directed `edges`, `enabled` and
  `dc_block` (a stored `drive_follows_volume` is dropped on load: the master
  volume now drives the path itself). `null` or `enabled: false`
  bypasses playback. Each edge names a source device and output jack and a
  destination device and input jack. The engine follows the edges to
  determine signal order. Changing array order leaves that wiring intact.

  `source`, `amplifier`, `load_box`, `crossover`, and `load` are
  device kinds. The `volume_position` field places the knob in or after the
  path. Each device has a stable ID, a channel span `{first, count}`, and
  named input and output jacks. A stereo chassis has a
  single span with two channels. Separate monoblocks have separate spans.
  Jacks are `line` or `speaker`. Headphone outputs use speaker level. An
  input jack owns its impedance. A source's output jack sets the open-circuit
  voltage and source impedance at the digital full-scale reference.

  Playback supports one complete source-to-load path with a common channel
  span and one terminal load section. The graph format
  also describes parallel speaker sections, multiple channels and
  crossover bands. The playback planner reports these layouts as
  unsupported. The callback works from the compiled path.

  **Layers.** `ChebyshevLayer` (signed terms H2..=H9, a static curve):
  `levels_db` has 8 entries, `null` is that order off and −120 dB is a level,
  not off. At drive 0 dB and amount 1 the levels are exact for a full-scale
  sine and a sign is that harmonic's phase against a cosine input.
  `invert_even` flips every even order. With `HarmonicsTilt` each order's
  term goes through its own filter `G_k`, so harmonic `k` of a 0 dBFS sine
  at `f` reads `h_k + 20 log10
  |G_k(k f)|` dBc and the levels hold at 1 kHz; the low shelf is odd-only
  unless `low_even`, and a flat tilt is the same as none and does not mark a
  preset layer modified. An odd order's term also carries the curve's
  compression, so a full-scale fundamental's level moves a little with
  frequency (`gain_db`). Sag (`HarmonicsSag`) is rail compression: an
  envelope of the effective grid swing (the drive times `|x|`, so it follows
  the drive and the drive follow) lowers the supply rail `s` by up to
  `depth_db` at full output, and the curve becomes `s c(x/s)`: the
  small-signal gain holds, loud passages come out a little quieter and more
  distorted (the curve is driven harder; past its edge the fitted curve
  continues for now). `supply` names the supply (`solid_state`,
  `solid_state_choke`, `tube_rectifier`, `tube_rectifier_choke` fill in
  typical values; `regulated` is no sag whatever the depth); `screen`
  (`HarmonicsScreen`: `depth_db`, `attack_ms`, `release_ms`) adds a pentode's
  screen supply. Its detector follows the squared swing and its rail
  multiplies the layer's plate rail. On a layer that follows the load, the
  plate envelope follows the current that the load draws (a load above the
  tap's sags less). Bias (`HarmonicsBias`) moves the operating point, so only the
  even/odd balance shifts, never the small-signal level, and its reach is
  cut where it would raise the peak bound more than 1 dB over the curve's
  under its rail alone (`bias_limited`); `kind` is `cathode` (default: an
  envelope of the grid swing moves it, and it follows the rail) or `fixed`
  (only the sag moves it, by `depth` at the full sag); `topology` is
  `single_ended` (default: the shift adds even harmonics) or `push_pull` (a
  balanced pair shifts both halves together, so the shift moves only the odd
  harmonics; the curve's even terms, the pair's mismatch, are read unshifted
  at the same rail, so sag still moves them). Own sag and bias depths scale
  with `amount`. Each plate has its own feed by default. Set
  `shared_supply: { "donor_layer": 1, "rc_ms": 100 }` on a Chebyshev layer
  to take its B+ from another Chebyshev layer with its own supply.
  `donor_layer` is the zero-based index in config order, and `rc_ms` is the
  decoupling time constant (0.1 to 10000 ms). The tap reads the donor's
  plate voltage after its current detector and before its screen drop,
  filters the voltage with a one-pole RC, and applies it from the next
  output sample. Either signal order works. Each channel has its own
  reservoir and RC state. The receiver uses this voltage at the donor's
  scaled depth and keeps its local screen and cathode bias. Its fixed bias
  follows the tapped plate voltage. A donor at zero plate sag supplies
  steady B+. A disabled or zero-amount donor lets the receiver use its
  own supply until the donor is active. When editing the layer list, remap
  donor indices and clear taps whose donor is removed.
  Each of these RC taps represents one isolated branch from the main
  reservoir. During live edits, identifiable taps on the same donor retain
  their charge. Newly connected and ambiguous taps begin at idle.
  The live `sag_db` (plate and screen together) and `bias` are what each
  layer plays. Settled sweeps, the full-stage spectrum and A/B matching
  run the linked chain. An `after` trace retains downstream supply
  donors, and a standalone `layer` trace uses the layer's own supply.
  Long RC values lengthen the simulation used for settled readouts.
  A tilt on a dynamic layer applies under load too.
  `load_law.exponent` (−1..=1) marks the layer as the stage that drives the
  load and acts only with an enabled `output_stage` (else the layer is bit for
  bit unchanged): harmonic `k` of a quiet tone moves by about `k × exponent`
  dB per dB of load, optional `load_law.low_exponent` (−1..=1, defaults to
  `exponent`) sets the slope below nominal impedance (smoothly blended across
  `|Z| = 1`, e.g. for a triode into its transformer's primary inductance), the
  linear path is not driven, excursions past the preset's full swing into low
  loads compress smoothly rather than hard-clamping, and the layer runs on its
  own with a looser peak bound (closed-form readouts without sag or bias, and
  no live split). `load_law.oversample` (optional, default false) runs the
  load core's distortion and envelope detectors at 4× below 240 kHz,
  with the direct signal and subsequent output response at the playback
  rate. The FIR adds 78 playback frames, including to the aligned direct
  path and live tap. At 240 kHz and above, the load runs at playback rate
  to keep A/B callback cost down. The fitted pentodes' tested audible folds
  at 240 kHz stayed below −116 dBc on both loads.
  Crossover and shared plate links use the existing load path. A
  layer driven into clipping by its configured drive or volume range
  uses the clip core's own oversampling. The A/B peak estimate includes
  the additional reach of the interpolation and return filters. Automatic
  headroom uses measured playback peaks.
  `load_law.supply_gain` (optional, 0..=1) gives the fractional gain loss
  per fractional drop of the effective supply, including the screen.
  The two PP pentode systems use 0.76. Loss is applied to the load layer
  and its driven clip path while the rail is low. The quiet gain at the
  idle rail stays the same.
  `load_law.primary_cutoff` (optional, 0..=1) couples the estimated
  transformer magnetizing current into a single-ended stage's cutoff
  curve. The clip core uses the reflected load and primary inductance to
  advance cutoff on heavy bass swings.

  **Drive past 0 dB and clipping.** `drive_db` runs −40..=+24. Above 0 dB
  the layer is driven past its curve's edge and clips the way its device
  does: `clip` (`HarmonicsClip`; absent: a generic soft clip) gives each
  half its curve past the edge (`positive`/`negative`, each `ClipSide`:
  `headroom` 0..=8 in input units, `knee` 1..=32, `conduct` 0..=1 the grid
  divider's slope once the grid conducts, `onset` 0.001..=1 its knee,
  `conduct_from` where conduction starts), `device` (`generic`, `triode`,
  `pentode`, `solid_state`, `class_d`: defaults per device), `blocking`
  (`charge_ms`, `recover_ms`, 0.01..=10000: a coupling capacitor charged by
  grid current, which shifts the bias after a loud burst; optional `curves`
  (`BlockingCurves`): the device's curve around the shifted operating point,
  `shifts` 1..=16 rising in (0, 8] swings toward cutoff, `span` (0, 16] the
  tables' input range, `deltas` one table per shift, 5..=1025 equal-length
  points, each the change from the curve at rest; `load_follow` 0..=1 and
  `load_ms` 0..=10000 let the output transformer's current pull that point
  back; a balanced push-pull pair charges one capacitor per half) and
  `recovery_ms`
  (a solid-state stage's sticking). The output is the curve over the drive,
  so the volume after the stage restores the level: the gain compresses as
  the amp's does. The stage oversamples such a layer to at least 352.8 kHz
  (8x at 44.1/48 kHz, 4x at 88.2/96, 2x at 176.4/192, none above) and runs
  late by a few samples (`latency_frames`, the stage delays its other parts
  to match). A clipping layer takes the stage's whole input, however far
  past full scale, so at `amount` 1 its output holds at the device's limit
  and at `amount` a the input passes at `1 − a` (finite samples are clamped
  to ±1e6). Sag, bias and a load law go on past the edge: the curve plays
  on the sag's rail and the bias's operating point, and a load-following
  layer clips where its load sets it (a lower load clips earlier and lower,
  by the law's midband emphasis). The drive follow stops at 0 dB on every
  layer that does not clip.
  `crossover` (`HarmonicsCrossover`: `class` `a`|`ab` (default)|`b`, `law`
  `three_halves` (tubes, default)|`square` (MOSFETs)|`exponential`
  (bipolar), `idle` 0..=8 the standing current over the overlap, AB needs it
  above 0, `feedback_db` 0..=80 and `loop_hz` 1..=200000 the loop gain
  around the stage) adds the crossover distortion of a push-pull pair: worst
  at low levels, lowered by the feedback where the loop gain is high; class A
  adds none. The clipping readout (`HarmonicsReadout.clipping`, one entry per
  clipping or crossover layer: `layer`, `onset_dbfs` where it starts,
  `oversampling`, `latency_frames`) reports them. In a wired path it also
  lists each approximation layer at drive 0 dB or below that plays the
  clip core (a current fit, or an unfitted curve the wiring drives past its
  edge), with its onset at the curve's edge (`-drive_db`).

  A Layers chain can include a connected `rectified_set` block
  (`{ "kind": "rectified_set", "model": { ... } }`). Its `model` uses
  the SE triode circuit fields for the driver, driver load, interstage
  coupling, power tube, drive, rectifier and transformer. `drive_v` is
  the calibrated 1 kHz swing at the power grid for full-scale input.
  The supply supports tube and silicon rectifiers, CLC or choke input,
  optional mains frequency, winding and choke resistance, capacitance
  and choke inductance. Omitting `mains_hz` gives an averaged source.
  A resistor-loaded driver sets its plate resistor and idle decoupled rail
  voltage. The feed resistor follows from the voltage drop at quiescent
  current, with the same 10 µF decoupler as Circuit.
  The block uses the stage's selected speaker impedance and includes the
  output transformer and loaded response.
  Feed-forward layers can precede or follow the block. Any legacy RC tap
  stays on the same side of the block as its donor. Volume follows the
  block as a unit and the solver uses the standard rate family. The driver
  and power stage both use the previous B+ and return their signed
  branch current. The B+ filter can overshoot its idle voltage during
  recovery.

  `FluxLayer`: core saturation in one of two forms. Without `transformer`
  it is the record-head (current-driven) form, as the `tape` flux preset: a
  low shelf, an odd `tanh` saturator with anti-aliasing and the exact
  inverse shelf, so small signals pass flat; H3 rises about 12 dB/oct below
  the corner and 2 dB per dB of level, with no DC and no linear part. With
  `transformer` (`TransformerCore`: `material`, one of
  `non_oriented_steel`, `grain_oriented_steel` (default), `nickel50`,
  `nickel80`, `amorphous`, `nanocrystalline`; `magnetization` is
  `material` (default) or `smooth` (the tanh magnetisation of the
  push-pull triode reference); `gap` 0..=100, the air gap's
  reluctance over the iron's; `dc_bias` -0.9..=0.9 of the knee, the standing
  flux of a single-ended stage, signed against the signal (a tube's plate
  current rises as the winding's drive falls, so a single-ended stage's is
  negative and the core's H2 opposes the tube's; the shipped cores use
  -0.3); `hysteresis` 0..=4, a scale on the
  material's low-level Rayleigh loops, default 1) it is a voltage-driven
  transformer core: the flux is the source voltage's integral through the
  source impedance, `corner_hz` is the primary inductance's corner against
  it (below it the flux stops rising), and the layer adds the magnetising
  current's drop across the source impedance (`x − R_s i(Φ)`), so the
  output stage's divider and load then scale the distortion by
  `R_s ∥ Z(f)` as the circuit does (into a speaker's impedance peaks too:
  a linked core's flux follows the loaded primary, its response to the
  core's own current included). Linked, the layer's small-signal response
  is 1 (the stage applies the primary inductance); unlinked it is a
  winding of its own, its output the primary voltage: `-3 dB` at
  `corner_hz`, no DC, with or without the stage's DC blocker. The flux and
  the path are held to limits a steady signal up to 1.5 times full scale
  never reaches; with the drive following the volume they are those of the
  drive applied, and a volume drop never amplifies the flux the core
  stored.
  A biased core makes mostly H2 (rising 12 dB/oct toward the bass, 1 dB per
  dB); a balanced one odd orders, Rayleigh's 1 dB per dB at low level, and
  past the knee the core runs into hard saturation (no cap on the level).
  Both forms calibrate from `target_h3_db` at `calibration_hz` for a sine at
  `calibration_level_db` (optional, -40..=30 dBFS, default 0), on total
  harmonic distortion when `calibration_thd` (optional), when the chain
  builds; `target_h3_db` is -120..=-3 dBc. `follow_output` links the layer
  to the output stage's transformer: with an enabled `output_stage` that has
  `low_hz`, the fields derive from it through `audivane_protocol::flux_link`
  (engine, readouts, spectrum and CLI share it; `power_ratio` is the core
  size; optional `headroom_db`, 0..=30, says how far 0 dBFS sits below rated
  power). A record-head layer's derived H3 drops 2 dB per dB of headroom; a
  transformer layer turns at the stage's core corner, calibrates on THD at
  `power_ratio × f_open` and `headroom_db` above full scale, and with
  feedback reads less by the feedback's cut in the source impedance. Changing
  `low_hz` rebuilds the layer like any other harmonics change.

  `HysteresisLayer`: tape magnetic hysteresis (Jiles-Atherton). The drive
  is calibrated on the symmetric core from `target_h3_db` (-120..=-10) at
  `calibration_hz`, then `asymmetry` (a DC offset of the core's field) goes
  on and adds H2 and the other even orders; above 0.16 × the output rate it
  is calibrated at 0.16 × the rate. `bass_eq` is a record/playback pair
  around the core, so only the distortion rises toward the bass, and its
  5 Hz high-pass on the residual removes remanent and even-order DC in
  silence. The core runs oversampled (16× at 44.1/48 kHz, 8× at 88.2/96,
  4× at 176.4/192, 2× at 352.8/384, none from 705.6 kHz), each core sample
  the residual's mean over its step, between linear-phase filters, so
  nothing folds into the audio band (the aliasing readout stays at -64 dBc
  or lower on the tape presets from 44.1 to 384 kHz, -69 or lower on all
  but the 7.5 ips one). The filters and the
  playback gap (centred on the widest gap the rate holds, so every tape
  layer at a rate shares one latency) delay the layer: the stage's latency
  (`latency_frames`) is 58 frames at 44.1 kHz, 35 at 48, 19/20 at
  88.2/96, 23/24 at 176.4/192, 31/33 at 352.8/384 and 87/90 at 705.6/768,
  and the stage delays its other layers and direct path to match (in
  series each tape layer adds its own). The live tap's input is delayed by
  the same frames (cleared on a reset). Readouts of a stage with tape
  simulate at the output rate.

  `machine` (optional; `null` or `enabled: false` = an ideal machine,
  flat record and playback): the tape machine around the core.
  `speed_ips` (3.75, 7.5, 15, 30) and `eq` (`nab`, `iec`, `aes`; AES only
  and always at 30 ips) set the record and playback time constants (NAB
  50/3180 us at 15 and 7.5 ips, IEC 35 us at 15 and 70 us at 7.5, 90/3180
  us at 3.75, AES 17.5 us). The treble reaches the core at its playback
  level (NAB's bass boost drives the bass into it), so H3 stays about flat
  with frequency as on real decks; short wavelengths saturate after the
  core, each on its own level: a level-dependent loss of the band just
  below the loud content's frequency (it follows that frequency), which
  peaks a tone's output at its saturation output level (SOL) and holds it
  down past that, while a tone an octave and more below keeps within a dB
  (a -2 dBFS 10 kHz tone moves a -14 dBFS 1 or 2 kHz one by under 1 dB). `sol_gap_db` (-3..=16) is the
  formulation's SOL at 10 kHz below its 1 kHz MOL (3 % H3) at 15 ips IEC
  (long play 1.5, high output 2.5, mastering 4.5, from datasheets); the
  engine fits the loss's ceiling so a level sweep meets both, and other
  speeds and curves follow by wavelength and the standard's flux (the
  datasheets' 15 ips NAB gaps within a dB, 7.5 ips within about 1.5,
  30 ips about 2 dB cleaner). `bias_db` (-3..=6, 0 = the standard alignment) is extra
  over-bias at the alignment wavelength (10 kHz at 15 ips): treble falls
  that much there and twice that higher up, and the loop narrows by
  `2^(-bias/3)` (under-bias: treble up, a wider loop, more distortion).
  `head_bump_db` (0..=6) at `head_bump_hz` (5..=300, default 3.33 Hz per
  ips) is the playback head's bass ripple, and `gap_um` (0..=10) its gap
  loss (`sin x / x`). Bias, head bump and gap shape the music as well as
  the distortion.

  **Peak bound.** The stage plays at its natural gain: `peak_gain_db`
  (`20·log10 B`) reports its certified bound `B` for any input within full
  scale, composed through the chain (a single layer's own), and the A/B
  `headroom_bound_db` readout counts it. Peaks
  over full scale are the limiter's to catch, and
  strong tilts on loud levels raise the bound a lot. A standalone bank
  passes input past full scale at unity slope. Clipping cores process
  overs through their own curves. A wired approximation with no current
  fit whose only active part is a Chebyshev curve at drive at most 0 dB
  reads that curve and then its clip curve past full scale, as a chain
  layer does. When the device's certified input reach for a full-scale
  Source (the knob, trim and pot fully open, the gain switch and input
  gains applied) passes the curve's own edge `1 / d` by more than
  0.01 dB, it plays the fitted clip core instead, with its latency
  (39 frames at 48 kHz). A Gain or input gain change that crosses that
  edge rebuilds the path.

  **Amplifier models.** An amplifier keeps an editable `circuit` and an
  editable `approximation` where available. `active_model` selects its
  playback implementation. The selected model is checked against the
  graph's playback bounds. Manual alternatives are also checked before an
  edit applies. Circuit-derived approximations are certified at their fit
  references and checked against the current graph when selected.
  A fitted amplifier contains its own ordered curve parts. A speaker-level
  fitting also owns one `output_network` with its nominal tap impedance,
  transformer corners and optional feedback or resonance. The output jack's
  impedance sets the network's source resistance. A fitted PP supply
  derives sag from its editable supply parts on the control thread. Circuit
  output networks are built directly into the circuit models. A network
  that blocks DC (a transformer primary, or feedback with its own bass
  roll-off) is realised with a zero at DC.
  An optional `approximation.input_gain_db` (within the input gain range,
  omitted when absent) replaces the device's `input_gain_db` while the
  approximation plays; the circuit and its fits keep the device's own.
  The app sets it when a stock approximation is picked, so a full-scale
  Source reaches the curve's edge. Recording devices have none.

  **Input high-pass.** An optional `approximation.input_high_pass`
  (`{corners_hz: [f64]}`, at most 4 corners of 0.01 to 50 Hz) is the
  circuit's sub-sonic coupling at the device input: coupling capacitors, a
  DC servo, or a transformer's low corner where the output network has
  none. Each corner is a first-order high-pass `s / (s + 2π f_c)` after the
  input trim and before the curves, so DC never reaches them, as in the
  circuit. A circuit fit measures the corners against the finished
  model's own low end from 0.5 to 20 Hz and keeps at least one (0.05 Hz
  where the output network already carries the circuit's roll-off). An
  empty list filters nothing; absent means not measured and filters
  nothing. The filter's certified gain (its L1 norm, just under 2 for one
  corner) is part of `peak_gain_db` and of the input reach that decides
  whether an unfitted curve plays its clip core. A live rebuild carries
  each device's filter state channel by channel, so a settled offset stays
  settled: paired by device id within the same loaded `system` (wherever
  the device sits in the rebuilt path, and whether Harmonics runs whole or
  per channel), when the corners are the same in number and each within 1%
  (a refit of the same circuit). A preset switch, a larger corner change,
  a device with no playing filter, a probe or a fresh build starts at
  rest, as the circuits do. The corners are not
  part of a downstream fit's `source_hash`. Loading a saved fit from a circuit
  without the field gives it the corners of the stock fit of the same
  circuit (same `source_hash`, else same circuit), else one corner at
  0.05 Hz, and logs it. Fits not made from a circuit keep none.

  **Circuit-derived fits.** An optional `approximation.circuit_fit` stores
  the versioned `source_hash`, a signed voltage `gain`, the approximated
  midband `source_ohm` and measured `limitations`. Optional `circuit_name`
  and `load_name` record the circuit and effective termination at fit time.
  Optional `core_note` records whether a transformer core was tried and
  why it was retained or omitted. `edited` defaults to false and is omitted
  when false. An edit clears measured accuracy and both volume claims
  and sets `edited`. Loading a saved fit with the legacy edit notice
  sets `edited` and clears those measurements. A refit replaces them. These calibration
  values apply when the approximation plays. The circuit still uses its
  own parts. The fingerprint covers circuit parts, the device calibration
  and its graph termination, including line series resistance. A `v3-`
  fingerprint also covers the path and gain settings that set the device's
  input drive. A manual
  approximation without fit metadata keeps the output jack's source
  resistance and its original gain. Existing files load with the metadata
  absent. Catalog fits are generated by `tools/fit-harmonics-catalog.py`
  using the same playback planner used to render the fitted models. Fits
  with `v2-` or `v3-` fingerprints exercise the clip curve at physical input
  voltage, including when the input jack's nominal peak is below the knee.
  The version marks older measurements out of date.

  Optional `circuit_fit.accuracy` records the worst H2 through H5
  `magnitude_db` and `phase_deg` errors at 1 kHz, -6 and 0 dBFS, for
  circuit harmonics at or above -60 dBc. The errors are omitted when no
  settled harmonics qualify. `settled` indicates that both renderers
  settled at both levels, and `reason` explains a missed target or an
  unsettled measurement. The editor shows Close when both levels settle
  and qualifying errors stay within 1 dB and 15 degrees, and Rough
  otherwise. Existing fits can omit the summary. Refitting writes it,
  and editing the fitted parameters clears it.

  `circuit_fit.across_volume_clean` (default false, left out when false)
  covers the quiet end of the volume span through nominal jack level
  (0 dBFS), ending earlier if the circuit's measured 0.5 dB compression
  crossing or full wired input reach comes first. Measurements use the
  device's input jack at 1 kHz. The quiet end is at least 30 dB below
  full wired drive. `circuit_fit.across_volume_overdrive` covers the clean
  endpoint through full wired input reach, including the pre-clip knee
  above nominal. It is absent if the clean range already reaches the top.
  Both checks include their endpoints. Each sampled level
  must settle on both paths, with fundamental gain within 0.5 dB and
  H2 through H5 at or above -60 dBc within 1 dB. An absent or unsettled
  measurement leaves that range unverified. A saved legacy
  `across_volume` value migrates to the clean claim.

  `harmonics_fit_sources` takes `{config}` and returns fingerprints
  keyed by device ID. `harmonics_fit_start` takes `{config, device_id}`
  and returns a job ID. Starting a new fit cancels the previous job.
  `harmonics_fit_poll` takes `{job}` and returns the current phase, a
  completed approximation with residuals, or a failure message.
  `harmonics_fit_cancel` takes `{job}` and cancels a fit when the editor closes.
  `harmonics_fit_apply` takes `{job}`, rechecks the current device and
  load fingerprint, the previous approximation and the current graph's
  playback headroom, and commits the
  fitted parameters through the normal validation and persistence path.
  The device keeps its selected playback model.

  **Loading and voltage.** A device drives the impedance of the connected
  input jack. An intermediate line circuit therefore sees a line
  termination. Its loaded output voltage is the next device's drive.
  An optional line edge `series_ohm` raises the load seen by the previous
  device and divides voltage at the next input. A speaker-level output can
  feed a line input through a visible `load_box` with a resistive or
  reactive input termination and an editable output pad. The pad's
  Thevenin resistance participates in the divider into the line input.
  A terminal speaker or headphone has one input per section. Each section
  references its jack and may have a frequency response. The supported
  single-section stage normalizes against that same response driven by an
  ideal amplifier. The load's interaction with the amplifier remains in
  the result. The terminal load's input `nominal_peak_v` is the voltage
  that plays at digital full scale. The compiled path checks its output
  reach before playback (refused past +60 dBFS: a nonsense calibration).

  **Calibration rules.** Stock calibration is checked by a test
  (`harmonics_calibration` in dsp-core). The Source is at
  line level (2.83 V peak at full scale), each device at the drive it was
  designed for through its `input_gain_db` (a recording device's jacks
  scale with the Source instead). The power amp (the last amplifier that is
  not a recording device) clips (0.5 dB of compression, both channels
  driven) at 0 dB on the knob at Gain 0 with a full-scale Source, its
  `input_gain_db` (its sensitivity) placing the clip (a path that never
  compresses there, a line stage, keeps its gain; the class D's curve
  edge sits past full scale, so it clips at about +3.37 dB on the knob). The stock
  push-pull pentode approximations keep their circuit-matched clip at
  about +2.01 dB (solid-state rectifier) and +0.92 dB (tube rectifier).
  The load's reference is set for unity level against Harmonics off on small
  signals on the system's own load. Full scale follows that small-signal
  level, not the worst case: an amp driven past its clip peaks above it
  (3 to 6 dB for soft clippers at Gain 0), which the output limiter keeps
  under the ceiling. A saved copy of a stock system from before these rules
  (it still has a Volume device) migrates once to the stock system as it
  is now, keeping its load, volume position, gain switch, amp protection,
  circuit solver tiers and on/off; an edited copy stays as saved.

  **Source point.** The path starts at a virtual DAC with its own full
  scale: samples clip at ±1 there, as a real DAC's output does. With the
  limiter in `auto_headroom` it applies the output's virtual DAC headroom
  (see "Limiter": one need per output, which the Source point raises from
  its input peaks in 0.5 dB steps, up to a 12 dB cut). With need `N` it is
  a cut at the virtual DAC, which never clips:
  - volume `digital`: the knob sits before the virtual DAC and covers the
    need as far as it goes; at `v` dB the cut heard is `max(0, N + v)`, on
    the knob's one ramp (a step down never plays above both ends);
  - volume `pot`, `device` or `after_harmonics`: the cut is `N` whatever
    the volume (hot tracks play that much quieter), and the volume is
    never raised to make up for it. An A/B pair with such a side cuts both
    sides by the same `N` (a plain or digital side too), so the match
    holds.
  A rising need never plays louder. Its headroom fills `LimiterStatus`
  (`headroom_db` the cut heard, the whole need with the volume after the
  Source point; `learned_db` the need).

  **Recording devices.** A tape (an approximation with a hysteresis layer
  and no circuit) is part of the record: it sits only in the Recording slot,
  right after the Source (or another recording device); validation refuses
  one anywhere else. It plays before the Source point, at the Source's
  drive, and never follows the volume, wherever the volume sits.

  **Volume position (`volume_position`).** Where the master volume (the
  knob) sits, `{"kind": ...}`:
  - `digital` (default, left out): clean digital attenuation at the Source
    point, before the virtual DAC's full scale, so it drives every device
    (an amp distorts more as it goes up and clips at high settings);
  - `pot` (`{"kind": "pot", "ohm"?, "taper"?}`): a passive pot right after
    the virtual DAC, before the first device (a real pot, below; `ohm`
    default 100000, `taper` `log` (default) or `linear`);
  - `device` with `device` naming an amplifier (not a recording device): that
    device's own pot, at its input. Devices before it hold their drive;
  - `after_harmonics`: the devices run at a fixed drive (their trims, the
    Source knob at 0 dB) and the volume turns down after the path, as on a
    chain without Harmonics (the Source point's headroom stays a cut at the
    Source).
  A config saved with the old `volume` device loads without it: the device
  is taken out of the path, the edges around it joined with their series
  resistance summed (the volume stays where `volume_position` puts it).
  Every amplifier carries its own pot as a fixed trim, `trim_db`
  (`-60..=0`, default 0: fully open, left out), at its input; the device the
  volume sits at takes the knob there instead. The knob's gain ramps over
  10 ms. Without Harmonics every position is the chain's digital volume.

  **Real pots.** The passive pot and every amplifier's own pot (`pot:
  {ohm, taper?}`, default 100 kΩ log, left out at the default; `ohm` within
  1 kΩ to 1 MΩ) are real pots. The wiper sits where the divider, loaded by
  the next device's input resistance, gives exactly the attenuation the
  knob (or the trim) asks for, so the level is the knob's. The pot's
  output resistance there (its upper part in parallel with the lower part
  and the load) works into the next device's input capacitance (a tube's
  grid with its Miller capacitance at about 0.7 mu of gain, or 100 pF for
  a solid-state or unknown input) plus 100 pF of interconnect: a one-pole
  low-pass, so a pot part way down loses a little treble, most near
  -6 dB, none fully open or fully down. `taper` maps the attenuation to
  the knob's rotation for display (a log pot is 15 % of its track at half
  rotation); it does not change the sound. A trim (`trim_db` below 0)
  plays on the device's own pot the same way, held at its setting.

  **Amp protection (`amp_protection`):** `off` (default, left out) or
  `limiter` (a config with the dropped `cap_volume` reads as `limiter`).
  When the stage is built with protection on, a copy of the path is
  probed with a full-scale 1 kHz sine at the Source while the knob steps up
  from -36 dB to +2 dB: the knob level where the fundamental compresses
  0.5 dB is the amp's clip, and protection acts from 1 dB below it
  (`HarmonicsReadout.amp_protection_db`; left out when that is not below
  0 dB, then protection does nothing). `limiter` runs a linked
  look-ahead peak limiter (2 ms, its latency; 50 ms release) right after the
  knob at the level a full-scale sine has there at that knob. Each channel
  lane of a split stage limits on its own. The stock systems whose circuit
  amp follows the volume set their Source so a full-scale sine reaches the
  rails near 0 dB on the knob. The same probe gives the clip point
  (`HarmonicsReadout.amp_clip_db`, and the volume slider's marker
  `VolumeStatus.amp_clip_db`) with protection off too, measured on request:
  it never holds the volume.

  **Amp gain (`amp_gain`):** the amp's gain switch, `unity` (default, left
  out), `plus3` or `plus6`: that much fixed gain right after the knob (after
  the Source has clipped at the virtual DAC's full scale, and after
  protection), so the path plays louder at the same knob position and the
  amp clips earlier on the knob (a stock amp at about -3 or -6 dB).
  Protection is measured through it, so it follows the selected gain. The
  protection probe renders the path as it plays (the Source clipping); past
  the knob's top it raises the gain after the knob instead, so the virtual
  DAC's clip never counts as the amp's. With protection on, the readout's
  `amp_clip_db` is the measured knob level at which a full-scale sine
  reaches the amp's clip (above 0 dB: it does not clip on the knob); the
  app words the gain's clip point from it only. An adjacent regulated tube voltage
  stage and regulated SET or servo MOSFET follower can share a nodal solve
  when connected directly with no knob or trim between them. The
  SET's `input_network` supplies its input coupling and capacitances. The
  receiving jack supplies the grid-leak resistance for that connection.

  **Single-ended triode bias.** With `grid.coupling: "direct"`, the driver
  plate connects to the power grid through its stopper. The power cathode
  uses a raised DC reference. It includes the fixed bias offset in fixed
  mode, or lets the cathode resistor develop that offset in cathode mode.
  The solver raises B+ to maintain the requested plate-to-cathode voltage.
  A current-source driver has a 10 MΩ DC path from its plate to B+.
  The build rejects driver points where the shunt alone supplies more than
  the requested idle current. A resistor-loaded driver needs enough voltage
  between B+ and its own rail for the minimum 1 Ω feed resistor at idle.
  The build also reports cutoff and excess plate-to-cathode voltage or
  dissipation by stage.

  **Stereo chassis.** Native push-pull circuits and unregulated SET and
  tube line circuits advance one B+ rail from both channels' accepted
  currents on the common solver clock. An unregulated MOSFET follower or
  class AB feedback amplifier shares both power rails. A chassis with one
  channel carrying signal still includes the idle channel's standing draw.
  Fitted PP uses a common plate envelope driven by both curves' demand.
  Regulated models use ideal rails. A pipeline keeps a shared stage together
  when selecting channel workers.

  **Circuit rates.** Circuit families include single-ended triode,
  push-pull triode, push-pull pentode, bipolar class AB, MOSFET follower,
  and tube line or OTL headphone stages. Their part fields and ranges are in
  `crates/protocol/src/circuit/`. Each circuit chooses a `solver_rate`.
  `standard` follows the 176.4/192 kHz family, `low` selects 88.2/96 kHz,
  `high` 352.8/384 kHz, and `highest` 705.6/768 kHz. `output` solves at the
  DAC rate. `auto` starts at Standard and may reduce eligible standalone
  line circuits under sustained playback pressure. Rate conversion requires
  a supported integer ratio. Solver iteration budgets and bounded fallback
  remain active at all rates.

  **Solver floor.** A circuit can have a minimum tier
  (`CircuitModel::min_solver_rate`, the one rule; the app mirrors it):
  `ss_feedback` needs `standard`, every other family `low`. `auto` never
  goes below a circuit's floor. A fixed tier below it, or an `output` rate
  below the floor tier's rate, is refused (`INVALID_PARAMS`, naming the
  circuit, the tier and both rates, and suggesting the fitted
  Approximation). An optimized daemon also times one channel of a
  floor-bound circuit (one lane's work) at the tier asked for, on a clean
  multitone, once per harmonics graph and output rate (at most about
  200 ms of rendering: it stops at the first run clearly over real time).
  Above real time, a user edit that brings the circuit in (or moves it to
  another tier or output rate) is refused with the tier and the measured
  share: at the floor it suggests the fitted Approximation, above it a
  lower tier or `auto`. Nothing else is refused or waits for the timing: a
  chain that lands without an edit (startup, a rate change), an overload
  fallback step or its end, and an edit that leaves the circuit as it
  plays all play it as set; the timing runs off the audio thread when not
  known yet, and `Status.circuit_floor` then carries the same finding
  (`action: circuit_floor`), so audio never switches silently. Debug
  builds skip the timing. A marginal machine plays it and gets the runtime
  notice ("DSP overload"). Saved configs migrate a tier below a circuit's
  floor to `auto` (logged).

  **Class AB feedback.** The `ss_feedback` circuit has a line input and
  a speaker output. Its physical parts include the input coupling and
  bias network, differential tail source, voltage amplifier current source
  and Miller capacitor, Vbe multiplier, complementary driver and power
  followers, emitter resistors, global feedback divider, Zobel, and
  damped output inductor. The rectified supply models a center-tapped
  secondary with a bridge and a reservoir per rail. `secondary_rms_v` is
  per half of the secondary, and `reservoir_mf` is per rail. Capacitance,
  current and inductance fields carry their units in the wire names. The
  stock standalone and tube-preamp systems select `auto` (Standard, its
  floor). Its transistors follow a Gummel-Poon law: high injection (IKF),
  SPICE depletion charge with the forward-bias knee, and storage (TR).
  The active circuit's input load follows
  `input_bias_ohm`. The editor shows the derived impedance as read-only,
  and upstream fit fingerprints use it as the termination. An
  approximation uses its stored jack impedance.
  Non-convergence restarts the reactive and load states at zero drive
  and fades the output to silence over 1 ms. The solver ramps the drive
  and checks for stable output before fading playback back in. The
  rectifier keeps its phase and charge and sees quiescent draw when
  the signal state resets.

  In stereo, each class AB lane solves on its own, and the right lane
  runs on the channel-worker pool when available. The lanes share the
  rectifier through 16-sample blocks on the solver's sample grid: within
  a block each lane's supply sees its own current and the other lane's
  mean current over the previous block, and at the block's end the
  reservoir replays both lanes' currents in order. The blocks do not
  move with the callback size, and the output is the same with the
  worker, without it or with a late one. The near-rail borrowing
  allowance still resets every callback, so where it binds the output
  can depend on the callback size. Identical channels share one
  solve.

  **Solver work cap.** Every circuit lane has a hard cap on its solver work,
  whatever the drive. At a fixed cap, work is counted on the solver's sample
  grid independently of the callback size. Most circuits may use at most 8
  device evaluations per solver sample over any 128 consecutive solver
  samples, plus one admitted solve that can overrun the share. The Class AB
  amp counts a near-rail solve's evaluations with 2 extra units. Its default
  Extended cap allows 9 units per solver sample over any 128 samples, plus
  one admitted solve, with a sustained rate of 5.625 and a bucket of 3,840
  units. The Reduced cap allows 6 over the same span with the same one-solve
  allowance, a sustained rate of 3.75 and a bucket of 2,560 units. The cap
  changes at a render boundary and carries forward work history and bucket
  debt. The solver rate, gain and circuit state carry through the change.
  Offline rendering, analysis, A/B and Approximation fitting use a fixed
  Extended cap on playback-capped paths. Explicitly uncapped probes remain
  uncapped.

  **Overload budget.** The budget reads the amp's drive against its own
  measured clip and acts on drive sustained 1.25 dB over it (a tone engages
  from about 3.25 dB over the clip). The realism bar is music 2 dB over the
  clip at Standard. The stock class AB amp may fall back on short musical
  peaks at this level. Steady
  full-scale tones fit the cap up to just under the clip (100 Hz 1 dB under
  it, 1 kHz 2 dB under) and may fall back past it. Fallback shows in the
  circuit's fallback count.

  **Known limitation.** Full-power treble near the clip (a full-scale
  6 kHz tone) can exceed the ordinary per-sample credit at any gain and
  skip samples; music does not reach it.

  **Presets and readouts.** `harmonics_systems` returns
  `{id, name, gear, sound, carries_load?, config}` for each stock system.
  Loading one is `set_harmonics` with its stored `config`, except that the
  listener's load (their speakers or headphones) stays: the app remembers
  the last load used at each jack level (speaker, line) and puts the one
  of the system's level on its load, with the system's load input nominal
  (its calibration); a line-level preset keeps its line load and leaves
  the speaker load for the next speaker amp.
  `carries_load: true` marks a full-system preset (the headphone systems)
  whose load comes with it. The app sets the config's `system` to the
  preset's id when it loads one (part edits keep it; comparing a config
  with a preset ignores it).

  **Output calibration follows the load.** A system's output calibration
  (its load's input reference, the calibration rules above) holds unity
  against Harmonics off on its own load. The engine measures each playing
  side's level against Harmonics off with the load in use (the K-weighted
  level of a quiet pink reference, without a loudness gate, so a lossy
  load cannot drop it), at the stage's rate, and the playing chain takes
  it back out as a live gain at the end of the Harmonics path, so the
  system plays at unity into any load. It measures when the system
  (`system`, else the wiring), the load or the rate changes, never on a
  part edit (a part edit changes the level as on a real amp): it measures
  the system as loaded (the stock system `system` names, else the config
  as it first played) with the load in use, off the audio thread, one
  measurement at a time, each side's latest request only (a newer one
  replaces it and cancels it if it runs; a result no side wants any more
  is dropped), and remembers the last 64 results. A value belongs to what
  it was measured for (system, load, rate). During playback, a new
  uncached path can wait while the previous calibrated path keeps playing.
  New edits replace the waiting path. A cached path can start its
  handover immediately. After a failed measurement or five seconds of
  waiting, the replacement uses 0 dB correction on sides with no
  result. Any later result reaches only the chains built for its key,
  with no rebuild. A correction ramps in dB over 500 ms when it raises
  the level and 100 ms when it lowers it. Target corrections stay within
  +-30 dB.
  Same-system load edits use the ordinary chain crossfade when the
  paths are latency-aligned and can warm up in parallel. When both loads
  calibrate to unity, there is no extra level transition. If a correction
  is capped, the incoming side starts from the residual level predicted
  by the outgoing side's live correction and the two keyed measurements.
  On an A/B pair this accounts for each side's match trim. The starting
  gain can lie outside the target cap to preserve the reference level.
  A load released without a result starts at a conservative correction of
  at most -20 dB and ramps toward 0 dB. A later result retargets the same
  gain. Both A/B sides advance their own correction on the mix clock,
  including the unselected side. A superseding request freezes the old
  correction while its replacement waits. System or preset changes use
  the normal DAC-headroom transition. Unequal latency or limited processor
  budget can call for the ordinary short fade out and in.
  `Status.load_calibration` reports each requested side's correction
  (`load_calibration_db`, 0 while pending or if unmeasurable) and whether
  its measurement is pending (`load_calibration_pending`).
  `Status.load_calibration_held_generation` identifies the config edit
  waiting for a result and is omitted once its chain is queued for
  handover. A side can still be pending after the hold times out.
  The readout and spectrum for the requested system use its keyed
  correction. An A/B pair uses each side's own calibration. Analytic
  matching adds A's calibration and subtracts B's from the built offset.
  Measured matching retains each side's calibration in the meter and
  removes the physical trim that reached the mix on that frame. Both
  calibrations advance on the mix clock. If an analytic update changes
  the physical trims as well, their ramps are scheduled to reach the mix
  together. The clip marker
  (`amp_clip_db`) is measured as before (the calibration moves the output
  level, not the drive). `harmonics_presets` provides
  fitted curve parts. `harmonics_circuit_presets` returns
  `{id, name, description, circuit}` for each reference circuit. The
  `circuit` is a `HarmonicsCircuitModel`, ready to use as an amplifier's
  circuit implementation. It contains `model`, optional `solver_rate`
  and optional `input_network`. A tube swap brings the new tube's
  operating point for its role from `harmonics_tube_points.json`
  (protocol: `se_tube_point`, `line_tube_point`, `with_tube`): the app
  sends the swapped tube together with that point (a SET driver or power
  stage: `plate_v`, `bias_v` and, with cathode parts, its cathode
  resistor; a line stage's gain triode: `plate_ohm` and `cathode_ohm`).
  No new field: an operating point that cuts a tube off is still refused
  with that reason. The amplifier device and graph define
  the active model, jacks and connections. CLI commands live under
  `avdsp ctl harmonics`.

  `harmonics_readout {config?, sweep?, sweep_freq_hz?, sweep_level_dbfs?}`
  measures the loaded playback path and reports peak gain, level against
  Harmonics off (`level_vs_off_db`: the loudness change on pink noise played
  30 dB down with the volume fully up, the volume taken out; what the A/B
  match counts), distortion, and optional sweeps. The level probe uses the
  same output rate as the other measurements. Fitted sag and bias are applied for the
  `under_load` sweep. Circuit tones run with their physical supplies.
  Device diagnostics use the device array index. `harmonics_spectrum
  {config?, freq_hz, level_dbfs, traces?}` runs the same path. The default
  `stage` trace measures the whole wiring. A `device` trace names the
  device ID and may set `isolated` to drive that device at its input
  reference with its routed load attached. The analyser works off the audio
  thread. The live tap reads the complete path before the digital volume
  at the chain's end.

  **Live view.** `harmonics_live` → `HarmonicsLive` (fields and states in
  `ipc/harmonics/live.rs`): what the harmonics stage of the side playing (A, or B during an
  A/B comparison; when only the side not heard has a stage, that side's,
  since both sides run) does to the music playing now. `state` is `playing`
  normally, else `waiting`, `idle`, `off`, `silent` or `hidden` (see
  `HarmonicsLiveState`). The latest frame wins: clients poll it a few times a
  second and compare `seq`. Each call keeps the analysis on for 3 s
  (`HARMONICS_LIVE_HOLD_MS`); while nobody calls nothing is analysed, and the
  first call after a pause answers `waiting`. `hidden` means a blind test
  runs, so nothing is analysed; setting or clearing the mask drops what the
  analysis holds, and the first call after it starts afresh from `waiting`
  with `seq` 0. Both Layers and Circuit tap the whole Harmonics device
  path from its input (before the virtual Source) to its loaded output,
  before output headroom, the volume after Harmonics and limiting. The
  mono sum is taken at the output rate. Inside the tap: the Source voltage
  and its clip, the learned Source cut, device trims, the knob where it
  sits in the path (digital at the Source or a pot, with an A/B side's
  level offset when that side carries the knob) and, on a single chain,
  the load calibration at the path's end. An A/B pair applies its load
  calibration at the mix, outside the tap. Each block taps
  one side only, and a side or path change restarts the window. Every
  `interval_ms` (200 ms, doubled while one analysis takes over a quarter of
  it, up to 1.6 s; only the newest window counts) one Hann window is
  analysed. The headline numbers cover about the last second of music.
  `added_db` and `added_pct` measure the output difference relative to a
  gain-matched copy of the latency-aligned input. The difference includes
  frequency-dependent gain, phase changes, hum and distortion. Test-tone
  THD measures the harmonic bins relative to the fundamental.
  `nonlinear_db` measures the AC residual relative to a quiet linear
  prediction for that same window. An off-thread impulse measurement of
  the applied path, at the level the tapped stage played (with A/B on, its
  side's level offset included when the side carries the knob) and at its
  learned Source cut, supplies the prediction's magnitude and phase; the
  prediction is scaled by the load calibration the tap carries (1 on an
  A/B side). None of these gains reads as nonlinear. The response and the measured
  output both pass the same 10 Hz high-pass (2nd order) first, so an amp's
  sub-audio settling (a DC servo, a large feedback capacitor) neither
  blocks the response nor reads as distortion. The
  residual includes distortion, level-dependent gain and hum above 10 Hz.
  The field is absent until a matching response and a continuous input
  window at settled settings are available (a knob, Source cut or load
  calibration ramp anywhere in the window suppresses it); a response that
  exceeds the probe's settling budget is measured again after 2 s.
  `nonlinear_spectrum` is the same residual by frequency on the music's log
  grid in absolute dBFS. `added` retains the full output difference spectrum.
  `level_change_db` is the output's gain fitted on the input over the
  quiet prediction's gain fitted the same way (same windows, same
  estimator), through about the last second: a linear path reads 0 dB at
  any volume, compression and sag read below. It is absent when the newest
  window has no prediction. `linear_gain_db` is the layers' nominal
  small-signal gain. `drive_vs_sweep_db` is the tapped drive against the
  readout sweeps' (the master knob alone when it sits inside the path, 0 dB
  when the volume plays after Harmonics): an A/B side's in-path level
  offset less the learned Source cut. Away from 0, an estimate read off the
  sweeps at the music's level (the app's live Gm) does not apply.
  `parts` splits the added content by order or parity
  where the static curve can be evaluated, else reports the total with a note
  for memory-bearing layers or a loaded output filter. Several even orders share the stage's one DC
  blocker, so their split is an estimate just after a level change in deep
  bass while their total stays exact. `BAD_STATE` without the audio
  engine. CLI: `avdsp ctl harmonics`; its `--help` has the layer, tilt, sag,
  bias, output, load and volume position options.
- **Convolution chain (`ChainConfig.convolution`, `set_convolution`):**
  `Vec<ConvolutionConfig>` (shape in `lib.rs`), accepting `null` or missing
  (→ `[]`, convolution off), a single object (→ `[item]`) or an array. The
  engine resamples each enabled IR to the graph rate as a filter, its
  frequency response and DC gain kept (taps scaled by the file's rate over
  the graph rate, so the IR does not get louder), scales by `gain_db`, and
  convolves them into one combined IR per channel (mono applies to all
  channels; stereo maps L→L, R→R; combined tap count capped at 4 000 000).

  **FIR matrix.** An item can carry a filter matrix in place of `ir_path`
  (then `""` and optional): `out_j = Σ_i F_ji * in_i` over the chain's
  channels, one `MatrixEntry` per non-zero filter (shape in `lib.rs`). A pair
  not listed is absent (zero); an output with no entry is silent. Enabled
  items compose in series, first item first: per-channel items alone take the
  path above bit for bit (a matrix with no cross term counts as per-channel,
  an absent diagonal entry as a zero filter); with any cross term the combined
  filter is the matrix product `M_k · … · M_1`, each entry capped at 4 000 000
  taps. It runs as one partitioned convolver per present entry, summed into
  each output, every entry at the same base block, so the matrix has the one
  latency a convolution has (`status` and A/B alignment count it). Routes that
  never reach an output are dropped before combining, in the check and the
  build alike. A/B loudness composes each output's response to each source
  channel and takes it at correlation 0.5; the A/B headroom bound's peak is
  certified between bins, and past 1 Mi taps each entry takes its L1 norm
  instead (a bound for any input, looser). CPU admission prices a matrix
  with a cross term (see "DSP overload"), and `avdsp process --config` checks
  an item's shape as the daemon does. CLI: `avdsp ctl conv set|add` take
  `IN:OUT[:CH]=PATH` entries, a run of them being one matrix item.

  **Edits with a convolution loaded.** An edit rebuilds the chain; how it
  swaps in depends on what it changed (master and followers alike).
  - *Before an unchanged convolution* (an EQ band, crossfeed, the DC block, a
    commit that changes nothing; the convolution and everything after it the
    same; no pitch shift; a single chain): the new chain takes the playing one
    over in place and replaces it in the next period, with no warm-up. The
    convolver and the stages after it keep their state, and the old and new
    DC block, crossfeed and EQ fade against each other at the convolver's
    input, so the output never jumps. The fade is held off while the fresh
    sections settle on the live input, unheard (6.9 time constants of the
    slowest), then runs over 10 ms or over the shortest length whose measured
    bound stays within 0.125 FS (−18 dBFS; at most 500 ms). A hold over 5 s,
    an IR over 131072 taps or a fade that needs longer is refused, and the
    edit takes the warm-up path. An unchanged section keeps its state, an
    edited one and the ones after it start fresh, and a preamp change alone
    keeps them scaled by the gain ratio (exact), so it needs no hold. Another
    edit during a hold or fade waits for its end (the newest wins).
  - *After the convolution, keeping its input* (the upsampler, harmonics,
    limiter or output): the incoming chain copies the convolver state and
    warms up for its latency alone; the copy is budgeted per period, and a
    larger state is not copied.
  - *Otherwise* (a new or changed IR, a state over the budget, a lane still
    busy on a worker, an edit before the convolution on an A/B pair): the
    convolution starts from silence and the new chain warms up for its ring
    too, past the reported latency (the IR's length less one, at most 1 s),
    and for its fresh EQ, DC block and crossfeed to settle (at most 5 s).

  When two single chains run push-pull tube circuits and an in-place
  takeover cannot apply, the current chain fades to silence before the
  incoming one starts rendering. At that boundary the new chain takes
  ownership of compatible unchanged input and room filters, including
  the IR history. It warms up under silence, then fades in.

  Replacing a staged fractional upsampler can also use a serial swap
  when both chains together exceed 90% of a period. The outgoing chain
  fades to silence. The usual mute lasts for the incoming chain's reported
  latency plus 1,024 DAC frames, with up to another 6 seconds for room-filter
  history and input settling when needed. A successful state transfer with
  stage overlap waits for the fresh stages and queues. It adds 1,024 DAC
  frames only when the incoming Harmonics stage uses a solver.

  For a 768 kHz to 44.1 kHz linear
  DPSS with 524,288 taps per input frame, a default limiter and no room
  filters, the mute is about 371 ms, followed by a 5 ms fade-in. With the
  maximum room and settling allowance, that example can mute for about
  6.37 seconds plus any additional latency from those stages.

  A follower keeps the newest chain that arrives during a swap (latest wins),
  so the last of several quick edits always lands; its queue holds two built
  chains and it takes at most two a period. A chain that joins a running one
  off its rational frame grid resets to the grid's position on the audio
  thread, and a chain that has not run yet leaves its (clean) convolution as
  it is. An in-place takeover counts as a chain swap for a measurement
  (`measure_play`: an `active` run faults with `ChainSwap`), on the master and
  on a follower.

  **Convolution guards.** `EngineConfig.convolution_safety`
  (`set_convolution_safety`), shape `ConvolutionSafety` in `ipc/config.rs`:
  room-correction filters can boost a lot, and a sub's driver has limited
  excursion below its tuning. A machine setting, not part of presets and left
  out of `config.json` at its defaults. The engine checks each chain's
  combined convolution per output row (a per-channel IR is a row of one
  entry; a matrix output sums its entries) when it validates a config, off
  the audio thread, so every path that installs one goes through it:
  `set_config`, `set_convolution`, a preset load (global or the convolution
  part), `set_ab` (side B) and the daemon's starting config. Every chain build
  is guarded too, holding the exact IRs it loaded at the rate it builds for:
  a build over the cap is refused there, the master falling back to a chain
  without convolution (`status.error` says so) and a follower staying off.
  - **Boost cap.** A row whose certified sine worst-case gain is more than
    `max_boost_db` (+0.01 dB slack) is refused (`INVALID_PARAMS`) and nothing
    changes, with a message naming the row, the gain and the cap, prefixed
    `A/B side B: ` for chain B. Past 1 Mi taps the bound is the L1 norm
    (looser), so a very long filter can be refused below its real peak. A
    measured binaural crossfeed's rows are held to
    `binaural_max_boost_db` instead (default 20, 0..=30): its ear's own
    resonance is not a room-filter fault (see "Stereo image").
  - **Warnings** (not refusals): a row with more than 0.1 dB of gain below
    `subsonic_hz` (a flat filter at 0 dB does not); a measured binaural
    crossfeed whose raw ears are more than 3 dB apart, A-weighted (the image
    sits off centre before trim; more than 10 dB is refused); and with the
    limiter off (`chain.limiter.mode: off`, only in offline use: the daemon
    never plays it) a row whose peak exceeds unity, so loud passages can clip.
  - `ConvWarning` (`ipc/config.rs`) appears in `Status.conv_warnings` and in the
    reply of the call that installed the config: `set_convolution`,
    `set_convolution_safety`, `set_config` and `load_preset` reply
    `{"notes": [message, ...]}` instead of `null` when there are any;
    `set_ab` adds them to its `notes`.
  - Followers run chain A as the master does, its limiter included, so the
    guards cover them too; a follower with its own chain
    (`outputs.followers[].chain_patch`) is guarded on its own.
  - CLI: `avdsp ctl conv safety [--max-boost-db] [--binaural-max-boost-db]
    [--subsonic-hz]` shows or sets the guards, and `conv list`
    and the other `conv` commands print them and the notes.

  **Convolution response.** `conv_response { side?: "a" | "b", device?:
  string }` (`{}` for the defaults) → `ConvResponse` (fields in `ipc/analysis.rs`):
  the frequency response of a chain's convolution, for the app's plot.
  `side: "b"` is A/B side B's chain (refused without A/B, or with a
  `device`); `device` a follower's own chain (its `chain_patch` applied); the
  default is chain A on the master. The IRs are the ones the engine plays
  (its IR cache, resampled, every `gain_db` applied, combined as the engine
  combines them), so `INVALID_PARAMS` covers a file that does not load or a
  chain the engine would refuse. Read-only, off the mutation lock, a slow
  call; the curves are kept for the last four loaded IR sets and rates.
  `freqs_hz` is 241 log-spaced points from 20 Hz to 20 kHz, those above
  Nyquist left out and shared by every curve, unsmoothed. `items` is each
  enabled item in chain order, one curve per channel of its file or per
  matrix route; `outputs` is the whole stage per output in series, a matrix
  output summing its inputs coherently, an output with no entry at −200 dB.
  `combined_taps` is the combined convolution's longest entry at `rate_hz`,
  what the engine runs. CLI: `avdsp ctl conv response`.
- **Pitch shift (`ChainConfig.pitch`, `set_pitch`):** shape `PitchConfig` in
  `lib.rs`. At most one of `cents` (non-zero), `semitones`, or the
  `reference_hz`/`target_hz` pair may be set. Quality steps down at high rates
  to stay inside the callback deadline: `max` runs as `high` above 96 kHz,
  `high` as `low` above 192 kHz. With `enabled: false` or an effective shift
  of `0.0` the stage is bypassed bit for bit. `set_pitch` validates, persists
  and applies chain A's pitch config. CLI: `avdsp ctl pitch`.


## Volume, balance, and mute

- Persisted in `EngineConfig.volume` (`VolumeConfig` in `ipc/volume.rs`). Validation:
  `volume_db` `-120..=0`, `balance_db` `±24`, `max_volume_db`
  and `guard.stream_max_db` `-120..=0`, `guard.max_rise_db_per_s` `0..=1000`
  (default 6). A `volume_db` above `max_volume_db` is stored as the ceiling,
  from any edit and the config file.
- **The level belongs to `set_volume`.** `set_config` ignores the incoming
  `volume_db`, `balance_db` and `muted`, keeps the live ones and does not
  validate them; other volume settings apply, and a lower ceiling still lowers
  the level.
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
  the background (a copy of the path at 48 kHz, hundreds of ms) when the
  sides' Harmonics change, remembering each config's result; a result for
  an older edit is dropped. Left out without such an amp, until measured,
  at or above `max_db` (the ceiling), and while a blind test runs.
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
  `avdsp ctl hw-volume`; Linux): a plain mixer slider per DAC, read and
  written on the connection thread, never the audio thread. The mixer is
  its own ALSA interface, so it works whether or not Audivane holds the
  PCM. `get_hardware_volume` returns one `HardwareVolume`
  (`ipc/volume.rs`) per card: the master's first, then the followers' in
  config order; outputs on one card share one entry (`outputs`), addressed
  by its first (`device`). Each has `available`, else a one-line `reason`
  (no usable volume element, not a card, not connected, a mixer error),
  and the element (`control`, the same one the old trim used: `Master`,
  `PCM`, `Headphone`, `Speaker`, else the card's only one), its audible
  range `min_db`..`max_db` (a mute step at the bottom is left out) and
  `level_db`, its quietest channel. `set_hardware_volume {device,
  level_db}` takes the master's or a follower's device (another device is
  `INVALID_PARAMS`), clamps to the range, rounds down to a card step (a
  raise never lands above the level asked for), never writes the mute step
  or the playback switch, sets every channel, and replies with the card
  read back (`BAD_STATE` with the reason when the write fails). Per card
  one write runs at a time; calls that arrive meanwhile wait (up to 2 s),
  only the newest of them is written next, and each answers with the
  card's level after it. Nothing is stored or restored: no write on start,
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
whether the engine owns the Windows virtual endpoints and the most recent
connection error, if any. The Windows DAC can be ready while the engine
is still attaching to the virtual endpoints.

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
backend in `control/graph/win`). The facts and calls are the same:

- **Streams** are the audio sessions of the render endpoints, one per process
  (its sessions grouped; the active one, else the most recently active, tells
  where it plays). `node` is a watcher-assigned id, stable while the process
  has sessions; `binary` is the executable without `.exe`, `app_name` the
  session display name (else the binary). `rate`/`channels`/`format` are the
  endpoint's shared mix format, not the app's own (Windows resamples shared
  streams before the endpoint and does not report their rate). The system
  sounds session is not listed.
- **Our sinks** are the endpoints whose friendly name contains "Audivane DSP"
  and "Audivane Direct". For tests, `AUDIVANE_DSP_ENDPOINT` and
  `AUDIVANE_DIRECT_ENDPOINT` name stand-ins (an endpoint id or a piece of the
  friendly name).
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

`intact` means "no breaks". The output word length is the negotiated ALSA
format, not the dither target, so a 24-bit source dithered to 16 bits inside a
32-bit container is not reported as truncated.

## Output format and dither

`OutputConfig` (`output.rs`, `chain.output`, set with `set_output`; chain B always
follows chain A's). `bits` is the dither target, capped at the container width
of the negotiated format for both chains (`Status.dither_bits` =
`min(chain.output.bits, container bits)`, chain A's reported). Format choice is
not strict (the first of `formats` the device takes at the rate), so "Dither to
24" on an S16-only device dithers to 16 bits instead of truncating.

`chain.output.dither` accepts the `DitherKind` variants of `lib.rs`; the default
is `tpdf`. `none`, `tpdf` and `shaped` keep the rule that an otherwise empty
chain bypasses quantization; the nine fixed modes enable the DSP quantizer even
with EQ, convolution and upsampling off. All modes round to nearest, ties to
even; input clamps and output saturations increment the clip counters. The
master DSP switch and Direct bypass the configured dither, except that the
engine bypass resampler's resample-only chain quantizes to the output section's
bits with its dither.

### Output headroom (removed)

There is no fixed output headroom (`output.headroom_db` was dropped
2026-12-01; a stored value is ignored). Room for overs from EQ, room
correction and the upsampler is the virtual DAC headroom's job (covered by
the volume where it sits before the virtual DAC), and the output limiter keeps the DAC under its ceiling (see
"Post-volume limiter").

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
  (±6 dB, default 0; the shelves are in `lib.rs`). A knob at 0 dB adds no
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

`ChainConfig.limiter` is `LimiterConfig` (`lib.rs`), default `auto_headroom` (a
stored mode is kept; only a missing `limiter` or `mode` takes the default).
The output limiter always runs while processing does (nothing plays above
full scale): `off` is not a setting the daemon plays. A config, a side B or a
follower patch that says `off` is stored as `limit` (the edit's reply and the
config load say so), and a build turns any `off` that reaches it into
`limit`. Direct and DSP off still bypass it, bit-perfect.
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
it is the master's, and in A/B the playing side's.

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
  allowed, one in `allowed_rates` but not here is resampled by PipeWire.
- `bypass_resampler`: `active` while it converts, `reason` when it does not
  where it could; `null` while no device is open.
- `effective_default_rate` is `null` like `effective_rates`. `format` and
  `dither_bits` are `null` while no format is negotiated, including in `error`
  after a failed open or switch: status never shows the previous negotiation.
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

## Multi-device output

The engine's device (the **master**) plays as always; up to three
**followers** play the same source on other DACs, each on its own thread, in
sync through a drift loop, each with its own instance of the master's chain or
its **own chain** (a patch over it).

**Config** (top level of `EngineConfig`, `#[serde(default)]`, no followers):
`OutputsConfig` and `FollowerConfig` in `ipc/outputs.rs`. Beyond those doc comments:

- `device` is an ALSA `hw:` device, not the master's, each listed once; at
  most 3.
- `follow_volume` / `follow_ref_db`: the follower plays at `volume_db +
  (master − follow_ref_db)`, at most 0 dB (a master raised further stops
  there; the offset holds again on the way down), by the master's knob
  (`Status.volume.volume_db`). A follower with
  Harmonics takes that level at its own volume point, as the master does.
  Its DAC's mixer is never written either. Turning following on keeps the level it plays
  at, and a `volume_db` set while following is the level it plays now; turning
  it off keeps that level. A hand edit without `follow_ref_db` takes the
  master's configured level. The master's balance on its first two inputs and
  its mute reach it too, only while following, at the same place and ramp as
  the volume. Volume and following are read as one word, so an untick is never
  heard at the old level.
- Off, the volume is `volume_db` alone, no master volume, balance or mute; its
  limiter and the volume guards apply either way.
- A follower a calibration bundle adds or calibrates is turned on and follows
  the main volume; while the calibration is off (`bundle_enable`) it is muted
  at runtime, its `enabled` kept ("Room calibration bundles").
- `period_ms` is the follower's own period, not the master's quantum × ratio:
  a short period needs little source ahead, so the alignment stays small. Its
  chain uses the same target and block sizing as the master's. The initial
  alignment estimate uses the master's scaled buffer duration. A change
  to `period_ms` reopens the follower only.
- `chain_patch`: a JSON merge patch over chain A, as side B's `patch`, with
  the same array rule (`convolution`, `eq.bands` replaced whole), re-applied
  on every edit of chain A and after a preset load (presets never carry it).
  A patched upsampler `target` makes the follower open at its own ratio,
  reopening when that ratio changes and when the patch goes. A follower never
  inherits chain A's Harmonics path (a sub through the mains' amp is rarely
  wanted; its patch may set a `harmonics` of its own). Without a patch it
  plays chain A without Harmonics (keeping the ratio it opened at when chain
  A's target changes).
- **Checked as chain A is**, under `outputs.followers[<i>].chain`: stage
  ranges, its filter at every rate, CPU admission on its own thread (no
  master per-rate substitutes, so a patch over budget at any rate is refused,
  naming the rate), the multi-device budget, and the convolution guards (a
  boost over the cap refused as `follower <device>: the convolution boosts
  ...`, warnings in `conv_warnings` prefixed `follower <device>: `). The guard
  re-runs every build; over the cap the follower stays `"off"` with `error`
  and retries every 2 s. Admission uses the follower's probed output pair,
  formats and ratio ladder. If a landing fails the callback or filter-design
  check during open, the follower tries the remaining rungs. After exhausting
  them, it probes again every two seconds and retries rejected rungs when
  capabilities change. A chain edit also rechecks a preferred landing that
  an earlier build refusal displaced.
- **Budget:** at every allowed rate, a follower's clock-correcting stage
  (varispeed at speed 2 worst case) plus its chain's resampling at its ratio
  (twice, for a swap) must fit 800 M MAC/s per channel of one thread, and all
  devices together that times the cores they can run on.
- Chain commands take no device: a master chain edit reaches every follower
  except where `chain_patch` overrides it. A/B stays on the master; followers
  mute while the master plays Direct or with DSP off.
- While any follower is configured, an enabled varispeed's `speed` is at most
  **1.996**.

**Live call (`set_follower`):** adds, edits or removes one follower through
the ordinary config edit. An unlisted `device` is added (omitted fields at
defaults); `remove: true` removes it (an unlisted one is refused). Omitted
fields keep their value; `null` is rejected except for `chain_patch` (`null`
or `{}` clears it), and `period_ms: 0` restores the default. → `OutputsStatus`

**Alignment.** A follower reads the source only once the master has, so the
master is delayed (`alignment_ms`, at most **120 ms**) until the slowest
follower has source ahead. It grows by whole milliseconds, at most once a
second, never past the cap, and never shrinks while anything plays. It shrinks
only in silence (a pause, a gap of a quarter second or more, a
stream start), once the need has been measured over **30 s** of play, to that
need plus **3 ms**, never during a measurement; a growth, or a follower added
or removed, drops a waiting shrink.

A follower needing more than the cap plays **unaligned**: later by `offset_ms`
(at most 200 ms), locked and heard, stepping back once it can spare the delay
(to aligned, or by 30 ms or more); every (re)open or rate change starts it
aligned again. Alignment changes, trims and switching varispeed on are taken
exactly, with a 5 ms fade out and in, not counted in `skips`, at the same source
position at every DAC (the master publishes it where it jumps); an alignment
change while followers play is announced and made after a short command lead.
An unaligned follower cannot play earlier: an earlier trim adds to `offset_ms`,
a later one takes it back first.

**Placement after a pause or a reopen.** A follower places itself rather than
acquiring when its rate state is good: it is heard at once within the
**placement floor** (0.05 ms), the loop correcting the residual (0.2 to 0.7 s
after a resume, rate change, reopen or start), and is muted again only when its
error leaves the floor until it re-places. A pair never seen is a **first
start**, heard within a second whatever its clock, from 0 ppm, with a wider
tolerance until its rate is known; a master change never carries the last
pair's rate. A **xrun** shuts the follower until it is placed again, its output
silent until everything its chain still holds has played out. A slowly moving
bias in a DAC's reported delay bounds the placement; a device reporting in
whole 1 ms packets is heard at once, and after two wraps a whole sweep apart is
placed again (a brief mute). A bias that never moves belongs in the trim, and
a whole-packet device may sit up to a packet off until its first full sweep
(minutes at most). The clock ratio per device pair and rate family is kept
through a pause, reopen or unplug and on disk, so a restart places at once.

**Latency compensation.** Chains differ in latency (convolver block, upsampler
delay, limiter look-ahead); the engine evens every device's path out to the
longest: a longer follower chain delays the master by a **compensation** part
of the alignment (whole graph frames, up to 1000 ms), and a shorter follower
**pads** its output by the difference (whole device frames, up to 1000 ms).
These are chain latencies to the drift loop, not steps, so it never re-places
a follower. A change is a 5 ms fade, applied once the target has held still;
until then, and while the master's compensation falls short, that follower is
shut (`muted`) rather than heard out of place. A lost or stopped follower
needs no compensation; while one opens, the master's holds. A follower on
chain A at the master's ratio needs neither and plays bit for bit.

Only processing latency is compensated, never what an IR does: a convolution's
own delay is the signal, and room-correction filters set the devices' relative
timing with it. Beyond 1000 ms the rest shows in `offset_ms` (`unaligned`),
positive when the compensation falls short, negative when the pad does. Known
limits: **keep every DAC at one rate or measure that offset** (compensation
covers the engine's chains, not the DACs, whose latency depends on their rate,
so set that follower's `trim_ms` from a measurement), and **room correction
runs at speed 1** (the compensation is source frames before the stage, so at
speed `s` it delays by its frames over `s`, and the drift loop takes the
difference: a skip after a large speed change).

**Status (`Status.outputs: OutputsStatus`):** `OutputsStatus`, `FollowerStatus`
and `PathLatency` in `ipc/outputs.rs`. Beyond those doc comments: `alignment_ms` is in
`Status.latency_ms`, not `filter_latency_ms`; a follower's `latency_ms` is its
own path, so in sync its time from the player to its DAC is
`Status.latency_ms + trim_ms + offset_ms`; `playable_rates` is every engine rate
its device plays with its chain's ratio ladder, probed at two channels when it
opens and recomputed from that probe on every config edit (empty before a probe,
after a probe that failed, and while a switched-off calibration bundle mutes it;
a probe made by an open that then failed is kept): they play at the master's
rate, so a rate missing there is one it cannot follow at; `settling` (`null` when settled)
gives why the timing may still move (`follower <device> is opening`, `the
master's alignment changed <s> s ago` for 3 s, `a follower is short of source:
the alignment grows to <ms> ms`, `the master's chain compensation is moving`),
and `measure_play` waits for it.

**Errors (`INVALID_PARAMS`, code −32602):** the ranges above; a device that is
the main one or listed twice; the `chain_patch` and `chain.<field>` errors;
`follower <device>: <refusal>` (guards or CPU admission); the per-follower and
total admission messages; `varispeed.speed is at most 1.996 while followers
play (got <value>)`; `<device> is not a follower`.

## Room calibration bundles

A **bundle** installs a room calibration across the devices in one step: per
device a filter matrix, a gain and (on a follower) a trim, from one manifest a
measurement tool writes. It is loaded atomically and removed exactly.

**Manifest** (`bundle_version` 1; unknown keys ignored): `label` (1–128
characters), `design_rate_hz`, optional `notes`, and `devices[]`: at most one
`master` part and any number of `follower` parts. Each part has `role`;
`device` (a follower's, required and not the main device, each once; optional
on the master); `gain_db` (default 0, `-60..=24`, counted by the boost cap);
`trim_ms` (default 0, `-50..=50`: a follower's, the master's must be 0); and
`matrix[]` (at least one) of `{ "in", "out", "ir", "channel"?, "gain_db"? }`,
a convolution `MatrixEntry` with `ir` a WAV relative to the manifest (or
absolute) and `channel` its channel (left out: mono). Polarity and delays live
in the IRs.

**What it maps onto:**

- the master part is one chain A convolution item, named `Room calibration:
  <label>` and tagged `"calibration": true`, where the previous one was or
  after the other items;
- a follower part is its whole `chain_patch.convolution` (one tagged item;
  other patch keys stay) and its `trim_ms`; an unlisted follower is added
  (enabled, volume 0 dB) and follows the main volume. Chain A's other
  convolution items do not reach it; its other stages follow chain A.
- Installed state: `EngineConfig.calibration` (`CalibrationConfig` in `ipc/config.rs`).
  Loading over another unloads the old one first, except a follower both
  calibrate, which stays as it is (only its convolution and trim change).
- **It stays in place on every edit:** the daemon keeps chain A's tagged item
  and each calibrated follower's patch convolution equal to the installed
  parts through `set_convolution` (a list without the item gets it back),
  `set_follower`, a preset load and `set_config`. `bundle_enable` switches it
  off without unloading; A/B compares without it.
- **The daemon owns it, and the master's item stays on the master:** the chain
  A a follower inherits leaves the tagged item out, so a master-only
  calibration never reaches another output, and a whole config keeps the
  loaded calibration and its record whatever its `calibration` field says.
- **The record follows the followers:** a calibrated follower removed drops
  out (one added again by hand is the user's); one whose patch `convolution`
  is edited keeps playing the part, and unload puts back what the edit set.

**Level.** `bundle_gain { device?, gain_db }` sets one part's level: its item's
`gain_db` (`-60..=24`; `null`: the manifest's). `device` names a follower part;
left out (or `"master"`), the master's. It is a chain edit, the boost cap
counting it (over the cap, or not a part: `bundle_gain: nothing changed: ...`). While a part's gain differs
from the manifest's, the record keeps the manifest's beside it through every
edit; a new `bundle_load` or an unload drops it. Reply `CalibrationStatus`.

**Switch.** `bundle_enable { on }` switches the calibration on or off as one
config edit. Off, chain A's tagged item (and a side B that keeps A's
calibration) is placed disabled: the main speakers play the user's own chain;
each calibrated follower is muted at runtime instead (its `enabled` kept, its
patch item still playing). A side B with its own bundle is not affected. The
guards hold the edit (a level raised while off is over the cap on: nothing
changes; off always applies). A new `bundle_load` starts it on, an unload drops
it; a preset load or `set_config` keep it. Without a calibration `BAD_STATE`
(`bundle_enable: nothing changed: no room calibration is loaded`).

**Atomic.** `bundle_load` checks the manifest and every IR file, installs the
bundle on a copy of the config and applies it as **one config edit**:
validated, held to the convolution guards and CPU-admitted per device, then
persisted. On any error nothing changes (`INVALID_PARAMS`, `bundle_load:
nothing changed: <why>`, or `bundle_load: <file problem>`).

**Unload.** `bundle_unload` removes exactly what the calibration installed:
chain A's tagged item; on each follower its trim and its patch's `convolution`
as before (an empty patch is cleared); a follower the bundle added. Volume and
following are left as they are (an unload never moves, raises or unmutes);
other edits stay. What is no longer valid to put back is skipped with a note
each. Reply `null` or `{"notes": [...]}`; `BAD_STATE` without one.

**At start-up**, a loaded calibration whose IRs are not all readable is
dropped on its own, as an unload does, and the rest of the config loads as
saved; the log names the missing file.

**Rates.** The filters are designed at `design_rate_hz` and resampled to the
graph rate. Status warns when the graph rate differs, when a calibrated
follower's DAC runs at another rate than the main device's ("Multi-device
output", known limits), and, while nothing plays, when a follower's chain asks
for another upsampling target than chain A.

**Presets.** A preset load **keeps** the calibration: it belongs to the room.
A convolution preset replaces the user's items and leaves the tagged item at
the end; a saved preset never holds it, and its `modified` flag ignores it.

**A/B.** Every side B keeps chain A's calibration unless it carries its own:
`AbConfig.calibration_b` (`AbCalibration` in `ipc/config.rs`) puts another bundle's
master part in its place. `bundle_ab { path }` sets B to chain A (an empty
patch) with the bundle at `path`, labelled `Calibration: <label>`; `null`
compares against no calibration. Level matching and shared headroom are the
defaults; the bundle's master part is checked as side B. **Known limit: A/B
switches the master only.** The followers keep playing the loaded calibration
on both sides (`notes` says so when the compared bundle has follower parts),
so two sub-plus-mains calibrations compare their mains only.

**Calls:**

| call | reply |
| --- | --- |
| `bundle_load { path }` | `CalibrationStatus`, its `warnings` holding the rate warnings, then the load's notes (a master `device` that is not the main one) and the convolution guards' warnings (`notes` stays the manifest's text) |
| `bundle_unload` | `null`, or `{"notes": [...]}` (what it could not put back) |
| `bundle_show` | `CalibrationStatus` or `null` |
| `bundle_ab { path \| null }` | `AbStatus` plus `notes` (as `set_ab`) |
| `bundle_gain { device?, gain_db \| null }` | `CalibrationStatus` plus `notes` (the guards' warnings) |
| `bundle_enable { on }` | `CalibrationStatus` plus `notes` (the guards' warnings) |

**Status (`Status.calibration: CalibrationStatus | null`):** `CalibrationStatus`
in `ipc/config.rs`; `warnings` holds the rate warnings above.

## DSP overload

Two parts keep a chain that costs more than real time from taking the engine
down (the audio thread's guard is in `architecture.md`, "Overload").

**Admission.** A change that brings a new upsampler (`set_upsampler`,
`set_config`, `set_ab`, a preset load; also a rate policy, quantum, device,
format or DSP on/off change) or a convolution change is priced where the driver
would land it: at every graph rate it would offer and the ratio a fresh open
picks there, chain A and B together. With `channel_workers` on (two cores or
more) one channel's share is counted; both count on one thread when the workers
could not start and while a follower is enabled, so enabling a follower is
admitted like an upsampler change. A follower is priced separately at its
own rate and format, with both channels on the follower thread. Its worker
reduces runtime load and leaves admission and substitute selection unchanged.
Over 90 % of a core
(`status.limits.cpu_share`) on the busiest thread is refused with
`INVALID_PARAMS`, at the landing playing now (the heaviest when nothing played
yet); the refusal names the source rate and ends `Use fewer taps or a lower
output rate.`

A convolution matrix with a cross term runs on the audio thread with the EQ
before it and is priced there in full (per-channel convolution in the channel
lanes is not priced). Where a matrix counts before or after, no change that
costs no more than the config it replaces is refused; an upsampler alone over
the share still is. Chain A's convolution, and its EQ while a matrix is
enabled, are part of the per-rate plan's key. The refusal says when the matrix
tips it over; when side B does, it names side B (`ab.chain_b.upsampler` at a
rational ratio). The figures use this machine's measured in-cache dot rate,
with a conservative floor so a busy start never refuses ordinary designs. An
edit that leaves those fields alone is never refused, and the startup config
is not checked: an overload there goes to the fallback.

**Per-rate fallback.** For the requested chain A upsampler (DSP on), the daemon
prices every landing and keeps a per-rate plan: where the design is over the
share by the estimate (`cause: estimate`) or overloaded there earlier in this
run (`cause: overload`), the engine builds the last setting that ran without
overload if it fits there, else the bypass resampler's recommended design
(`light_upsampler`). The plan acts before the rate opens, so the heavy design
is never built there; a plan change at the playing rate goes through the chain
swap. It is remade when the request, the device probe, the last setting that
ran or the overloaded rates change.

**A custom design that builds at some rates only.** Chain A's custom design is
applied when it builds at one of the landings the ladder picks for
`rate.allowed_rates` at least. Where it does not build, the plan builds
Recommended at the same target (`action: recommended`, `cause: design`, with a
plain `reason`), or a lighter stopband of it where Recommended is over the
share (`action: light_upsampler`). One selection decides what plays at each
landing: config acceptance, `check_design`, the plan, admission, the cost
table, the varispeed budget and the followers; a follower plays the fallback
the master would. A design that builds at none of the landings is refused, in
plain words. Presets and chain B are still checked at every rate.

`Status.upsampler_rates` lists the landings (empty with DSP or the upsampler
off; before the CPU is measured, only the rates where the design does not
build, priced at 0): `RateAdmission` in `ipc/envelope.rs`.
`Status.upsampler_fallback_now` is the row of the source rate playing now when
it plays a fallback there.

**Fallback.** The daemon samples the engine every 100 ms, serialized with
config edits. An overload is a second with 8 of 10 samples at `dsp_load >=
1.0`, or with at least 3 underruns at 10 % or more of the periods processed
(cumulative, across reopens), or a demotion of the audio thread off real-time
after `SIGXCPU` (latched through startup and a step's settling); a refused
demotion, or a signal at normal priority already, is no overload. A demotion
counts against the chain generation that ran then only, so one from the old
chain right before an edit never rolls the edit back. The engine then runs, one
step at a time with 2 s each, only steps the device can play.

While varispeed's stage runs, its steps come first. They leave the config alone
(a hold on varispeed) and are judged only once the audio thread acknowledges
the hold (`varispeed_off`: once the stage is gone); a demotion counts for the
step only with its generation and hold sequence or later:

- `varispeed_budget`: budget pinned at half the period, only when the measured
  load had lowered it;
- `varispeed_unity`: speed held at 1×, only when the request is faster;
- `varispeed_off`: the stage retired (the request is kept); every later step
  keeps it off.

Then the chain's steps:

0. A/B off, keeping chain A (`ab_off`), while A/B is on; every later step keeps
   it off. A new side B ends the fallback and tries A/B again;
1. the last upsampler setting that ran without overload in this run (3 s calm,
   DSP on, its chain active; the count restarts when the chain generation,
   output rate or ratio changes);
2. the upsampler off (the device plays a rate at x1);
3. the bypass path (DSP off), at x1 or through the engine bypass resampler;
4. the bypass resampler's design at the requested target and output rate
   (`light_upsampler`), only when neither lands: a device whose rates are all
   above the graph rates, or `bypass_resampler: pipewire` there.

A circuit solving at its floor's rate keeps that rate with a fixed tier,
`auto`, or `output` landing there. For a single DSP chain, sustained Class AB
pressure at the solver floor first switches that output to the Reduced work
cap. This requires stage timing from the load or underrun trip. Floor-rate
Class AB work must take at least 10% of the period, at least as much as the
upsampler, and at least half the measured circuit time. Followers judge
pressure from their own period timing and PCM misses over a window of ten
polls with evidence. Eight late polls are required, and a majority of the
timed late polls must attribute the pressure to Class AB. PCM misses without
render timing can add pressure. Polls during PCM re-priming with neither
timing nor a new miss leave the window alone. A demotion without stage
attribution follows the ordinary ladder.

After a two-second settling window the output restores Extended following
30 consecutive fresh polls with no Class AB cap denials or deadline pressure
attributed to the floor-rate amp. The main output attributes hot render polls
and sustained underruns using the overload stage shares. Followers use their
timed late polls and PCM misses. Polls without fresh playback evidence break
the recovery streak. Each Class AB overload within 30 seconds of a return to
Extended doubles the required calm stretch, from 3 seconds up to 60 seconds.
After 60 seconds in Extended without another trip, the requirement returns
to 3 seconds. Mode changes leave the saved configuration and DAC rate intact.
Optional
`Status.class_ab_work_cap` and `FollowerStatus.class_ab_work_cap` report the
applied mode (`extended` or `reduced`) on eligible live paths. Followers
confirm the mode after a full audible PCM write. Existing load, xrun, clip
and fallback meters continue to describe playback.

The main output reports continuing hot-floor overload in
`Status.circuit_floor` (`action: circuit_floor`, `applied: true`, stage
`harmonics`). It can appear alongside an earlier step in `Status.overload`,
such as `ab_off`. The message names the circuit, cause and floor and suggests
the fitted Approximation. The runtime notice clears on work-cap recovery or
when the request, playback format, or installed chain changes. The
independent clean-signal admission probe continues to use fixed Extended.

A step is committed only when the engine accepts its config. Each accepted
config and each new DAC behind the same name starts an attempt, ready (and
`applied`) once its chain landed with the engine neither switching nor in
`Error`; it fails on an `Error` only when the device answered a probe during
it, or after ten seconds streaming still in `Switching` (with nothing
streaming the step is judged anyway). A refused or failed step moves on, as
does one that no longer lands: the next that plays there, lighter first, each
at most once per device and policy. With none left the fallback ends and the
request runs, re-asked every 2 s if the engine refuses. The saved config is
unchanged; the fallback holds until the upsampler, the output or A/B changes
(after a bypass any DSP setting, after a varispeed step also DSP on/off or a
new varispeed request), or the daemon restarts. Other edits apply on top; a
refused edit leaves it as it was.

The chain's steps are per source rate: when the DSP sink plays another graph
rate than the one the step was made for, the fallback ends, the request runs
there judged afresh, and the rate left counts as overloaded (`cause:
overload`), so the per-rate plan builds a lighter design there next time. A
step made while the per-rate plan's own design ran holds across rates.

Each step logs one line and sends an `overload` event when the engine accepts
it (`applied: false`), and another when the audio thread runs it (`applied:
true`). `Status.overload` carries it while in effect (`null` otherwise):
`OverloadReport` in `ipc/envelope.rs`, whose `message` names the cause. `avdsp ctl status`
prints `overload:`.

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

## Filter designs

Two calls let the app edit a design before it is applied; neither changes the
config. `resolve_design { preset }` expands a catalogue preset (any
`FilterPreset` name or `"recommended"`) into a `FilterDesign` for "Edit as
custom", `based_on` naming it; an unknown name is `INVALID_PARAMS`.
`check_design { design, target?, source_rate? }` returns `DesignCheck` (`ipc/analysis.rs`):
field bounds and, at each rate, the ratio rules and budgets (`feasibility`), no
kernel designed, so it answers in well under a millisecond and can run as the
user types.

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
`window` for a band, phase or attenuation it cannot keep, `design` otherwise.
No rate is checked after a bound fails; a design that builds nowhere gets one
plain refusal under its first rate's field. `notes` and `advice`/`fixes` are
`RateNote` and `DesignAdvice` in `ipc/analysis.rs`; a failing fix is not offered.

`set_upsampler`, `set_config` and `upsampler_response` name the field the same
way in a refusal (`chain.upsampler.design.length: 1,279 taps is too short ...`).

## Upsampler response

`upsampler_response` builds the real `dsp_core::resample::Upsampler` for a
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
- The response is the filter's own.
  `design` and `plan` (its `DesignPlan`) are omitted at x1; `bounded_peak_db`
  needs the designed kernel, so only this reply has it. With upsampling off the
  reply is flat (`ratio 1`, impulse `[1.0]`).
- At a fractional or decimating ratio `ratio` is 0 and `rate_ratio` is the
  external ratio. The response runs to the Nyquist of the external
  prototype grid (`source_rate * rate_ratio.up`). With an FFT primary and
  bridge, the response combines the two FIRs and accounts for the samples
  retained on that grid. `latency_samples` includes the primary FIFO, FIR
  and bridge delay, rounded once in DAC frames.
- A staged `DesignPlan` reports primary grid terms and taps, with a
  `bridge` object giving the intermediate rate, reduced ratio from there
  to the DAC, taps and delay in intermediate frames. The memory and CPU
  fields cover both stages. `status.fractional_bridges` gives the active
  geometry for sides A and B, with null entries for sides without a bridge.
- Saved designs keep their configured lengths. A design that previously
  exceeded the direct limits can now play at its saved length where the
  staged path fits. The per-rate fallback and reason still apply when the
  design cannot build.

## A/B, self-test and device release

- `set_ab` configures side B (or disables A/B with `null`); `AbConfig` is in
  `ipc/ab.rs`. Both chains run all the time; `ab_select` switches with a crossfade
  (default 10 ms). The reply is `AbStatus` plus optional `notes`.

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

- `self_test` plays a known signal through the Direct path and compares an
  FNV-1a hash of the expected samples with the bytes handed to ALSA
  (`SelfTestResult`).
- `release_device` gives the DAC back to WirePlumber and idles the engine;
  `acquire_device` takes it again; both complete after the hand-off (see
  [pipewire-driver.md](pipewire-driver.md)).
- `list_streams` returns the playback streams (`StreamInfo`), as the `streams`
  event does; `volume_db` is the level `set_stream_volume` sets.

## Measurement

`measure_play` plays a WAV file straight to chosen output channels for an
external tool (a room-correction sweep, a timing chirp): every other stream is
muted, auto-muting DACs are kept awake, and the reply and `measure_status` say
where and when it played. It works on the main device and on followers;
`MeasurePlayRequest` and `MeasureStatus` are in `ipc/measure.rs`. The file is at most
600 s long.

The file enters at the chain's output (`bypass`) or its input (`active`):

- `"bypass"` (default): the stages are skipped. On the main device the file is
  written after the chain at the device's output rate with the main volume's
  digital gain, and the limiter,
  headroom, quantizer and dither are skipped, so at unity volume its samples
  reach the device exactly. On a follower it enters at its stage input (the
  drift loop's resampler, so it follows the master's clock) and leaves around
  the follower's chain at the follower's `volume_db` alone; that needs the
  device at the graph rate (x1), else the run ends in an error naming the rate.
  The file may peak at **-3 dBFS**: nothing limits it.
- `"active"`: the file enters at the chain's input and runs through every
  stage, the limiter and the quantizer (a verification run), with the chain
  setting the level as for music.
- **The ceiling.** From its lead-in to its drain nothing a measuring device
  sends its DAC goes above **-1 dBFS**, either mode: the file and keepalive on a
  routed channel and the device's whole output, music included. Clamped samples
  are counted and named in `notes`.
- The file keeps the device's timing: it starts where that device's path plays
  source frame `source_frame`, so alignment, `trim_ms`, lateness and the drift
  loop apply as to music; `bypass` skips the chain's latency, `active` includes
  it.
- `mute_others` (default `true`): the source is muted before anything else sees
  it, followers included, over a 10 ms ramp, from the lead-in's start until the
  file has left every DAC. A routed channel carries only the file and the
  keepalive, crossfaded over 10 ms and back.
- `keepalive_db` (default `-100`, -140 to -60, `null`: none) and `lead_in_ms`
  (default 2000, 1500 to 10000):
  uniform noise at that RMS under the file and alone for the lead-in, so a DAC
  that mutes on digital silence does not swallow the start. It goes after the
  chain in both modes: in `active` at the chain's input a low-pass chain could
  take it down and let auto-mute engage between sweeps. It has no dither of its
  own.

Before it plays, `INVALID_PARAMS` for a file above **-3 dBFS** in `bypass` or
**-1 dBFS** in `active` (after resampling too), a non-finite sample, more than
64 M samples (the file and every device's buffers, before any is built), a bad
route, a wrong channel count or a value out of range; `BAD_STATE` for a second
run, DSP off or varispeed on.

It plays through a silent PipeWire stream of its own ("Audivane measurement",
node `audivane_measure`) so the graph runs, and the engine leaves that stream
out of its rate choice. Before it arms it waits until, for 0.5 s together, the
engine plays the DSP sink at a steady rate, the multi-device timing has settled
(`outputs.settling` is `null`) and every routed follower is heard, one not heard
for **10 s** ending the run in `error` naming it. Every wait ends at 30 s:
`the engine was not ready within 30 s: <what it waited for>`. A capture tool
should find the stimulus over the whole capture, not in a fixed window after the
call.

Where the file's rate differs from a device's injection rate it is resampled
offline for that device (a `notes` entry says so), and a device whose thread
finds a job built for another refuses it: the run ends in `error`.

`MeasureStatus` and its sub-types are in `ipc/measure.rs`, `devices` with the main device
first. `start_time_ns` is when file frame 0 leaves the device queue
(`CLOCK_MONOTONIC_RAW`), for comparing devices and a capture on the same clock;
the DAC's own delay is not in it. `frames_played` is what was fed to the
injection point, not what the DAC played. `continuity` adds a note when a step
(or residual) exceeds 1 ms and 8 times the jitter; the run still ends `done`.
It sees a step the host sees, not a drop inside the DAC.

**Ending.** A device is drained once its DAC has played the last frame the
measurement touched (the injection's end, the resampler's or chain's tail, its
queue). The run ends `done` once every device has drained, then the mute ramps
back; `measure_stop` fades over 5 ms and ends `stopped`. A device that does not
drain within its tail, its queue and 2 s ends the run in `error` naming it (the
mute lifts anyway), as does a fault, even after a stop, the engine leaving the
DSP path, a rate change, the master's alignment step, an underrun or reopen, a
follower losing its lock or stepping, an `active` run's follower being shut, a
routed chain swap while it plays there (`bypass`: only one that changes
latency), a worker missing its deadline during `active`, varispeed or Keep pitch
starting, no progress for 2 s, or the daemon exiting. In `bypass` on a follower
with `mute_others` off and a chain with latency, the music dips for the chain's
latency when the tap hands back.

**Real time.** The job is built on the control side and handed over through a
lock-free slot (a stalled thread's job is dropped later, off the audio threads);
nothing on the audio threads allocates, locks or frees
(`tests/processor_no_alloc.rs`). A worker that stalled just before the run armed
is not caught. The scoped API can bind the main device and calibration at arm.

CLI: `avdsp ctl measure play`, `status` and `stop` (`--help` has the options);
`play` exits 1 when the run ended early.

### Scoped measurement runs

`status` advertises `measure_run: true` when the daemon supports this API.
`measure_run` takes an `op` in its parameters. All replies include `instance`,
which changes on each daemon start. A successful IPC envelope contains the
operation reply under `ok`, including typed measurement errors.

| Operation | Parameters in addition to `op` | Result |
|---|---|---|
| `reserve` | Optional `client` label and `nonce` | `reserved` with `run_id` and the remaining `expires_in_ms` |
| `play` | `run_id` and the ordinary `measure_play` fields, plus optional `ceiling_dbfs` and `expect` | `status` with the accepted run |
| `status` | `run_id` | `status` with the selected run |
| `stop` | `run_id`, or `nonce` with `client` | By ID, `stopped`, `already_ended` or `cancelled_before_start`. By nonce, `cancelled_before_start`. Each includes the selected run's status. |

Reserve immediately before submitting playback. A new reservation gives the
caller 15000 ms to start the run. Use a fresh random `nonce` for each intended
reservation and reuse it if the reply is lost. When the live reservation has
the same nonce and client label (an omitted label also matches), Reserve
returns its existing ID and remaining time. The original expiry holds. After
expiry or cancellation, a retry can acquire a new reservation if the slot is
free. A run already claimed by Play occupies the slot, and Reserve returns
`busy` with the occupying ID and client in `status`. Play and Reserve never
queue. Both optional strings must contain 1 to 64 bytes and no control
characters.

If the Reserve replies were lost, finish any outstanding Reserve attempts
and send Stop with the same `nonce` and `client` label. This revokes a
matching live reservation and returns its ID in `status.run_id`. Stop by
nonce returns `unknown_id` without a `reason` if there is no matching live
reservation, including after Play claims it or the reservation expires. A
Reserve processed after Stop can create a fresh reservation with that nonce.
Use `run_id` to stop a run that Play has claimed.

Stop by ID waits up to 25 s for the selected run to settle. Successful `stopped`,
`already_ended` and `cancelled_before_start` replies always carry
`status.output_ended: true`. If Stop's wait expires or the output drain
cannot be confirmed, the reply is `stop_unconfirmed` with
`status.output_ended: false`. That value means silence is unconfirmed. An
explicit ceiling stays in force and holds the slot until the old output
drains or closes.

The daemon keeps 16 terminal results for scoped lookups. When a scoped ID
can no longer be found, `unknown_id` has `reason: "evicted"` if this instance
issued that ID and its terminal result aged out. Use this as confirmation
that the ID has left the measurement slot. The original result and drain
confirmation come from the retained terminal reply. `reason: "never_issued"`
means this instance never issued that ID, including IDs issued by a previous
daemon. Compare `instance` with the value from Reserve to detect a restart.
Expired, used and revoked IDs cannot start playback again. Treat the ID as an
opaque string.

An operation error has `result: "error"`, a `code`, a human-readable `message`,
and `status` when relevant. Codes include `busy`, `cancelled`, `duplicate_id`,
`reservation_expired`, `unknown_id`, `over_ceiling`, `precondition_failed`,
`route_invalid`, `device_lost`, `stop_unconfirmed`, `invalid_params` and
`playback_failed`. An expired or revoked reservation reports its more specific
code while it is retained. Without a reply, confirm the outcome by ID.
Device loss ends a run and never restarts it.

A run status keeps the device timing, continuity and drain information and
includes `run_id`, `instance`, the optional `client` label and the terminal
`result` (`done`, `stopped`, `cancelled` or `error`). A failure has
`error_code` and `error`. `output_ended` reports whether the run's queued
output was confirmed drained or dropped. Unnamed `measure_status` still
returns the playing or last submitted run, and unnamed `measure_stop` still
stops the occupying run or revokes its reservation.

`ceiling_dbfs` is a finite value at or below -1 dBFS and applies to both
modes. It bounds the complete measurement device output at the packed PCM word,
including active processing, digital volume, bypass resampling and keepalive.
It describes sample peak at the digital output. A supplied ceiling must be a
finite JSON number. Omitting the field retains the
ordinary -1 dBFS clamping behavior. With an explicit ceiling, the first
crossing is bounded before output and the run then fades out and ends with
`over_ceiling`. The capture is invalid. Each device reports its submitted
`peak_dbfs` (null if silent) and, if it crossed, an `over_ceiling` object with
`ceiling_dbfs`, `pre_cap_peak_dbfs` for the offending PCM block and `at_s`
from that device's measurement lead-in. A main-output bypass run with the
other streams muted also checks its prepared file and keepalive at the current
digital gain before arming. A refusal includes `ceiling_preflight` with the
estimate, `by_db` and gain. Active runs enforce the ceiling at output.

`expect.main_device` pins the main output to its resolved name even if that
name could also resolve as a follower. `expect.calibration_revision` on
an active run pins the selected and enabled calibration. It is the opaque field
of the same name returned by `bundle_load` and `status.calibration` and includes
the daemon instance. A reload, a change to the calibration or its gains,
enabling or disabling it, or a change of A/B selection invalidates the old
revision. Both expectations are checked before audio arms. A
`precondition_failed` reply includes `reason` on the operation error or on
the failed run status. Its value is `main_device` for a main output mismatch,
`calibration` for a failed calibration check, or `configuration` if an
engine-side configuration change could not be attributed to either check.

The CLI prints structured replies with `--json`. Reserve, targeted Stop and
targeted Status print the operation reply. Blocking `play --id` prints a
single reply with `result: "status"` and the final `status`, including all
device timing fields and the run's own `status.result`. A command failure
prints `result: "error"` with `code` and `message`. Daemon replies also carry
`instance`. Play exits nonzero after a refusal, an error, or an early stop.
Untargeted Play continues to print the final status directly. Successful
targeted Stop exits zero. A new CLI reports `unsupported` if an older daemon
rejects the scoped method.

```text
avdsp ctl measure reserve --client roomcal --nonce TOKEN --json
avdsp ctl measure play FILE --id ID --route master:0 --ceiling-dbfs -18 --json
avdsp ctl measure play FILE --id ID --route master:0 --active --ceiling-dbfs -18 --expect-main-device hw:CARD=USB,DEV=0 --expect-calibration-revision REV --json
avdsp ctl measure status --id ID --json
avdsp ctl measure stop --id ID --json
avdsp ctl measure stop --nonce TOKEN --client roomcal --json
```

## Upsampling CLI

`avdsp ctl upsample` and `avdsp ctl design resolve` / `design check`; their
`--help` lists the flags. `design check` prints each refusal, the advice, the
fixes and each rate's plan, and exits 1 when the design is refused. `status`
prints when a rate plays Recommended instead of the requested filter, and lists
the rates that do.

## Tests

How to run the daemon and IPC/CLI suites (and what they cover):
[DEV.md](../DEV.md#build-and-test).

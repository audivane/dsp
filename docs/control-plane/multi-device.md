# Multi-device output

[Daemon control plane](../control-plane.md)

## Multi-device output

The engine's device (the **master**) plays as always. **Followers** play the
same source on other DACs, each on its own thread, in sync through a drift
loop, each with its own instance of the master's chain or its **own chain** (a
patch over it). Linux followers are ALSA devices; Windows followers are
WASAPI exclusive render endpoints in both setup modes (see
[Windows followers](#windows-followers)).

**Maximum extra outputs.** `outputs.max_followers` is an unsigned 32-bit
integer outside presets. It defaults to 3, including for older configs.
`set_config` replaces the whole config. If an older client or backup omits
`outputs.max_followers`, the limit resets to 3. This can reopen parked outputs
muted or park saved outputs beyond the first three.

An invalid value on disk falls back to 3 with a warning. If the saved
outputs cannot run at that limit, for example because varispeed exceeds
1.996 or a follower exceeds its individual processing budget, the daemon
saves 0 instead and keeps the followers parked and muted. Zero means main
only and survives restart. The limit alone reserves no hardware or memory.

- `get_follower_limit` takes no parameters (`avdsp ctl follower limit`).
- `set_max_followers` takes `{"max_followers":2}` to set the limit to two
  (`avdsp ctl follower limit 2`).
- Both return `FollowerLimit`, for example
  `{"max_followers":2,"suggested_max_followers":0}`. The second field is
  omitted unless estimated aggregate CPU use exceeds the budget. It gives
  the largest number of consecutive followers from the start of the list
  that fit alongside the master at every allowed rate. This approximate
  recommendation uses configured devices within the limit and is never
  applied automatically. Read `outputs.followers` for the saved list.

The first N entries count, including muted followers that keep their clocks
running and unplugged devices. Later entries report `state: "parked"` in
`status.outputs.followers`. They retain their IDs, EQ, routing, trim and level
with `enabled: false` persisted. Their hardware closes and they take no part
in processing, measurement, live volume updates, clock tracking or CPU estimates.
Raising the limit or removing an earlier entry brings them back muted.
Check the level before enabling them. Adding at capacity or enabling a parked
entry fails. Disable an active calibration before parking a required output.
Installing or enabling a bundle that would need a parked output fails.

**Config** (top level of `EngineConfig`, `#[serde(default)]`, no followers):
`OutputsConfig` and `FollowerConfig` in `ipc/outputs.rs`. Beyond those doc comments:

- `device` is an ALSA `hw:` device on Linux or a render endpoint ID on Windows. Each output can be used only once, including the master.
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
  naming the rate), the individual follower budget, and the convolution guards (a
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
  (twice, for a swap) must fit 800 M MAC/s per channel of one thread.
  The aggregate estimate across available cores is advisory. More devices
  consume CPU and memory and can cause dropouts.
- Master chain edits reach every follower except where `chain_patch`
  overrides them (see follower EQ below). A/B stays on the master; followers
  mute while the master plays Direct or with DSP off.
- While any follower is within the limit, an enabled varispeed's `speed` is at most
  **1.996**.

**Live call (`set_follower`).** Adds, edits or removes one follower by
`device` and returns `OutputsStatus`. A new manual addition starts muted
(`enabled: false`) and follows the master (`follow_volume: true`). The daemon
captures the effective main level once for both `volume_db` and
`follow_ref_db`, so the initial offset is zero. Explicit settings take
precedence. Check the level before enabling with
`avdsp ctl follower DEVICE --enabled on`. Existing saved levels, returning
calibrated followers and bundle installs keep their own level rules.

Omitted fields on an edit keep their values. A supplied `chain_patch`
replaces the entire patch, including EQ ownership. Only `chain_patch`
accepts `null` (like `{}`, it clears the patch). Use `period_ms: 0` to restore
the default period. Use `remove: true` to remove a listed device.

For queued edits and removals, send the optional `if_output_id` with the
`device` from the same `get_config` or `get_output_eq` snapshot. Under the
mutation lock the daemon requires an existing follower with that exact
device and nonempty ID. If the ID is empty or mismatched, or the follower
has been removed, renamed or replaced, the daemon returns `STALE_REVISION`
without changing any outputs. Refresh the list before editing again.
Explicit `null` is invalid. Omit the guard for manual adds.
Unguarded edits keep the existing behavior of adding an unlisted device.
Older daemons can ignore unknown fields, so the guard requires daemon support.

**Follower EQ.** Each follower has a persistent, daemon-issued `output_id`.
It survives device renames, reordering and restart. Older configs get IDs
on migration. Removal retires the ID, even if the same DAC returns.

- `get_output_eq` takes no parameters and returns `OutputEqState` with an
  opaque string `revision` and a `followers` array. Each entry has `output_id`,
  `device`, `mode` and `profile` (the effective `EqProfile`, or `null`).
- `set_output_eq` takes `output_id`, `revision`, `mode` and, for `own` only,
  a full `profile`. It returns the updated `OutputEqState`. It preserves
  other patch keys, including calibrated convolution. An unknown ID never
  creates a follower. The daemon checks the revision under the edit lock.
  After `STALE_REVISION` (including a daemon restart), inspect the new state
  before deciding whether to edit again. The CLI never retries the write.

| Mode | Stored EQ and behavior |
|---|---|
| `inherit` | No `chain_patch.eq`. Follows chain A's EQ. |
| `off` | `chain_patch.eq` is `null`. No EQ on this follower. |
| `own` | `replace_eq: true` and a complete `chain_patch.eq`. Omitted tone and per-ear settings stay absent even if chain A changes. |
| `custom` | Existing EQ object merged over chain A with `replace_eq: false` (the default). Read-only mode. Choose `own` to copy the resolved result or `inherit` to reset. |

Run `avdsp ctl follower eq list` for IDs and the revision. Use the revision
from the state you inspected for each edit. These edits are alternatives.
With `--json`, `show` keeps the revision and filters the array to one entry.

```sh
avdsp ctl follower eq show "$id"
avdsp ctl follower eq inherit "$id" --revision "$rev"
avdsp ctl follower eq off "$id" --revision "$rev"
avdsp ctl follower eq own "$id" --revision "$rev"
avdsp ctl follower eq own "$id" --revision "$rev" --profile profile.json
```

Without `--profile`, `own` copies the effective EQ and fails if it is absent.
Supply a JSON file or inline profile such as `'{"version":2,"bands":[]}'`
to start from a specific profile.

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
`follower <device>: <refusal>` (guards or CPU admission); adding at capacity,
enabling a parked device or splitting an active calibration; `varispeed.speed is at most 1.996 while followers
play (got <value>)`; `<device> is not a follower`.

### Windows followers

A Windows follower is a render endpoint opened in WASAPI exclusive mode on
its own thread, with the same drift loop, chain, EQ, trim, levels, output
pair, parking and limit as on Linux. The main DAC stays the clock master.
Both setup modes (Player and System-wide) play followers.

- **Support.** `status.windows_endpoints.followers_supported` is `true` when
  the engine plays Windows followers. Engines that predate it send nothing:
  treat that as unsupported and offer no follower controls.
- **Identity.** `set_follower` takes the endpoint ID from `list_devices`, or a
  friendly name exactly one active endpoint has; the engine stores the ID. A
  name two endpoints share is refused (`choose it by endpoint ID`). An
  Audivane input, the main output under another spelling (it may be saved by
  name) or a second entry for one endpoint is refused. A saved ID whose
  endpoint is gone stays saved and silent with its slot and calibration until
  it returns; another endpoint with the same name never takes its place.
- **Exclusive hold.** A follower holds its endpoint exclusively while it is
  within the limit, even muted (`enabled: false`), to keep its clock in sync.
  Other apps cannot play on it meanwhile. `release_device` closes the main
  DAC and every follower; removing the follower frees its endpoint.
- **Rates.** A follower plays the heard input's DSP rate and negotiates its
  own DAC, so it may convert to another physical rate than the master's
  (`device_rate`). A rate missing from its `playable_rates` is one it cannot
  follow; the master keeps playing and the follower reports why.
- **Failures.** A busy endpoint (another app holds it exclusively), an
  unsupported rate or a removed device leaves the follower `off` or `lost`
  with `error`; the master keeps playing and the follower retries with a
  bounded backoff. Losing the main DAC silences every follower until the
  main recovery policy reopens it; they rejoin with fresh timing and a fade.
- Direct and DSP off play on the main DAC only, as on Linux. A/B stays on
  the main DAC.

```sh
avdsp ctl devices
avdsp ctl follower add '{0.0.0.00000000}.{6c1d2a0e-0000-0000-0000-000000000000}'
avdsp ctl follower '{0.0.0.00000000}.{6c1d2a0e-0000-0000-0000-000000000000}' --enabled on
avdsp ctl follower remove '{0.0.0.00000000}.{6c1d2a0e-0000-0000-0000-000000000000}'
```

On Linux the same commands take an ALSA device such as
`hw:CARD=USB,DEV=0`. In PowerShell keep the single quotes around an
endpoint ID.

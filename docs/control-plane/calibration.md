# Room calibration, uploads and measurement

[Daemon control plane](../control-plane.md)

## Room calibration bundles

A **bundle** installs a room calibration across the devices in one step: per
device a filter matrix, a gain and (on a follower) a trim, from one manifest a
measurement tool writes. It is loaded atomically and removed exactly.

**Manifest** (`bundle_version` 1; unknown keys ignored): `label` (1–128
characters), `design_rate_hz`, optional `notes`, and `devices[]`: at most one
`master` part and any number of `follower` parts. Each part has `role`;
`device` (required and unique for followers, optional on the master);
`gain_db` (default 0, `-60..=24`, counted by the boost cap);
`trim_ms` (default 0, `-50..=50`: a follower's, the master's must be 0); and
`matrix[]` (at least one) of `{ "in", "out", "ir", "channel"?, "gain_db"? }`,
a convolution `MatrixEntry` with `ir` a WAV relative to the manifest (or
absolute) and `channel` its channel (left out: mono). Polarity and delays live
in the IRs. Each follower must resolve to an output distinct from the main
device and the other followers.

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
- **The record follows the followers.** Removing a calibrated follower sets
  its part aside. Adding the same device restores its filters, gain and trim.
  USB identity follows card renames. A part without a recorded identity uses
  the device ID. A returned slot belongs to the user. If the bundle originally
  added it, the saved level and main-volume following return too. The removed
  record stores the follow choice as `follow_volume` independently of the
  level and its reference. An explicit follow choice or level in the
  `set_follower` re-add takes effect on the returned slot. The record saves
  any edited or newly supplied patch convolution and re-add trim for unload.
  Replacement bundles keep explicit removals of the same DAC and update
  their stored parts. Saved manifest bindings identify the DAC across ALSA
  name changes, including after a rejoin. Replacing a loaded part preserves
  its main-volume reference for future rejoins. Unload discards set-aside parts.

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

**At start-up**, a removed part stays set aside. A missing IR on a removed
part is logged and prevents its return until the IR is readable. A missing
IR on an installed part unloads the bundle and keeps the rest of the config;
an unreadable `ab.calibration_b` master IR drops side B's calibration the
same way, and chain B is rematerialized so it keeps no stale copy.
For older records, the daemon recovers missing follower slots from unique
matrix references in the saved manifest. If a replacement could displace an
identity-bound follower whose original slot could not be recovered, the
daemon reports the unresolved binding and keeps the loaded bundle.

**Rates.** The filters are designed at `design_rate_hz` and resampled to the
graph rate. At bundle load the daemon finds the lead before the first tap above
−60 dB relative to each IR's own peak. It keeps a 0.25 ms margin, cuts a common
duration on the native grids, and limits the gain-weighted discarded response
of each matrix row to 0.001 of that row's weighted entry peaks. The daemon
checks the error on the resampled grids too. A bundle retains the same cut at
restart and when a follower returns. A saved cut is tied to the WAV samples
it was computed from. Reload the bundle after replacing those samples.
`removed_lead_ms` reports the cut.
`conv_latency_ms` includes the resulting bulk delay and the partition block.
Status warns when the graph rate differs, when a calibrated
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
switches the master only.** Each bundle computes its own shared cut. The
two master sides compensate the difference in cuts during the comparison.
The followers keep playing the loaded calibration
on both sides (`notes` says so when the compared bundle has follower parts),
so two sub-plus-mains calibrations compare their mains only.

**Calls:**

| call | reply |
| --- | --- |
| `bundle_load { path }` | `CalibrationStatus`, its `warnings` holding the rate warnings, then the load's notes (a master `device` that is not the main one) and the convolution guards' warnings (`notes` stays the manifest's text) |
| `bundle_unload` | `null`, or `{"notes": [...]}` (what it could not put back) |
| `bundle_show` | `CalibrationStatus` or `null` |
| `bundle_ab { path \| null }` | `AbStatus` plus `notes` (as `set_ab`) |
| `bundle_gain { device?, gain_db \| null }` | `CalibrationStatus`, its `warnings` holding the rate warnings then the guards' warnings (`notes` stays the manifest's text) |
| `bundle_enable { on }` | `CalibrationStatus`, its `warnings` holding the rate warnings then the guards' warnings (`notes` stays the manifest's text) |

**Status (`Status.calibration: CalibrationStatus | null`):** `CalibrationStatus`
in `ipc/config.rs`. Removed parts have `installed: false`. `warnings` holds
the rate warnings above.

## Uploads

Uploaded files live in `<data>/files/<kind>/` (`UPLOAD_KINDS` in
`protocol::ipc`: `ir` and `binaural` files, and `room` bundles as one folder
each). The engine owns their listing and removal; the web gateway proxies
both calls (`files_list`, `files_remove`) on its own engine connection, not
`daemon_call`. Upload writing stays in the gateway.

Files named outside that folder are snapshotted into it when an edit
accepts them (`bundle_load`, `bundle_ab`, `set_convolution`,
`set_crossfeed`, `set_ab`, `set_follower`, `set_config`): a room bundle
lands in `<data>/files/room/<label>/` with a rewritten `bundle.json`, an
IR in `ir/`, a binaural set in `binaural/`, links dereferenced and
identical content deduped. The config then names the copy, so the
original may be moved or deleted. Preset load and save also snapshot the
convolution and stereo files covered by the preset and store the managed
paths in the preset. A rejected edit removes new copies unless another
edit has reserved them or a config or preset references them.

At startup the daemon clears its own staging folder
(`<data>/files/.daemon-partial`), leaving the web gateway's `.partial`
alone. It migrates readable external files in the chain, A/B, follower
patches and calibration and saves the rewritten config. Missing files
retain the usual error handling. An unrelated whole-config edit can keep
an unchanged unavailable path. Startup also drops an unreadable `ab.calibration_b` (side B's
own calibration), like an unreadable loaded calibration.

**`uploads_list`** (`→ UploadsList { folder, entries: [UploadEntry] }`) is
read-only beyond a config snapshot. `UploadEntry` has `kind` (`ir`,
`binaural` or `room`), `name`, `path`, `bytes`, `files` (1 except a room
bundle's file count), optional `label` (a room bundle's manifest label) and
`uses: [UploadUse]`. `UploadUse { kind, detail? }` has `kind`:

- `convolution`: a chain convolution item (`ir_path` or `matrix[].ir_path`);
- `crossfeed`: a crossfeed `binaural_path`;
- `ab_b`: the A/B side B chain as the engine materializes it from `ab.b`
  onto chain A (a patch or a stored chain);
- `follower` (`detail`: the device): a follower's materialized chain
  (`chain_patch` merged onto chain A);
- `calibration`: the loaded room calibration: its manifest `path`, master
  part, every follower part (installed and set-aside `removed`) and every
  follower's saved `restore.convolution` (read item by item, as unload puts
  it back);
- `calibration_b`: A/B side B's own calibration (`ab.calibration_b`):
  its manifest path and master part;
- `preset` (`detail`: the preset name): a stored preset whose covered parts
  name the file (convolution or crossfeed), global or page-scoped.

`referenced_files(&EngineConfig)` in [`control/uploads.rs`](../../crates/daemon/src/control/uploads.rs)
collects the config references from the typed and materialized chains the
engine plays (the same materialization as playback, with the raw patch as
a conservative fallback for a hand-edited patch the typed merge refuses);
the service adds stored presets for listing and removal. Path identity is
the shared [`platform::identity`](../../crates/platform/src/identity.rs):
canonical paths (links, `.`, `..` and separators resolved, names as stored)
and device/inode on Linux; a relative or unresolvable config path names
every upload with the same last name, ignoring case, except that a file
inside a room bundle folder requires the bundle folder name to match too
(manifests share `bundle.json` and calibration bundles commonly share IR names like `F_<x>.wav`), so a
missing manifest or shared IR name does not mark every bundle in use. A
room bundle in `room/` is one folder per bundle, placed by the web gateway
from an upload set with one no-replace folder rename; the engine lists every
file of the folder and removes the folder as a whole. Entries are sorted by
kind name and lower-case name.

**`uploads_remove { path, ignore_presets? }` → `null`** removes one upload
or room bundle, or changes nothing:

1. `try_lock` the build slot (`chain_edit`, lock order build slot then
   mutation). If a filter build holds it, answer `BAD_STATE` "A filter is
   still building. Try again in a moment." at once, never delaying the edit.
   This closes the staged-edit race: an edit building off the mutation lock
   keeps the slot until it commits.
2. Take the mutation lock. Check the path rule: after canonicalisation it
   must be `<data>/files/<kind>/<name>` with the configured folder, kind
   folder and target plain (not links), no hidden name, no `.partial`, and
   a file only in `ir`/`binaural` or a folder only in `room` (a file inside
   a bundle folder is refused; bundles go whole). Anything else is
   `INVALID_PARAMS` "That file is not in this box's uploads.". A missing
   target of that shape is `INVALID_PARAMS` "That file was already
   removed.". Compare every file of the target (`referenced_files` plus
   presets) with the current config and presets. Any live use answers
   `BAD_STATE` "In use: <uses joined by ", ">" (for example "In use:
   Convolution, A/B side B"), naming `Follower: <device>` and `Preset:
   <name>` uses. A preset use alone also refuses unless `ignore_presets:
   true`; live uses always refuse.
3. Rename the target to `<data>/files/.removing-<nonce>` (same file system,
   hidden, never listed). A failed rename answers `IO` with the OS text.
   Release both locks, then delete the `.removing-*` target. A select or
   edit arriving after the rename fails its file check with
   `INVALID_PARAMS`, and no config can commit a reference to the file.
4. At start and after each removal, the engine deletes leftover
   `.removing-*` entries at the uploads folder root.

Nothing here runs on the audio thread; removal takes the slot without
waiting, performs a config walk, preset read and one rename, and deletes
after releasing the locks. `uploads_list` never changes state.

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
([`processor_no_alloc/measurement.rs`](../../crates/daemon/tests/processor_no_alloc/measurement.rs)).
A worker stall immediately before arm can escape detection. The scoped API
can bind the physical routes, main device and calibration at arm.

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
revision.

`expect.output_pairs` pins the physical mapping of every routed device. Pass
an object keyed by resolved device name, with a zero-based `[left, right]` pair
for each. For the main output use `status.measure_output_device` on Windows
and `status.device` on Linux, even when the route uses `"master"`. Windows
reports the open WASAPI endpoint's ID because a friendly name can refer to
different endpoints. Confirm the route with the endpoint open. The default
pair is `[0, 1]`. For example,
`"output_pairs": {"hw:CARD=USB,DEV=0": [2, 3]}` expects the main device to use
physical outputs 3 and 4. The accepted routing and the open PCM must match at
arm. EQ, volume and filter edits do not change this check. A routing edit
reverted before arm is allowed when the open outputs also match. Omit the
field to use ordinary route resolution.

Clients should check `status.measure_output_pairs: true` before sending this
expectation. Save the pairs when the destinations are confirmed and pass those
same pairs with the request. The CLI checks the capability on the playback
connection when given the repeatable `--expect-output-pair DEVICE:LEFT:RIGHT`
option with `--id`.

Expectations are checked before audio arms. A
`precondition_failed` reply includes `reason` on the operation error or on
the failed run status. Its value is `main_device` for a main output mismatch,
`calibration` for a failed calibration check, `output_pair` for a failed
physical routing check, or `configuration` if an engine-side configuration
change could not be attributed to a specific check.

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
avdsp ctl measure reserve --client cal-client --nonce TOKEN --json
avdsp ctl measure play FILE --id ID --route master:0 --ceiling-dbfs -18 --json
avdsp ctl measure play FILE --id ID --route master:0 --expect-output-pair hw:CARD=USB,DEV=0:2:3 --json
avdsp ctl measure play FILE --id ID --route master:0 --active --ceiling-dbfs -18 --expect-main-device hw:CARD=USB,DEV=0 --expect-calibration-revision REV --json
avdsp ctl measure status --id ID --json
avdsp ctl measure stop --id ID --json
avdsp ctl measure stop --nonce TOKEN --client cal-client --json
```

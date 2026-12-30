# DSP overload

[Daemon control plane](../control-plane.md)

## DSP overload

`status.cpu_projection` and `status.outputs.followers[].cpu_projection`
describe the DSP route playing on the respective output. `load` is the
estimated share of the negotiated callback deadline. The daemon probes
each stock or custom Harmonics graph on a background thread when a route
needs its price. It measures inline and worker playback for the route's
output rate and callback block size and caches a bounded set of results
in memory. `load` is omitted while a price is unknown. `dominant_stage`
names the largest estimated stage. The Harmonics view warns above the 90%
budget and also warns when recent playback exceeds that budget with a High
or Highest solver pin. The engine keeps the applied pinned solver rate.
The measured Circuit admission check for a new pin still applies.

The projection includes the whole Harmonics stage and, in A/B, both
sides. Swaps use the larger of the outgoing estimate and recent callback
load, plus the incoming estimate. A total over 90%, or an unknown
Harmonics price, selects the serial fade. Warm-up deadline checks still
apply. Advisory Harmonics prices are separate from filter admission.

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
output rate.` An adjustable tunable cascade (any list that is not a
`cascade_*` preset) is priced on the plain section and tap model, with no
correction, and that price is advisory: it is shown (`cpu_load` in its plan,
the landing's load) but never refuses the list or falls it back by estimate.
If it cannot run in real time, the overload fallback below steps it down
like any upsampler.

A convolution matrix with a cross term is priced in full on the audio thread
with the EQ before it. Per-channel convolution is priced on the busiest lane,
using both channels when admission assumes one lane. Convolution is priced
at the master and follower callback sizes. An edit that reduces the cost of
a path with convolution can still apply over budget. Chain A's convolution,
and its EQ while a matrix is enabled, are part of the per-rate plan's key.
The refusal says when convolution tips it over. When side B does, it names side B (`ab.chain_b.upsampler` at a
rational ratio). The figures use this machine's measured in-cache dot rate,
with a conservative floor so a busy start never refuses ordinary designs. An
edit that leaves those fields alone is never refused, and the startup config
is not checked: an overload there goes to the fallback.

**Per-rate fallback.** For the requested chain A upsampler (DSP on), the daemon
prices every landing and keeps a per-rate plan: where the design is over the
share by the estimate (`cause: estimate`, never for an adjustable tunable
cascade, whose estimate is advisory) or overloaded there earlier in this
run (`cause: overload`), the engine builds the last setting that ran without
overload if it fits there, else Recommended or a lighter version of it.
An estimate alone replaces A only if the total cost falls. The plan acts
before the rate opens. A plan change at the playing rate goes through the
chain swap. It is remade when the request, the device probe, the last setting
that ran or the overloaded rates change.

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

On the wasm browser output, the first step before any varispeed or chain step
is to raise the output ring lead (`raise_lead`): Live to Safe, then Safe to
Render ahead (10 s), each through `set_lead_mode` and an output reopen. Once
the lead is Render ahead the step is no longer offered and the ordinary ladder
below runs; the saved config is not modified by it.

Then the chain's steps:

A live codec or fitted speaker prevents automatic dry bypass. When either side runs
either stage, recovery also skips steps that would discard B. Reducing load
must preserve the selected audio path and its attenuation.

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

For a single custom circuit on the main DSP path outside A/B, the first
attributed overload window posts a warning in `Status.circuit_floor`.
A second consecutive, non-overlapping window requests a local hold. Each
window needs eight fresh samples in ten 100 ms polls, with the circuit
using more than half of both a period and total callback time and more
than the upsampler. The existing load or sustained underrun test must
also trip. A calm window, stale timing, a new stream, a replacement or
a revision change breaks the sequence. An isolated spike cannot mute
a circuit. Other bottlenecks keep the ordinary fallback policy.

The audio thread checks the target again before dispatching the block.
Both lanes fade to zero over 1 ms, then stop solving. A held circuit
stays silent even if the remaining chain is also under pressure. The
external source may keep playing. No transport command is sent.
The hold belongs to the installed chain and revision. It never marks
another chain, a follower or a stored preset as numerically unstable.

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

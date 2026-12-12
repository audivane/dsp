# Manual rig checks

The scripts here drive a real engine against the ALSA loopback card. They are
not part of `cargo nextest` or CI: run them by hand before a release, or after
a change to the PipeWire graph, device handling, rates, Direct or volume
ownership. Run them one at a time, from the repository root.

## Prerequisites

- `snd-aloop` loaded (`sudo modprobe snd-aloop`), so `hw:Loopback` exists.
  The scripts play into `hw:Loopback,0,*` and record from `hw:Loopback,1,*`.
- A running PipeWire and WirePlumber 0.5 user session. Most scripts use your
  session directly: they change `clock.allowed-rates` and `clock.force-rate`
  in the `settings` metadata and restore them on exit. Stop the installed
  `audivane-dsp` service first, since both want the loopback card.
- `sox`, `arecord` (alsa-utils), `pw-play`, `pw-dump`, `pw-metadata`,
  `wpctl` and Python 3. `daemon_ctl_e2e.sh` and `engine_volume.sh` also need
  NumPy; `engine_dsp.sh` uses `pw-top`.
- A Rust toolchain. The `engine_*` scripts build the `engine_rig` example and
  `daemon_ctl_e2e.sh`/`engine_volume.sh` build `audivane-dsp` and `avdsp`
  (profile `fastrel`) themselves. `test_bitperfect.sh` expects them built.

`test_bitperfect.sh` is the exception to the shared session: it starts its own
D-Bus, PipeWire and WirePlumber, takes the rig lock
(`AUDIVANE_RIG_LOCK`, default `/tmp/audivane-rig.lock`) and refuses to start if
its loopback substream (default 1) is in use.

## Scripts

| Script | Checks |
| --- | --- |
| `daemon/daemon_ctl_e2e.sh` | Live daemon driven by `avdsp ctl`: EQ and x4 level, A/B level, selftest, Direct bit-perfect, release/acquire and shutdown |
| `daemon/test_bitperfect.sh` | 48 kHz Direct bit-exact capture per word format (args: binary dir, loopback substream, `s32`, `s24_3` or `s16`) |
| `daemon/engine_direct.sh` | Direct sink rate switch 44.1 to 48 kHz, bit-perfect at each, no xruns |
| `daemon/engine_dsp.sh` | 60 s of EQ plus a 65,535-tap x4 upsampler without xruns, level within 0.05 dB |
| `daemon/engine_ab.sh` | A/B switch with a manual level offset, crossfade and selftest |
| `daemon/engine_swap_gap.sh` | Five live EQ edits on a long x4 chain without gaps |
| `daemon/engine_rate_follow.sh` | `max_rate` resolution across 44.1, 48 and 96 kHz sources |
| `daemon/engine_high_rates.sh` | 352.8 to 768 kHz graph rates, ratio fallback under `max_rate` 768000, quantum cap |
| `daemon/engine_rate_conflict.sh` | Two apps at 44.1 and 48 kHz at once: the rate stays with the first, in both orders |
| `daemon/engine_direct_dsp_upsample.sh` | Upsampling kept across Direct and DSP transitions and config edits |
| `daemon/engine_release.sh` | Release and acquire handing the card to WirePlumber and back, then 20 fast cycles |
| `daemon/engine_device_switch.sh` | Switching loopback substreams, an invalid device's error state and recovery |
| `daemon/engine_metadata.sh` | PipeWire `settings` metadata restored on clean exit and after `kill -9` |
| `daemon/engine_volume.sh` | Sink volume applied once, ceiling, guard lock and limit, Direct at unity |
| `daemon/engine_xrun.sh` | Recovery after a forced stall (builds `engine_rig` with `pipewire-test-faults`) |
| `stress/direct_start.sh` | Repeated fresh-start Direct capture, `tests/stress/direct_start.sh [iterations] [--keep]` |
| `daemon/analyze_rig.py` | Capture analysis helpers the scripts call |
| `reference/run.py` | Offline DSP cross-check against NumPy and SciPy (see `reference/README.md`) |

For a simulated unplug and replug, build the daemon with
`cargo build --profile fastrel -p audivane-dsp-daemon --features pipewire-test-faults`
and start it with `AUDIVANE_TEST_UNPLUG=<file>`. Write `1` to the file to
unplug and `0` to let the driver see the device again.

The live default-sink test in `crates/daemon/tests/graph_it.rs` needs the same
session; it is behind the daemon's `live-pipewire` feature:
`cargo nextest run -p audivane-dsp-daemon --features live-pipewire --run-ignored only --test graph_it`.

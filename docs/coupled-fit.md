# Streaming speaker surrogate

The optional `coupled-fit` feature exposes
`audivane_dsp_core::coupled_fit::CoupledFit` as a native `Stage`. It runs a
frozen amplifier and loudspeaker approximation on two independent channels.
The desktop daemon enables it. In **Virtual speaker**, use
**Set fixed 48 kHz** if needed and load the native export. The desktop
adds bounded drive, pressure trim, a linked sample ceiling and fault
reporting around the raw stage. See [desktop controls](control-plane/chain.md#speaker-lab-on-desktop)
for the signal order, room compensation and RPC.

## Stream a coefficient export

Build the example, then supply an exported coefficient file and interleaved
48 kHz stereo audio. Each frame contains two little-endian binary64 samples
in left, right order. Either audio path accepts `-` for a pipe. File output
requires a new path. The optional block list cycles through callback sizes.
The default is 128 frames.

```sh
cargo build --release -p audivane-dsp-core --features coupled-fit --example coupled_fit
target/release/examples/coupled_fit model.json input.f64le output.f64le 17,128,511 --drain
```

Input includes drive gain. Output is the sum of the radiator pressures in
Pa, optionally after room propagation. Provide monitoring gain separately.
The model does no peak normalization and does not enforce driver or hearing
safety limits.

Every input frame produces one output frame. At startup the first 128 are
silent. For an aligned render of N frames, use `--drain` to append 128
pending frames and keep output frames `[128, 128 + N)`. In a host, call
`drain` once at EOF. This ends all excitation features at the last input
frame, matching a finite offline prediction.

For a continuous stream, omit `--drain`. Feed silence to hear decay. During
silence the squared bass feature continues to excite the pressure FIRs.
Their precursor taps can then affect the final 128 aligned samples of the
source. The modal states have no fixed finite tail. A room's propagation
time remains in its IR.

In a host, call `CoupledFit::from_json` off the audio thread. Both `process`
and `reset` operate in place without allocation. An invalid stereo layout,
inputs beyond the fitted peak, nonfinite inputs or nonfinite outputs latch
a fault. Both channels mute from the faulting frame until reset. Check
`fault()` after each block.
The example exits with an error on any fault and can leave partial output.

## Coefficients and timing

Use a trusted, prepared JSON export up to 64 MiB. Preparation includes
the crossover and the modal decomposition. The original fitting archive
alone lacks these data. All numbers must be finite.

| Key | Meaning |
| --- | --- |
| `version`, `rate`, `peak` | `"coupled-fit-1"`, 48000 and a peak drive in (0, 1] |
| `fir` | `woofer`, `tweeter` and `volts`, each with 128 precursor and 16384 response taps |
| `weights.woofer` | Seven excitation weights, six voltage and six motor-force weights, plus one port weight for a vented enclosure |
| `weights.tweeter`, `low` | Seven excitation weights and the 16384-tap low crossover FIR. Omit both to bypass the crossover and mute the tweeter |
| `modes` | One entry for each real pole and each positive-frequency pole. Count conjugate pairs twice toward order 3 sealed or 5 vented |
| `feed` | Three real direct pressure coefficients for voltage, force and port pressure |
| `room` | Optional `woofer` and `tweeter` paths, each a pair of left and right IR arrays, 1 to 576000 taps apiece. Desktop playback accepts up to 131072 taps per path |
| `destination` | Omit for an uncorrected export. The only accepted value is `"neutral-roomcal"`, which requires `room` and marks the correction as already included |

Each mode holds complex `gain`, `feedback`, three `inputs` in feed order
and five `outputs` in current, displacement, velocity, port flow and
pressure order. Complex numbers are `[real, imaginary]`. Fold a factor of
two into positive-frequency output coefficients. For continuous pole p,
`gain = 1 / (96000 - p)` and `feedback = (96000 + p) * gain`.

The quiet pressure and voltage FIRs receive the full input history. The
first 128 results are discarded before the crossover, driver and room.
Each FIR evaluates taps 0 to 63 directly and starts the partitioned
convolver at tap 64 to account for its 64 frames of buffering. This keeps
the algorithmic delay at 128 frames through cascaded filters. Hardware
deadline qualification is separate from functional streaming tests.

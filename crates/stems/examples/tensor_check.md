# Checking the native separator

The native worker accepts an exported model directory in memory. It runs one 128-frame hop at 44.1 kHz with a separate per-stream history. The two input channels are planar. The output order is drums, bass, vocals, aggregate for four outputs or drums, bass, vocals, guitar, piano, Other for six. R48 predicts all six stems directly. Earlier six-output bundles derive Other by subtracting guitar and piano from the aggregate. A mixer that needs the unexplained remainder should subtract the sum of estimates from the delayed dry input.

Use the matching PyTorch exporter to generate these files in a local fixture directory.

| File | Format |
|---|---|
| `model.json` | Version 1 with size and splitter or version 2 with architecture. Both include SHA-256 of weights and an ordered tensor list with names and shapes |
| `weights.bin` | Contiguous little-endian float32 tensor values in directory order |
| `input.f32` | Little-endian float32 samples ordered by hop, input channel, frame |
| `expected.f32` | Raw reference estimates ordered by hop, stem, channel, frame, including one hop of delay plus any lookahead |

## R48 exports

The R48 models use the original EMA weights. From the DSP checkout, with the training Python active and the Stems checkout next to DSP, point the run variables at the corresponding committed run directories.

```sh
python ../stems/scripts/export_r48.py --run "$SMALL_RUN" --step 18250 --hops 3664 --out target/r48/small
python ../stems/scripts/export_r48.py --run "$MEDIUM_RUN" --step 25000 --hops 3664 --out target/r48/medium
python ../stems/scripts/export_r48.py --run "$QUALITY_RUN" --step 25000 --hops 3664 --out target/r48/quality
```

The exporter also accepts `--synthetic R48BZS`, `--synthetic R48BZ` or `--synthetic R48B` in place of the run and step. It writes `SHA256SUMS` for the tensor directory and payload. Retain that file for playback. The two audio fixtures are only for testing.

Run the checker from the DSP workspace root with one or more fixture paths.

```sh
cargo run --release -p audivane-stems --example tensor_check -- target/r48/small target/r48/medium target/r48/quality
```

Set `TENSOR_CHECK_SCALAR=1` to also exercise the scalar path. The checker requires at least 90 dB worst-stem signal-to-error ratio against the reference, exact replay after reset and zero allocations during the measured hops. Use a non-silent asymmetric stereo fixture of at least 256 hops. A 3,664-hop fixture runs past both memory bank limits. Compare timing with the 2,902 microsecond hop interval. This measures inference alone. File reads, loading and the replay pass are outside the timer.

Version 2 supports Small (`R48BZS`), Medium (`R48BZ`) and Quality (`R48B`). Version 1 supports Tiny, Small and Medium, each with a plain splitter or four outputs. The gated splitter requires Medium. The worker implements `Stage1Engine` at Full precision, with runtime SIMD dispatch where available.

## Packaging the native models

From the DSP checkout, copy the three runtime files for each verified
export. Keep fixture audio outside the package.

```sh
for size in small medium quality; do
  mkdir -p "target/stems-bundle/$size"
  for file in model.json weights.bin SHA256SUMS; do
    cp "target/r48/$size/$file" "target/stems-bundle/$size/"
  done
done
export AUDIVANE_STEMS_BUNDLE="$PWD/target/stems-bundle"
packaging/stems-bundle.sh --verify "$AUDIVANE_STEMS_BUNDLE"
```

The Linux and Windows builders accept this directory or a ZIP with the
same layout. Omit `quality` for a two-model bundle. Both builders verify each included pin in
`packaging/stems-bundle.sha256` and enable the Stems UI and Rust features.
Python 3.9+ is required for verification. Older flat packages require
`AUDIVANE_STEMS_BUNDLE_SUMS` set to a trusted hash of their checksum list.

## Playback with a local native export

From the DSP workspace root, point the engine at a trusted export. Only the two files listed in the checksum file are needed for playback. Keep the input and expected output beside them for the parity test.

```sh
export AUDIVANE_STEMS_BUNDLED_DIR="$PWD/target/r48"
cargo test --release -p audivane-stems --test bundled -- --ignored dual_native quality_native
AUDIVANE_STEMS_BUNDLED_DIR="$PWD/target/r48/small" cargo test --release -p audivane-stems --test bundled native_bundle_plays -- --ignored
```

Build both the daemon and control client with their optional stems feature enabled. Start the daemon with the same environment and the usual output configuration.

```sh
cargo build --release -p audivane-dsp-daemon -p audivane-dsp-cli \
  --features audivane-dsp-daemon/stems,audivane-dsp-cli/stems \
  --bin audivane-dsp --bin avdsp
```

For an older version 1 export without a checksum file, run `sha256sum model.json weights.bin > SHA256SUMS` inside the trusted export directory first.

Choose Small (`bundled-stems`), Medium (`bundled-stems-medium`) or Quality (`bundled-stems-quality`) in the Stems model picker or from the CLI. A single flat bundle retains `bundled-stems`.

```sh
avdsp ctl stems models
avdsp ctl stems model bundled-stems
avdsp ctl stems layout six
avdsp ctl stems on
avdsp ctl stems
```

For four stems, choose `layout four`. R48 sums the synthesized guitar, piano and Other waveforms into the fourth output. Version 1 uses the learned aggregate directly and skips the secondary heads. Alignment stays fixed across layout changes. Quality delays synthesis by seven extra hops for 1,024 frames in total. The other native models use 128 frames. At the end of a finite input, call `Pipeline::finish` to append the remaining source frames and reset the model. A four-output export only offers four stems. To return to the packaged model, stop playback and restart the engine without the directory override. Native tensors cannot be installed as an ONNX import.

## Paced playback check

With the same environment, build the optimized example and exercise the real worker, mixer and delay table. It mutes vocals in a synthetic sweep by default. The first argument is duration in seconds. The remaining arguments select the source block, wait mode, stem to mute, model ID and source sample rate (44100 or 48000).

```sh
cargo build --release -p audivane-stems --example stems_play
target/release/examples/stems_play 30 1024 extra vocals bundled-stems-medium 48000
```

Use `--pcm` in place of seconds to read stereo float32 little-endian samples on stdin and receive the remixed samples on stdout. Feed decoded audio with enough data available to meet the source clock. The example pre-rolls silence and trims delay and drain frames. Diagnostics go to stderr. A missed deadline, fallback, dropped output or inactive playback fails the check. For file playback on busy machines, select `buffered` instead of `extra` for a 500 ms delay. This leaves time for transient CPU contention and increases startup time. The example holds its selected delay fixed throughout, so it can measure each setting separately. Device buffers and the rest of the DSP chain are outside this check.

The native engine processes up to eight already available hops per call. It never waits for more input to fill a group. The parity checker compares every batch size to single-hop output after reset and checks for heap allocations. For R48 it also alternates between four and six outputs and verifies that overlap history survives each layout change. Worker hop costs are amortized over the group. Check the actual fallback and miss counters for deadline failures.

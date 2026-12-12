# Chain configuration

[Daemon control plane](../control-plane.md)

## Chain wire shapes (EQ & convolution)

DC block, pitch, stereo image, EQ, convolution, upsampling and Harmonics can
be switched off or left out of the chain. DSP playback always applies the
output limiter, volume and output quantizer, with the configured dither.

- **Per-channel EQ (`EqProfile`):** shape in `eq.rs`: a linked section
  (`bands`, `linked_enabled`) plus optional `left`/`right` `ChannelEq`, which
  apply only to channels 0 and 1 (channels 2 and up get the preamp and the
  linked section only). Analytic A/B level matching uses the mean power
  response of left and right. See "EQ layout".
- **DC blocker (`ChainConfig.dc_block`, `set_dc_block`):** first stage, at
  the source rate before pitch and the stereo image; `null` or
  `enabled: false` is off, absent by default. Shape: `DcBlockConfig` in
  `chain.rs` (`{}` enables it at 5 Hz). `set_dc_block` updates chain A, accepts
  `null` to clear, returns `null`. Zero latency. Its worst-case peak gain is
  +7.7 dB with no gain compensation, so the limiter has to catch it. It breaks passthrough when enabled; Direct and DSP-off
  paths skip it. CLI: `avdsp ctl dc-block`.
- **Stereo image (`ChainConfig.crossfeed`, `set_crossfeed`):** stereo only
  (2 channels required when active), before the EQ: headphone crossfeed plus
  a width control. Shape: `CrossfeedConfig` in `crates/protocol/src/crossfeed.rs`. `mode` is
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
- [Harmonic distortion (`ChainConfig.harmonics`, `set_harmonics`)](harmonics.md#harmonics)
- **Convolution chain (`ChainConfig.convolution`, `set_convolution`):**
  `Vec<ConvolutionConfig>` (shape in `chain.rs`), accepting `null` or missing
  (→ `[]`, convolution off), a single object (→ `[item]`) or an array. The
  engine resamples each enabled IR to the graph rate as a filter, its
  frequency response and DC gain kept (taps scaled by the file's rate over
  the graph rate, so the IR does not get louder), scales by `gain_db`, and
  convolves them into one combined IR per channel (mono applies to all
  channels; stereo maps L→L, R→R; combined tap count capped at 4 000 000).

  **FIR matrix.** An item can carry a filter matrix in place of `ir_path`
  (then `""` and optional): `out_j = Σ_i F_ji * in_i` over the chain's
  channels, one `MatrixEntry` per non-zero filter (shape in `chain.rs`). A pair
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
  `pitch.rs`. At most one of `cents` (non-zero), `semitones`, or the
  `reference_hz`/`target_hz` pair may be set. Quality steps down at high rates
  to stay inside the callback deadline: `max` runs as `high` above 96 kHz,
  `high` as `low` above 192 kHz. With `enabled: false` or an effective shift
  of `0.0` the stage is bypassed bit for bit. `set_pitch` validates, persists
  and applies chain A's pitch config. CLI: `avdsp ctl pitch`.

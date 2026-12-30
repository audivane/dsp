# Listening to files and comparing codecs

In the desktop sidebar, open **Files** or **A/B compare → File passage**.
Both pages share one local track, passage selection and monitor level.
You can move between them without opening the file again. **A/B compare**
controls the live DSP chain separately. All file processing stays on this
computer.

## Open and listen

The Linux codec bundle includes its own audio tools. Files and file comparisons
check available encoders locally. The choices are Opus, AAC, MP3, Ogg
Vorbis, MP2, LC3, SBC, aptX, aptX HD, LDAC and PCM16. PCM16 quantizes the
signal. Remove all stages for an unchanged source. At 48 kHz aptX uses
384 kbps. SBC uses the closest available bitpool to the target rate.

1. In **Files → Stream**, choose **Open audio**. The app decodes the first audio stream at its
   original rate to a private temporary stereo file. Mono duplicates to
   both channels. Input is limited to two hours and 8 to 192 kHz.
2. Use **Play source** to audition the track. Click the waveform to seek.
   Drag the handles to resize the selected passage or drag its body to move
   it. **Loop** repeats the selected passage.
3. The monitor starts at −18 dB. It affects playback only. Open other DSP
   views to edit the live chain while the source plays. Return with
   **Show file**. Switching pages retains the file and any export job.

Playback uses the system output of the desktop webview. For live effects,
route that stream through Audivane DSP. For prepared comparisons use
Audivane Direct or bypass live DSP. Check the route before confirming it.
The active sink indicator describes the daemon as a whole and another
application may be using it. The app never changes your system routing.
The OS can mix or resample the stream. This is a local listening test,
with no exclusive or bit-perfect playback guarantee.

## Process live audio

Choose **Stages → Codec**, select the codec and bitrate, then turn on
the stage. Use one output. Select **Set fixed 48 kHz** on desktop if
prompted. In Player or Preprocess, use a 48 kHz track. The
[codec table](control-plane/chain.md#live-codec) lists rates and delays.
The Linux bundle supplies the four worker codecs. They take longer to
start than the inline codecs, particularly MP3.

DSP chain exports include the enabled codec and remove its delay. **Original**
leaves it out. To compare a DSP side with a file codec, turn the live stage
off first so the same side cannot be encoded twice by accident.

## Compare live stages

In **Codec** or **Virtual speaker**, set **Compare in B**, then review and
apply the draft in **A/B compare**. **Follow A** tracks later edits, and
**Off** keeps the stage out of B. Choose another bitrate or fitted speaker
for a simultaneous comparison. Use measured matching for nonlinear models.
The full physical solver runs during file processing.

On desktop, **Virtual speaker → Model response** probes the file in memory.
Choose the impulse level relative to the model peak to inspect nonlinear
changes. The plot uses one shared magnitude reference for both channels.
Phase excludes the fixed 128-frame processing delay and retains the room
paths. **L − R phase** shows the wrapped difference between channels.
These curves describe the model at the selected level, before monitor trim
and limiting. They do not measure the room or play sound. Use **Refresh**
after replacing the file outside the app, and **Reload model** to update
playback.

## Compare a passage

Open **A/B compare → File passage**. Switch to **Live DSP** to compare live chains.
**Play source** previews the unprocessed file. The codecs chosen here apply only to
the prepared passage. They leave live playback and whole-track exports
unchanged.

Start with **Original** on both sides. Remove all stages for a null check.
Choose a codec and bitrate for B, then use **Prepare comparison**. A second
stage processes the decoded output of the first. Swap their order to test
the reverse sequence. Opus uses libopus low-delay mode to keep timing
consistent across bitrates.

Select 0.5 to 30 seconds. Both outputs use a common 48 kHz stereo clock.
Preparation preserves codec context around the passage and tests timing
with two signals outside the delivered audio. Scoring requires non-silent
audio and checks codec alignment. Level matching uses K-weighted energy
and only cuts gain. Both sides share extra headroom. The difference button
plays the matched residual and has its own gain control.

For DSP comparisons, choose **DSP chain** on either side. Processing uses
chain A, then the selected codec stages. With the corresponding destination
enabled, choose **DSP + Roomcal** or **DSP + binaural** to compare playback
destinations. Earlier audio is replayed from the beginning to warm up the
filters and nonlinear stages. Late passages can take longer to prepare.

- **Save recipe** stores a decoded-source fingerprint, sample bounds, ordered
  stages, drive and a digest of any DSP settings. To reopen, use the same
  audio and settings. A recipe cannot reconstruct a preset or its filter
  files. The local FFmpeg build and external IR contents can affect results.
- **Start blind ABX** fixes the trial count and commits the assignments. Use
  A, B and X to listen and F or J to answer. Listen to X before answering.
  The two sides stay synchronized across switches. The score uses a
  one-sided binomial test. A non-significant outcome is inconclusive.
- The comparison hides the app's meters and file information during a run.
  It ends unscored on detected interruptions, changes of device or processing
  settings, reported xruns or a stalled playback clock. Other apps or system
  meters can still display levels. Web Audio cannot report every dropout.
  Save the JSON result before leaving the comparison with **Back to file comparison**.

## Export the whole track

Choose **Files → Preprocess**, select **Original** or **DSP chain**,
then **Save entire track**. The selected loop does not shorten the export. Choose a new name.
The native renderer works independently of source playback and removes the
reported processing latency once. **Include tail** retains the additional
decay reported by the chain.

For offline codec simulation, open a track in Files and add one or two stages under **Codec → File preprocessing**. Choose a DSP processing mode in Files. Original bypasses file effects.
They run continuously after the selected processing, including its optional
tail. The app saves the decoded result as 48 kHz stereo WAV or FLAC.
The codec choices here are independent of the passage test. Turn off the live
codec before combining a DSP render with a file codec.

The render includes enabled chain A stages at the file rate and the
configured resampling target. Circuit Lab uses the ceiling-limited volume
knob when it drives an amplifier. The master listening gain, balance,
mute, adaptive headroom and device dither are excluded. An explicit limiter
remains active. Stems and Varispeed must be off to render DSP. Roomcal
bundle filters and binaural rendering require **DSP + destination**.
Ordinary EQ and manually loaded convolution remain part of the chain,
including any headphone correction you put there.

An enabled **Virtual speaker** needs a 48 kHz source for DSP processing.
When the model includes neutral Roomcal correction, choose **DSP + Roomcal**
for the comparison or **DSP + destination** for export. Leave the separate
room calibration off to avoid applying correction twice.

- **32-bit float WAV** preserves over-range samples. Check the peak report
  before sending the file to a player.
- **24-bit WAV** and **24-bit FLAC** support optional TPDF dither. Use
  **Trim** for an explicit cut from 0 to −60 dB. Integer exports reject
  clipping and estimated 4× true peaks above full scale.
- The app decodes and checks the temporary output before publishing it.
  Cancelling leaves the source and existing destination intact. A marker
  in exported WAV and FLAC files helps detect repeat processing even after
  a rename. Other tools may remove this marker.

Allow space for the decoded file (8 bytes per stereo frame), render and
output. The DSP render is limited to just under 4 GiB of floating-point
audio. Very high upsampling ratios shorten the maximum duration. FLAC is
limited to 1,048,575 Hz. A valid delivery rate can exceed the import limit.

## Render a physical speaker design

1. In Speaker Lab, choose **Full render → Physical → Coupled solver**.
   Choose the amplifier, speaker, room and 4× or 8× electrical rate.
2. Select **Save offline model to DSP**. Open a track in Files and select
   the design under **Virtual speaker → File preprocessing**. For the browser,
   download **Physical model** and use **Virtual speaker → Load**.
3. Adjust amplifier, supply, crossover, tweeter, electrical rate or
   nonlinear scales. **Reset design** restores the imported settings.
   The original design and room paths stay intact.
4. Set **Drive** for the simulation. **Match source level** uses a single
   gain across both channels to match the source energy over time. A 4×
   true-peak estimate limits the result to the lower of −1 dBTP, the source
   sample peak, and any lower explicit limiter ceiling. The gain boost is
   capped at 48 dB. This does not measure acoustic SPL. Switch matching off
   for manual trim. Return to **Files → Preprocess** or **Player** to render.
5. Choose **DSP + destination** for a design with Roomcal baked in. Disable
   the separate calibration. Measured binaural rendering cannot run with
   a speaker model.

This choice replaces the fitted speaker for this file only. The offline
engine solves the circuit and driver at 192 or 384 kHz throughout the
track. It keeps the motion, heat and supply state between blocks and uses
the exported room responses. This can take much longer than playback.
The output compensates the resampler delay. The optional tail covers the
finite filters and room paths, without waiting for thermal equilibrium.

## Render in the browser player

In the local browser engine, add a track in **Player**. Use the player transport for streaming through the current DSP settings. For a file, open **Preprocess**, choose a track and choose **DSP chain** or **DSP + destination**. The latter includes enabled Roomcal or measured binaural processing. Turn off Varispeed before exporting a processed mix.

Open **Stems** and turn it on to mix six sources before Codec. Small is the default. The first use downloads the selected model to your browser (about 5.7 MB for Small or 27.4 MB each for Medium and Quality). Your audio stays on your device. The mixer accepts 44.1 and 48 kHz tracks and their 2×, 4× and 8× multiples.

For slower devices, choose **Export only** in Stems. Playback then skips separation. In **Player → Preprocess**, choose **Processed mix** to apply the six faders and the DSP chain. Choose an individual stem to save it at the track’s original rate and level, without the faders, effects or destination correction. Render each output separately.

**Virtual speaker → Load** accepts a native fit or a physical model for a 48 kHz track. This selection affects the render only. The engine validates the model and checks for duplicate room correction. A model with an embedded destination needs **DSP + destination**. Leave separate calibration off for that model. The speaker model and measured binaural rendering cannot run together.

Choose **Render track**. You can visit other stages during a render. Return to Player for the save link. The browser writes a 32-bit float stereo WAV at the chain's output rate. The size limit is 256 MiB including the header and optional tail. Upsampling increases the space needed. A five-minute 48 kHz stereo file uses about 110 MiB without upsampling and 440 MiB at 4×. Choose a lower output rate for longer tracks.

Playback of the finished file uses the browser audio element outside the in-page DSP chain. Check for system-wide EQ or calibration before listening. Saving the WAV keeps the rendered samples. The browser can resample the preview or reject rates it cannot play. The desktop Codec comparison, FLAC delivery and verified peak report are separate features.

# Live stereo codecs

[Stage settings, rate limits and latency](../../docs/control-plane/chain.md#live-codec)
cover both stereo pipelines. All wire rates describe 48 kHz stereo. The
host creates each state on the control thread and resets it on stream
changes. The in-process codecs use fixed-size packet buffers without
external input packets. The private Linux worker library supplies AAC,
MP3, MP2 and Vorbis. See [the Linux build](../../DEV.md#linux-desktop-codec-bundle).

## Opus

The DSP chain feeds stereo at 48 kHz. Each 240-frame packet passes through
the real restricted-low-delay Opus encoder and decoder. The bitrate controls
the total stereo VBR target. Complexity 4 keeps the long-window tonality
analysis out of the callback.

The packet buffer contributes 240 frames and the encoder reports another
120 frames of lookahead. Together they account for **360 frames (7.5 ms)**
before device, graph, resampling or transport latency. The host drains this
delay at end of stream. The codec adds no wireless transport or loss model.

The host constructs the codec before processing audio. Libopus uses
caller-owned state, stack scratch, and a fixed packet buffer. Its malloc
entry points are disabled. Each state belongs to exactly one stream.
Resetting starts a fresh packet and clears the previous stream's history.

## Native and WASI builds

The native build uses a C compiler. For wasm32-wasip1-threads set
`WASI_SDK_PATH` to the WASI SDK root before building the engine.
Cargo builds scalar floating-point Opus from the local source archive.
No installed libopus or FFmpeg process is needed.

The vendored source is Xiph Opus 1.3.1, revision
`e85ed7726db5d677c9c0677298ea0cb9c65bdd23`. The SHA-256 of the archive
shared with the ABX build is
`c6d574b17d70b8c289d997a8ac81314cf1fd8c52237c421b2ee34e69cea85bf8`.

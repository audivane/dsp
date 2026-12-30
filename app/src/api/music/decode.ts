/**
 * Main-thread decode and passage preparation for "Your music".
 *
 * The browser decodes the file with `decodeAudioData` (at the playback
 * context's 44.1 or 48 kHz rate, so Web Audio does not resample both sides
 * differently). The selected passage is copied to planar Float64 and clipped
 * at full scale. That one clipped copy is side A (Original) and also the
 * exact input sent to the Harmonics renderer, whose stage clips its own
 * source the same way (`set_source_clip(true)`).
 */

import { MusicError } from "./errors";
import { planarSha256 } from "./hash";
import { isSupportedRate, HARMONICS_WASM_MAX_CHANNELS } from "./lock";

export interface DecodedAudio {
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  readonly frames: number;
  /** Planar Float64, channels equal length. */
  readonly planar: readonly Float64Array[];
}

export interface MusicPassage {
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  readonly frames: number;
  readonly startFrame: number;
  /** Side A (Original) and side B's renderer input: one full-scale-clipped Float64 copy. */
  readonly dry: readonly Float64Array[];
  /** Samples whose decoded magnitude exceeded full scale and were clipped. */
  readonly clippedSamples: number;
  /** SHA-256 of the clipped planar Float64 bytes (cache key passage component). */
  readonly sha256: string;
}

function audioBufferToPlanar(buffer: AudioBuffer): DecodedAudio {
  if (buffer.numberOfChannels < 1 || buffer.numberOfChannels > HARMONICS_WASM_MAX_CHANNELS) {
    throw new MusicError(
      "unsupported-channels",
      `This passage has ${String(buffer.numberOfChannels)} channels; only mono and stereo are supported.`,
    );
  }
  const channels = buffer.numberOfChannels as 1 | 2;
  const frames = buffer.length;
  const planar: Float64Array[] = [];
  for (let channel = 0; channel < channels; channel += 1) {
    const source = buffer.getChannelData(channel);
    const copy = new Float64Array(frames);
    for (let i = 0; i < frames; i += 1) copy[i] = source[i]!;
    planar.push(copy);
  }
  return { sampleRate: buffer.sampleRate, channels, frames, planar };
}

/** Decode bytes at the context rate into planar Float64. Main thread only. */
export async function decodeAudioBytes(
  context: BaseAudioContext,
  bytes: ArrayBuffer,
): Promise<DecodedAudio> {
  if (typeof context?.decodeAudioData !== "function") {
    throw new MusicError("worker-unavailable", "This browser cannot decode audio (no decodeAudioData).");
  }
  let buffer: AudioBuffer;
  try {
    // decodeAudioData detaches its input; decode a copy so the caller keeps the file bytes.
    buffer = await context.decodeAudioData(bytes.slice(0));
  } catch (error: unknown) {
    const detail = error instanceof Error ? error.message : String(error);
    throw new MusicError("invalid-input", `The browser could not decode this audio file: ${detail}`);
  }
  return audioBufferToPlanar(buffer);
}

/** Clip planar Float64 samples at full scale, returning a fresh copy and the changed count. */
function clipFullScale(planar: readonly Float64Array[]): {
  readonly dry: Float64Array[];
  readonly clippedSamples: number;
} {
  let clippedSamples = 0;
  const dry = planar.map((channel) => {
    const out = new Float64Array(channel.length);
    for (let i = 0; i < channel.length; i += 1) {
      const v = channel[i]!;
      if (v > 1) {
        out[i] = 1;
        clippedSamples += 1;
      } else if (v < -1) {
        out[i] = -1;
        clippedSamples += 1;
      } else {
        out[i] = v;
      }
    }
    return out;
  });
  return { dry, clippedSamples };
}

/** Copy one passage, clip its decoded samples at full scale and hash the clipped bytes. */
export async function preparePassage(
  decoded: DecodedAudio,
  startFrame: number,
  frames: number,
): Promise<MusicPassage> {
  if (!isSupportedRate(decoded.sampleRate)) {
    throw new MusicError(
      "unsupported-rate",
      `Harmonics renders ${String(decoded.sampleRate)} Hz audio only at 44.1 or 48 kHz; recreate the playback context at 48 kHz.`,
    );
  }
  if (
    !Number.isSafeInteger(startFrame) || !Number.isSafeInteger(frames) ||
    startFrame < 0 || frames <= 0 || startFrame + frames > decoded.frames
  ) {
    throw new MusicError(
      "passage-out-of-range",
      `Passage frames ${String(startFrame)}+${String(frames)} fall outside the ${String(decoded.frames)}-frame track.`,
    );
  }
  const sliced = decoded.planar.map((channel) => channel.slice(startFrame, startFrame + frames));
  const { dry, clippedSamples } = clipFullScale(sliced);
  const sha256 = await planarSha256(dry);
  return Object.freeze({
    sampleRate: decoded.sampleRate,
    channels: decoded.channels,
    frames,
    startFrame,
    dry: Object.freeze(dry),
    clippedSamples,
    sha256,
  });
}

/** Convert planar Float64 to planar Float32 (for AudioBuffer and worker transfer). */
export function toFloat32Planar(planar: readonly Float64Array[]): Float32Array[] {
  return planar.map((channel) => {
    const out = new Float32Array(channel.length);
    for (let i = 0; i < channel.length; i += 1) out[i] = channel[i]!;
    return out;
  });
}

/** Wrap planar Float64 samples in an AudioBuffer at `sampleRate`. */
export function toAudioBuffer(
  context: BaseAudioContext,
  planar: readonly Float64Array[],
  sampleRate: number,
): AudioBuffer {
  if (planar.length < 1 || planar.length > HARMONICS_WASM_MAX_CHANNELS) {
    throw new MusicError("unsupported-channels", "Only mono and stereo passages can be wrapped in an AudioBuffer.");
  }
  const frames = planar[0]!.length;
  const buffer = context.createBuffer(planar.length, frames, sampleRate);
  for (let channel = 0; channel < planar.length; channel += 1) {
    const channelData = planar[channel]!;
    if (channelData.length !== frames) {
      throw new MusicError("invalid-input", "Planar channels must have equal lengths.");
    }
    const target = buffer.getChannelData(channel);
    for (let i = 0; i < frames; i += 1) target[i] = channelData[i]!;
  }
  return buffer;
}

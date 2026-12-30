/**
 * The offline render loop: feed the clipped passage (N frames) plus the
 * renderer's latency L in zero frames in 1024-frame blocks, discard the first
 * L output frames and keep exactly N. Refuses a renderer whose latency does
 * not equal the pinned manifest value for (system, rate).
 *
 * Progress is reported at most every 100 ms by default (and at the end);
 * the loop yields to the worker event loop every ~50 ms of wall work so a
 * cooperative cancel message can be received between blocks. The renderer
 * handle is always freed in `finally`.
 */

import { MusicError } from "./errors";
import {
  expectedLatencyFrames,
  HARMONICS_WASM_BLOCK_FRAMES,
  HARMONICS_WASM_MAX_CHANNELS,
  isSupportedRate,
  isSupportedSystem,
} from "./lock";
import { SpeedProbe, type SpeedEstimate } from "./speed";
import type { HarmonicsRenderer, VerifiedHarmonicsModule } from "./harmonicsWasm";

export interface RenderPassageOptions {
  /** Called with trimmed output frames done, total passage frames, and the speed estimate once known. */
  readonly onProgress?: (done: number, total: number, speed: SpeedEstimate | null) => void;
  /** Checked between blocks; throw to cancel cooperatively. */
  readonly checkCancelled?: () => void;
  readonly now?: () => number;
  /** Cooperative event-loop yield interval, ms of wall time (0 yields every block). */
  readonly yieldEveryMs?: number;
  readonly yieldFn?: () => Promise<void>;
  readonly progressIntervalMs?: number;
}

export interface RenderTiming {
  readonly constructionSeconds: number;
  readonly renderSeconds: number;
  readonly totalSeconds: number;
}

export interface RenderPassageResult {
  readonly wet: readonly Float64Array[];
  readonly abiVersion: number;
  readonly latencyFrames: number;
  readonly timing: RenderTiming;
  readonly speed: SpeedEstimate | null;
}

function defaultYield(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function cancelledError(): MusicError {
  return new MusicError("cancelled", "The render was cancelled.");
}

export async function renderPassage(
  module: VerifiedHarmonicsModule,
  dry: readonly Float64Array[],
  sampleRate: number,
  systemId: string,
  options: RenderPassageOptions = {},
): Promise<RenderPassageResult> {
  if (!isSupportedRate(sampleRate)) {
    throw new MusicError(
      "unsupported-rate",
      `Harmonics renders 44.1 or 48 kHz only; got ${String(sampleRate)} Hz.`,
    );
  }
  if (!isSupportedSystem(systemId)) {
    throw new MusicError(
      "unsupported-system",
      `Harmonics system ${JSON.stringify(systemId)} is not admitted here.`,
    );
  }
  const channelsCount = dry.length;
  if (channelsCount < 1 || channelsCount > HARMONICS_WASM_MAX_CHANNELS) {
    throw new MusicError(
      "unsupported-channels",
      `Harmonics supports mono and stereo only; got ${String(channelsCount)} channels.`,
    );
  }
  const channels = channelsCount as 1 | 2;
  const frames = dry[0]?.length ?? 0;
  if (!Number.isSafeInteger(frames) || frames <= 0) {
    throw new MusicError("invalid-input", "The dry passage contains no frames.");
  }
  for (const channel of dry) {
    if (!(channel instanceof Float64Array) || channel.length !== frames) {
      throw new MusicError("invalid-input", "Dry passage channels must be equal-length Float64Arrays.");
    }
  }
  const expectedLatency = expectedLatencyFrames(systemId, sampleRate);
  if (module.abiVersion !== 2) {
    throw new MusicError("asset-invalid", `Harmonics ABI ${String(module.abiVersion)} is not supported (expected 2).`);
  }

  const now = options.now ?? (() => performance.now());
  const yieldEveryMs = options.yieldEveryMs ?? 50;
  const yieldFn = options.yieldFn ?? defaultYield;
  const progressIntervalMs = options.progressIntervalMs ?? 100;
  const checkCancelled = options.checkCancelled;
  const probe = new SpeedProbe(sampleRate, frames, now);

  const startedAt = now();
  probe.start();
  checkCancelled?.();

  let renderer: HarmonicsRenderer | null = null;
  let primaryError: unknown = null;
  try {
    renderer = module.newRenderer(systemId, sampleRate, channels);
    const constructionSeconds = (now() - startedAt) / 1000;
    const latencyFrames = renderer.latencyFrames;
    if (!Number.isSafeInteger(latencyFrames) || latencyFrames < 0) {
      throw new MusicError(
        "latency-mismatch",
        `Harmonics renderer reported an invalid latency ${String(latencyFrames)} frames.`,
      );
    }
    if (latencyFrames !== expectedLatency) {
      throw new MusicError(
        "latency-mismatch",
        `Harmonics renderer latency ${String(latencyFrames)} frames does not match the pinned ` +
          `${String(expectedLatency)} frames for ${systemId} at ${String(sampleRate)} Hz.`,
      );
    }
    checkCancelled?.();

    const wet: Float64Array[] = dry.map(() => new Float64Array(frames));
    const blockIn: Float64Array[] = dry.map(() => new Float64Array(HARMONICS_WASM_BLOCK_FRAMES));
    const blockOut: Float64Array[] = dry.map(() => new Float64Array(HARMONICS_WASM_BLOCK_FRAMES));
    const totalFrames = frames + latencyFrames;
    const renderStart = now();

    let lastProgressAt = renderStart - progressIntervalMs;
    let lastReported = -1;
    let lastYieldAt = renderStart;
    const report = (done: number, force: boolean): void => {
      const t = now();
      if (!force && t - lastProgressAt < progressIntervalMs) return;
      lastProgressAt = t;
      if (done === lastReported && !force) return;
      lastReported = done;
      options.onProgress?.(done, frames, probe.estimate);
    };

    report(0, true);
    for (let start = 0; start < totalFrames; start += HARMONICS_WASM_BLOCK_FRAMES) {
      checkCancelled?.();
      const blockFrames = Math.min(HARMONICS_WASM_BLOCK_FRAMES, totalFrames - start);
      for (let channel = 0; channel < channels; channel += 1) {
        const input = blockIn[channel]!;
        const available = start < frames ? Math.min(blockFrames, frames - start) : 0;
        if (available > 0) {
          input.set(dry[channel]!.subarray(start, start + available), 0);
          if (available < blockFrames) input.fill(0, available, blockFrames);
        } else {
          input.fill(0, 0, blockFrames);
        }
      }
      renderer.processBlock(blockIn, blockOut, blockFrames);
      const outputStart = Math.max(0, latencyFrames - start);
      const outputEnd = Math.min(blockFrames, latencyFrames + frames - start);
      if (outputStart < outputEnd) {
        const wetOffset = start + outputStart - latencyFrames;
        for (let channel = 0; channel < channels; channel += 1) {
          wet[channel]!.set(blockOut[channel]!.subarray(outputStart, outputEnd), wetOffset);
        }
      }
      // Progress and the speed probe count trimmed output frames, not the
      // padded input blocks that include the latency zeros.
      const done = Math.max(0, Math.min(start + blockFrames - latencyFrames, frames));
      // Sample the speed probe every block so the 2 s probe lands near 2 s of
      // trimmed audio, not at the next throttled progress post.
      probe.update(done);
      report(done, done === frames);

      const afterBlock = now();
      if (yieldEveryMs <= 0 || afterBlock - lastYieldAt >= yieldEveryMs) {
        lastYieldAt = afterBlock;
        await yieldFn();
        checkCancelled?.();
      }
    }
    if (lastReported !== frames) report(frames, true);
    checkCancelled?.();
    const renderSeconds = (now() - renderStart) / 1000;
    const totalSeconds = (now() - startedAt) / 1000;
    return {
      wet,
      abiVersion: module.abiVersion,
      latencyFrames,
      timing: Object.freeze({ constructionSeconds, renderSeconds, totalSeconds }),
      speed: probe.estimate,
    };
  } catch (error: unknown) {
    primaryError = error;
    throw error;
  } finally {
    if (renderer !== null) {
      try {
        renderer.free();
      } catch (freeError: unknown) {
        if (primaryError === null) throw freeError;
      }
    }
  }
}

export function cancellationChecker(token: { cancelled: boolean }): () => void {
  return () => {
    if (token.cancelled) throw cancelledError();
  };
}

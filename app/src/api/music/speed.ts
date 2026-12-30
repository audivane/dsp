/**
 * Render-speed measurement and the demo's slow-machine bands.
 *
 * Construction plus the first 2 s of real rendering (wall time from before
 * `newRenderer` until 2 s of trimmed audio exist) give an effective real-time
 * factor and a projected ETA for the whole passage. Construction is included
 * because it is the dominant fixed cost on a slow machine.
 *
 * Opus design section 5 bands:
 * - ETA ≤ 45 s: continue silently.
 * - 45..120 s: show the ETA and offer a shorter passage (15 s, then 10 s).
 * - > 120 s (below about 0.25× for 30 s): stop rendering and explain; Original
 *   stays playable.
 */

const SPEED_PROBE_SECONDS = 2;
const ETA_CONTINUE_MAX_SECONDS = 45;
const ETA_STOP_ABOVE_SECONDS = 120;
export const PASSAGE_FALLBACK_SECONDS = Object.freeze([15, 10] as const);

export type SpeedBand = "continue" | "show-eta" | "stop";
export type FallbackPassageSeconds = 15 | 10;

export interface SpeedEstimate {
  /** Effective audio seconds rendered per wall second, construction included. */
  readonly realtimeFactor: number;
  /** Projected total wall time for the whole passage at this factor. */
  readonly etaSeconds: number;
  readonly passageSeconds: number;
  readonly probeSeconds: number;
  /** Wall time from before construction until the probe audio was rendered. */
  readonly wallSeconds: number;
  readonly band: SpeedBand;
}

function speedBandForEta(etaSeconds: number): SpeedBand {
  if (!Number.isFinite(etaSeconds)) return "stop";
  if (etaSeconds <= ETA_CONTINUE_MAX_SECONDS) return "continue";
  if (etaSeconds <= ETA_STOP_ABOVE_SECONDS) return "show-eta";
  return "stop";
}

/** Next shorter passage in the 30 → 15 → 10 s fallback chain, or null at 10 s. */
export function fallbackPassageSeconds(currentSeconds: number): FallbackPassageSeconds | null {
  if (!(currentSeconds > 0) || !Number.isFinite(currentSeconds)) return null;
  if (currentSeconds > PASSAGE_FALLBACK_SECONDS[0]) return PASSAGE_FALLBACK_SECONDS[0];
  if (currentSeconds > PASSAGE_FALLBACK_SECONDS[1]) return PASSAGE_FALLBACK_SECONDS[1];
  return null;
}

function computeSpeedEstimate(
  sampleRate: number,
  passageFrames: number,
  probeSecondsInput: number,
  wallSeconds: number,
): SpeedEstimate | null {
  if (
    !Number.isFinite(sampleRate) || sampleRate <= 0 ||
    !Number.isSafeInteger(passageFrames) || passageFrames <= 0 ||
    !Number.isFinite(probeSecondsInput) || probeSecondsInput <= 0 ||
    !Number.isFinite(wallSeconds) || wallSeconds <= 0
  ) {
    return null;
  }
  const passageSeconds = passageFrames / sampleRate;
  const probeSeconds = Math.min(probeSecondsInput, passageSeconds);
  const realtimeFactor = probeSeconds / wallSeconds;
  if (!(realtimeFactor > 0) || !Number.isFinite(realtimeFactor)) return null;
  const etaSeconds = passageSeconds / realtimeFactor;
  return Object.freeze({
    realtimeFactor,
    etaSeconds,
    passageSeconds,
    probeSeconds,
    wallSeconds,
    band: speedBandForEta(etaSeconds),
  });
}

/** Stateful probe fed render progress; locks its estimate at the first 2 s. */
export class SpeedProbe {
  readonly #sampleRate: number;
  readonly #passageFrames: number;
  readonly #probeFrames: number;
  readonly #now: () => number;
  #startedAt: number | null = null;
  #estimate: SpeedEstimate | null = null;

  constructor(sampleRate: number, passageFrames: number, now: () => number = () => performance.now()) {
    this.#sampleRate = sampleRate;
    this.#passageFrames = passageFrames;
    const probeSeconds = Math.min(
      SPEED_PROBE_SECONDS,
      passageFrames > 0 && sampleRate > 0 ? passageFrames / sampleRate : SPEED_PROBE_SECONDS,
    );
    this.#probeFrames = Math.max(1, Math.round(probeSeconds * sampleRate));
    this.#now = now;
  }

  /** Call immediately before constructing the renderer (construction is part of the factor). */
  start(): void {
    this.#startedAt = this.#now();
  }

  /** Call as trimmed output frames become available; returns the estimate once 2 s exist. */
  update(renderedFrames: number): SpeedEstimate | null {
    if (this.#estimate) return this.#estimate;
    if (this.#startedAt === null) return null;
    if (renderedFrames < Math.min(this.#probeFrames, this.#passageFrames)) return null;
    const wallMs = this.#now() - this.#startedAt;
    if (!(wallMs > 0)) return null;
    const estimate = computeSpeedEstimate(
      this.#sampleRate,
      this.#passageFrames,
      this.#probeFrames / this.#sampleRate,
      wallMs / 1000,
    );
    this.#estimate = estimate;
    return estimate;
  }

  get estimate(): SpeedEstimate | null {
    return this.#estimate;
  }
}

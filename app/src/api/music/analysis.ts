/** Passage analysis for the render worker. */

import { checkAlignmentLag, type LagCheckResult } from "./alignment";
import { measureLevelOffset, samplePeak, type LevelMeasurement } from "./level";

export interface RenderAnalysis {
  readonly peaks: {
    readonly a: number;
    readonly b: number;
  };
  /** Measured A/B offset over the whole passage; null when no block passes the gates. */
  readonly level: LevelMeasurement | null;
  readonly levelError: string | null;
  readonly lag: LagCheckResult;
}

export function analysePassage(
  dry: readonly Float64Array[],
  wet: readonly Float64Array[],
  sampleRate: number,
): RenderAnalysis {
  const level = measureLevelOffset(dry, wet, sampleRate);
  return Object.freeze({
    peaks: Object.freeze({ a: samplePeak(dry), b: samplePeak(wet) }),
    level,
    levelError: level === null
      ? "No gated blocks: the passage is silent or the Harmonics side stayed silent."
      : null,
    lag: checkAlignmentLag(dry, wet, sampleRate),
  });
}

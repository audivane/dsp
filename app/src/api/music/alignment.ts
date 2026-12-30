/**
 * Alignment check for the offline render: both sides should be sample-aligned
 * after the latency trim. We cross-correlate first-differenced A (Original)
 * and B (Harmonics) over the loudest 2 s of the passage at lags −8..+8 frames
 * and refuse B unless the normalised correlation peak is at lag 0 (or lag 0 is
 * within 1e-3 of the peak magnitude, which low sustained tones need because
 * their correlation curve is nearly flat).
 */

export const LAG_CHECK_SECONDS = 2;
export const LAG_CHECK_MAX_FRAMES = 8;
/** |r(0)| this close to the peak magnitude counts as aligned (flat low-tone curves). */
export const LAG_CHECK_ZERO_TOLERANCE = 1e-3;
/**
 * Low sustained tones through an analogue stage can keep |r| near 1 at every
 * lag (its low-frequency phase response moves the shallow peak): if even the
 * weakest lag correlates this strongly, the curve is flat and cannot resolve
 * frame offsets, so lag 0 is accepted.
 */
export const LAG_CHECK_FLAT_CORRELATION_FLOOR = 0.97;

export interface LagSample {
  readonly lag: number;
  readonly correlation: number;
}

export interface LagCheckResult {
  /** True when the peak is at lag 0, lag 0 is within tolerance of the peak, or the curve is flat and high. */
  readonly ok: boolean;
  readonly peakLag: number;
  readonly peakCorrelation: number;
  readonly correlationAtZero: number;
  /** A negative correlation at lag 0 means opposite polarity (kept, not refused). */
  readonly polarityInverted: boolean;
  readonly windowStartFrame: number;
  readonly windowFrames: number;
  readonly lags: readonly LagSample[];
}

function validatePair(
  dry: readonly Float64Array[],
  wet: readonly Float64Array[],
  sampleRate: number,
): number {
  if (!Number.isFinite(sampleRate) || sampleRate <= 0) {
    throw new Error(`Invalid sample rate ${String(sampleRate)} for alignment check`);
  }
  if (dry.length < 1 || dry.length > 2 || dry.length !== wet.length) {
    throw new Error("Alignment check needs equal 1 or 2 planar channels");
  }
  const frames = dry[0]!.length;
  for (let channel = 0; channel < dry.length; channel += 1) {
    if (dry[channel]!.length !== frames || wet[channel]!.length !== frames) {
      throw new Error("Alignment check channels must be equal-length planar Float64Arrays");
    }
  }
  return frames;
}

/** Start of the loudest `windowFrames` window of `channels` (energy, channels summed). */
export function loudestWindowStart(
  channels: readonly Float64Array[],
  windowFrames: number,
): number {
  const frames = channels[0]?.length ?? 0;
  if (frames === 0 || windowFrames <= 0) return 0;
  const width = Math.min(windowFrames, frames);
  let energy = 0;
  for (let i = 0; i < width; i += 1) {
    for (const channel of channels) {
      const v = channel[i]!;
      energy += v * v;
    }
  }
  let bestStart = 0;
  let bestEnergy = energy;
  for (let start = 1; start + width <= frames; start += 1) {
    const leaving = start - 1;
    const entering = start + width - 1;
    for (const channel of channels) {
      const a = channel[leaving]!;
      const b = channel[entering]!;
      energy += b * b - a * a;
    }
    if (energy > bestEnergy) {
      bestEnergy = energy;
      bestStart = start;
    }
  }
  return bestStart;
}

export function checkAlignmentLag(
  dry: readonly Float64Array[],
  wet: readonly Float64Array[],
  sampleRate: number,
  maxLagFrames: number = LAG_CHECK_MAX_FRAMES,
): LagCheckResult {
  const frames = validatePair(dry, wet, sampleRate);
  if (!Number.isInteger(maxLagFrames) || maxLagFrames < 0 || maxLagFrames > 1024) {
    throw new Error(`Invalid alignment max lag ${String(maxLagFrames)}`);
  }
  const windowFrames = frames > 0
    ? Math.min(frames, Math.max(1, Math.round(LAG_CHECK_SECONDS * sampleRate)))
    : 0;
  const windowStartFrame = loudestWindowStart(dry, windowFrames);
  const windowEnd = windowStartFrame + windowFrames;

  const lags: LagSample[] = [];
  let peakLag = 0;
  let peakAbs = -1;
  let peakCorrelation = 0;
  let correlationAtZero = 0;

  for (let lag = -maxLagFrames; lag <= maxLagFrames; lag += 1) {
    // Clamp the overlap to both the chosen window and the full passage.
    const from = Math.max(windowStartFrame, -lag);
    const to = Math.min(windowEnd, frames - lag);
    let numerator = 0;
    let sumA2 = 0;
    let sumB2 = 0;
    for (let i = from; i < to; i += 1) {
      const j = i + lag;
      for (let channel = 0; channel < dry.length; channel += 1) {
        // First differences remove DC and low-frequency flatness from the
        // correlation curve, keeping frame shifts sharp on sustained tones.
        const dryChannel = dry[channel]!;
        const wetChannel = wet[channel]!;
        const a = dryChannel[i]! - (i > 0 ? dryChannel[i - 1]! : 0);
        const b = wetChannel[j]! - (j > 0 ? wetChannel[j - 1]! : 0);
        numerator += a * b;
        sumA2 += a * a;
        sumB2 += b * b;
      }
    }
    const denominator = Math.sqrt(sumA2 * sumB2);
    const correlation = denominator > 0 && Number.isFinite(denominator)
      ? numerator / denominator
      : 0;
    lags.push(Object.freeze({ lag, correlation }));
    if (lag === 0) correlationAtZero = correlation;
    const magnitude = Math.abs(correlation);
    // Deterministic tie-break: the smaller |lag| (0 first) wins ties.
    if (
      magnitude > peakAbs + 1e-15 ||
      (Math.abs(magnitude - peakAbs) <= 1e-15 && Math.abs(lag) < Math.abs(peakLag))
    ) {
      peakAbs = magnitude;
      peakLag = lag;
      peakCorrelation = correlation;
    }
  }

  const hasEnergy = lags.some((sample) => Math.abs(sample.correlation) > 0);
  const zeroWithinPeak = Math.abs(correlationAtZero) >= peakAbs - LAG_CHECK_ZERO_TOLERANCE;
  const flattest = lags.reduce((min, sample) => Math.min(min, Math.abs(sample.correlation)), 1);
  const flatCurve = flattest >= LAG_CHECK_FLAT_CORRELATION_FLOOR;
  const ok = frames > 0 && hasEnergy && (peakLag === 0 || zeroWithinPeak || flatCurve);
  return Object.freeze({
    ok,
    peakLag,
    peakCorrelation,
    correlationAtZero,
    polarityInverted: correlationAtZero < 0,
    windowStartFrame,
    windowFrames,
    lags: Object.freeze(lags),
  });
}

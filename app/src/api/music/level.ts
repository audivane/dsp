/**
 * Measured A/B level matching for the offline demo engine.
 *
 * A TypeScript port of the native control-plane measurement:
 * - K-weighting (BS.1770 digital shelf + high pass) in 100 ms hops, as in
 *   `crates/dsp-core/src/level/ab_measure.rs` and `level/loudness.rs`.
 * - 400 ms blocks from four overlapping hops, gated on A at −70 LUFS
 *   absolute and −10 LU relative, exactly as in
 *   `crates/daemon/src/control/ab_measure.rs`.
 * - `offset_db = 10·log10(ΣE_A / ΣE_B)` over the blocks passing both gates.
 *
 * `measureLevelOffset` is pure and takes planar Float64 channels; the worker
 * and tests pass the exact rendered/dry passages. Gains never boost and one
 * shared headroom cut keeps the louder side's sample peak at most −1 dBFS.
 */

const PI = Math.PI;

/** BS.1770 K-weighting shelf design constants (mirror loudness.rs). */
const K_SHELF_F0 = 1_681.974_450_955_533;
const K_SHELF_GAIN_DB = 3.999_843_853_973_347;
const K_SHELF_Q = 0.707_175_236_955_419_6;
const K_SHELF_VB_EXP = 0.499_666_774_154_541_6;
const K_HP_F0 = 38.135_470_876_024_44;
const K_HP_Q = 0.500_327_037_323_877_3;
const LUFS_OFFSET = -0.691;
const ABSOLUTE_GATE_LUFS = -70;
const RELATIVE_GATE_LU = 10;
const HOP_SECONDS = 0.1;
const BLOCK_HOPS = 4;

const AB_HEADROOM_CEILING_DBFS = -1;
const AB_HEADROOM_MAX_DB = 12;

export type BiquadCoefficients = readonly [number, number, number, number, number];

/** K-weighting high shelf, bilinearly transformed for `sampleRate`. */
function kWeightingShelf(sampleRate: number): BiquadCoefficients {
  const fs = sampleRate;
  const f0 = Math.min(K_SHELF_F0, 0.45 * fs);
  const k = Math.tan(PI * f0 / fs);
  const vh = 10 ** (K_SHELF_GAIN_DB / 20);
  const vb = vh ** K_SHELF_VB_EXP;
  const a0 = 1 + k / K_SHELF_Q + k * k;
  return [
    (vh + vb * k / K_SHELF_Q + k * k) / a0,
    2 * (k * k - vh) / a0,
    (vh - vb * k / K_SHELF_Q + k * k) / a0,
    2 * (k * k - 1) / a0,
    (1 - k / K_SHELF_Q + k * k) / a0,
  ];
}

/** K-weighting high pass, bilinearly transformed for `sampleRate`. */
function kWeightingHighPass(sampleRate: number): BiquadCoefficients {
  const fs = sampleRate;
  const f0 = Math.min(K_HP_F0, 0.45 * fs);
  const k = Math.tan(PI * f0 / fs);
  const a0 = 1 + k / K_HP_Q + k * k;
  return [
    1,
    -2,
    1,
    2 * (k * k - 1) / a0,
    (1 - k / K_HP_Q + k * k) / a0,
  ];
}

/** Direct-form II transposed biquad step, the same operation order as Rust. */
export function biquadStep(
  coeff: BiquadCoefficients,
  state: [number, number],
  x: number,
): number {
  const y = coeff[0] * x + state[0];
  state[0] = coeff[1] * x - coeff[3] * y + state[1];
  state[1] = coeff[2] * x - coeff[4] * y;
  return y;
}

function blockLoudness(energy: number): number {
  return LUFS_OFFSET + 10 * Math.log10(energy);
}

export interface LevelMeasurement {
  /** dB to add to B so B is as loud as A (`10·log10(ΣE_A/ΣE_B)`, gated). */
  readonly offset_db: number;
  /** Contributing gated blocks × 0.1 s. */
  readonly seconds: number;
  /** Blocks that passed both gates (A absolute and relative). */
  readonly blocks: number;
  /** Blocks that passed A's absolute gate before the relative gate. */
  readonly gated_blocks: number;
}

function validatePassagePair(
  a: readonly Float64Array[],
  b: readonly Float64Array[],
  sampleRate: number,
): number {
  if (!Number.isFinite(sampleRate) || sampleRate <= 0) {
    throw new Error(`Invalid sample rate ${String(sampleRate)} for level measurement`);
  }
  if (a.length < 1 || a.length > 2 || a.length !== b.length) {
    throw new Error("A and B must have the same 1 or 2 planar Float64 channels");
  }
  const frames = a[0]!.length;
  for (let channel = 0; channel < a.length; channel += 1) {
    if (a[channel]!.length !== frames || b[channel]!.length !== frames) {
      throw new Error("A and B channels must be equal-length planar Float64Arrays");
    }
  }
  return frames;
}

/**
 * Gated measured offset over complete 100 ms hops of the whole passage.
 * Returns null when no block passes the gates (silence or B silent).
 * The filter state starts at rest and carries across the passage, as the
 * native audio-thread meter does.
 */
export function measureLevelOffset(
  a: readonly Float64Array[],
  b: readonly Float64Array[],
  sampleRate: number,
): LevelMeasurement | null {
  const frames = validatePassagePair(a, b, sampleRate);
  const channels = a.length;
  const hopFrames = Math.max(1, Math.round(HOP_SECONDS * sampleRate));
  const completeHops = Math.floor(frames / hopFrames);
  if (completeHops === 0) return null;

  const shelf = kWeightingShelf(sampleRate);
  const highPass = kWeightingHighPass(sampleRate);
  const makeState = () =>
    Array.from({ length: channels }, () => [
      [0, 0] as [number, number],
      [0, 0] as [number, number],
    ]);
  const stateA = makeState();
  const stateB = makeState();

  const hopEnergies = (samples: readonly Float64Array[], states: [number, number][][]): number[] => {
    const hops = new Array<number>(completeHops);
    for (let hop = 0; hop < completeHops; hop += 1) {
      const start = hop * hopFrames;
      const end = start + hopFrames;
      let sum = 0;
      for (let channel = 0; channel < channels; channel += 1) {
        const input = samples[channel]!;
        const state = states[channel]!;
        const shelfState = state[0]!;
        const hpState = state[1]!;
        for (let i = start; i < end; i += 1) {
          const y = biquadStep(highPass, hpState, biquadStep(shelf, shelfState, input[i]!));
          sum += y * y;
        }
      }
      hops[hop] = sum / hopFrames;
    }
    return hops;
  };

  const hopA = hopEnergies(a, stateA);
  const hopB = hopEnergies(b, stateB);

  // Following Measurement::push: blocks are the trailing four hops, the
  // absolute gate drops blocks on A, and the relative gate is recomputed over
  // all kept blocks. The final offset is therefore the same as the last
  // `integrate()` after the whole passage was fed.
  const blocks: { a: number; b: number }[] = [];
  for (let hop = BLOCK_HOPS - 1; hop < completeHops; hop += 1) {
    let sumA = 0;
    let sumB = 0;
    for (let k = 0; k < BLOCK_HOPS; k += 1) {
      sumA += hopA[hop - k]!;
      sumB += hopB[hop - k]!;
    }
    const blockA = sumA / BLOCK_HOPS;
    const blockB = sumB / BLOCK_HOPS;
    if (!Number.isFinite(blockA) || !Number.isFinite(blockB) || blockA < 0 || blockB < 0) {
      // A non-finite hop restarts the four-hop block in the native meter.
      continue;
    }
    const la = blockLoudness(blockA);
    if (Number.isNaN(la) || la <= ABSOLUTE_GATE_LUFS) continue;
    blocks.push({ a: blockA, b: blockB });
  }
  if (blocks.length === 0) return null;

  let sumAllA = 0;
  for (const block of blocks) sumAllA += block.a;
  const threshold = blockLoudness(sumAllA / blocks.length) - RELATIVE_GATE_LU;
  let sa = 0;
  let sb = 0;
  let counted = 0;
  for (const block of blocks) {
    if (blockLoudness(block.a) > threshold) {
      sa += block.a;
      sb += block.b;
      counted += 1;
    }
  }
  if (!(sb > 0) || !(sa > 0)) return null;
  const offset = 10 * Math.log10(sa / sb);
  if (!Number.isFinite(offset)) return null;
  return Object.freeze({
    offset_db: offset,
    seconds: counted * HOP_SECONDS,
    blocks: counted,
    gated_blocks: blocks.length,
  });
}

/** Convenience: only the measured offset in dB, or null when there is no match. */
export function measuredOffsetDb(
  a: readonly Float64Array[],
  b: readonly Float64Array[],
  sampleRate: number,
): number | null {
  return measureLevelOffset(a, b, sampleRate)?.offset_db ?? null;
}

export function dbToLinear(db: number): number {
  return 10 ** (db / 20);
}

export function linearToDb(linear: number): number {
  return 20 * Math.log10(linear);
}

/** Largest absolute sample over all channels. */
export function samplePeak(channels: readonly Float64Array[]): number {
  let peak = 0;
  for (const channel of channels) {
    for (let i = 0; i < channel.length; i += 1) {
      const mag = Math.abs(channel[i]!);
      if (mag > peak) peak = mag;
    }
  }
  return peak;
}

export interface LevelGains {
  readonly offset_db: number;
  /** A's level-match gain, dB, never above 0. */
  readonly gain_a_db: number;
  /** B's level-match gain, dB, never above 0. */
  readonly gain_b_db: number;
  /** Positive shared cut, dB (0..12), applied equally to both sides. */
  readonly headroom_db: number;
  /** Final linear gains, level match and shared headroom folded in. */
  readonly linear_a: number;
  readonly linear_b: number;
  /** Peaks after all gains, for checking the −1 dBFS shared ceiling. */
  readonly peak_a: number;
  readonly peak_b: number;
}

/**
 * Never-boost level gains plus one shared headroom cut. The louder side's
 * sample peak after level gains and the shared cut stays at or below −1 dBFS
 * (capped at 12 dB like the app's auto headroom).
 */
export function computeLevelGains(
  offsetDbInput: number,
  peakA: number,
  peakB: number,
): LevelGains {
  const offsetDb = Number.isFinite(offsetDbInput) ? offsetDbInput : 0;
  const gainA = Math.min(0, -offsetDb);
  // `-o + o` can round to a tiny positive number: never above 0 dB.
  const gainB = Math.min(0, gainA + offsetDb);
  const safePeak = (v: number) => (Number.isFinite(v) && v > 0 ? v : 0);
  const peakAAfterLevel = safePeak(peakA) * dbToLinear(gainA);
  const peakBAfterLevel = safePeak(peakB) * dbToLinear(gainB);
  const louderAfterLevel = Math.max(peakAAfterLevel, peakBAfterLevel);
  const ceiling = dbToLinear(AB_HEADROOM_CEILING_DBFS);
  const needed = louderAfterLevel > ceiling && ceiling > 0
    ? linearToDb(louderAfterLevel / ceiling)
    : 0;
  const headroomDb = Math.min(AB_HEADROOM_MAX_DB, Math.max(0, needed));
  const linearA = dbToLinear(gainA - headroomDb);
  const linearB = dbToLinear(gainB - headroomDb);
  return Object.freeze({
    offset_db: offsetDb,
    gain_a_db: gainA,
    gain_b_db: gainB,
    headroom_db: headroomDb,
    linear_a: linearA,
    linear_b: linearB,
    peak_a: safePeak(peakA) * linearA,
    peak_b: safePeak(peakB) * linearB,
  });
}

/** Samples whose magnitude exceeds full scale after the given linear gain. */
export function countOvers(
  channels: readonly Float64Array[],
  linearGain: number,
): { readonly channels: readonly number[]; readonly total: number } {
  const perChannel: number[] = [];
  let total = 0;
  for (const channel of channels) {
    let count = 0;
    for (let i = 0; i < channel.length; i += 1) {
      if (Math.abs(channel[i]! * linearGain) > 1) count += 1;
    }
    perChannel.push(count);
    total += count;
  }
  return { channels: Object.freeze(perChannel), total };
}

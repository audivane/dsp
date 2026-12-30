/**
 * Parity between the TypeScript level port (`level.ts`) and the committed
 * native fixture `__fixtures__/level-offset.json`.
 *
 * Every case is rebuilt from the fixture's signal and generator specs with
 * the same left-to-right binary64 arithmetic as
 * `crates/daemon/tests/common/level_offset.rs`: signed 32-bit wrapping LCG
 * (Math.imul gives the exact low 32 bits), three one-pole low-pass states per
 * channel, and the tone recurrence with the stored full-precision constants.
 * The programme pair renders A through the real vendored wasm (verified SHA,
 * the adaptor in `harmonicsWasm.ts`, and the same `renderPassage` path as the
 * render worker) and trims both sides at the fixture's latency.
 */

import { readFileSync } from "node:fs";
import { afterAll, describe, expect, it } from "vitest";
import rawFixture from "./__fixtures__/level-offset.json";
import { loadHarmonicsWasm, type VerifiedHarmonicsModule } from "./harmonicsWasm";
import { HARMONICS_LOCK } from "./lock";
import { measureLevelOffset, measuredOffsetDb } from "./level";
import { renderPassage } from "./renderCore";

interface LcgSpec {
  readonly multiplier: number;
  readonly increment: number;
  readonly modulus: number;
  readonly shift_right: number;
}

interface PinkSpec {
  readonly coefficients: readonly number[];
  readonly weights: readonly number[];
}

interface GeneratorSpec {
  readonly lcg: LcgSpec;
  readonly pink: PinkSpec;
}

interface PinkScaledSignal {
  readonly kind: "pink_scaled";
  readonly lcg_seed: number;
  readonly a_amplitude: number;
  readonly b_gain: number;
}

interface ToneBurstSignal {
  readonly kind: "tone_burst_vs_quiet_tone";
  readonly two_cos_omega: number;
  readonly sin_omega: number;
  readonly burst_period_frames: number;
  readonly burst_on_frames: number;
  readonly a_amplitude: number;
  readonly b_amplitude: number;
}

interface NoiseWithBurstSignal {
  readonly kind: "noise_with_burst";
  readonly lcg_seed: number;
  readonly a_amplitude: number;
  readonly quiet_frames: number;
  readonly quiet_gain: number;
  readonly burst_start_frames: number;
  readonly burst_end_frames: number;
  readonly burst_gain: number;
}

interface SilentANoiseBSignal {
  readonly kind: "silent_a_noise_b";
  readonly lcg_seed: number;
  readonly b_amplitude: number;
}

interface ProgrammeSignal {
  readonly kind: "pink_triangle_programme";
  readonly lcg_seed: number;
  readonly amplitude: number;
  readonly envelope_low: number;
  readonly envelope_high: number;
  readonly envelope_period_frames: number;
  readonly stage: {
    readonly kind: "harmonics_stage";
    readonly system: string;
    readonly source_clip: boolean;
    readonly block_frames: number;
  };
}

type SignalSpec =
  | PinkScaledSignal
  | ToneBurstSignal
  | NoiseWithBurstSignal
  | SilentANoiseBSignal
  | ProgrammeSignal;

interface FixtureCase {
  readonly id: string;
  readonly pair: string;
  readonly sample_rate: number;
  readonly channels: number;
  readonly frames: number;
  readonly analyzed_frames: number;
  readonly latency_frames: number;
  readonly offset_db: number | null;
  readonly kept_blocks: number;
  readonly total_blocks: number;
  readonly signal: SignalSpec;
}

interface MeasurementSpec {
  readonly hop_seconds: number;
  readonly block_hops: number;
}

interface Fixture {
  readonly cases: readonly FixtureCase[];
  readonly generator: GeneratorSpec;
  readonly measurement: MeasurementSpec;
}

const FIXTURE = rawFixture as unknown as Fixture;
const CASES = FIXTURE.cases;
const GENERATOR = FIXTURE.generator;
const MEASUREMENT = FIXTURE.measurement;
const TEST_TIMEOUT_MS = 30_000;

/** Integer LCG and pink filter from the fixture's generator spec. */
function pinkNoise(
  frames: number,
  channels: number,
  seed: number,
  generator: GeneratorSpec,
): Float64Array[] {
  const { lcg, pink } = generator;
  const shiftRange = lcg.modulus / 2 ** lcg.shift_right;
  const halfRange = shiftRange / 2;
  let state = seed >>> 0;
  const lp = Array.from({ length: channels }, () => [0, 0, 0]);
  const out = Array.from({ length: channels }, () => new Float64Array(frames));
  for (let i = 0; i < frames; i += 1) {
    for (let channel = 0; channel < channels; channel += 1) {
      // Exact low 32 bits of state * multiplier + increment (mod 2^32).
      state = (Math.imul(state, lcg.multiplier) + lcg.increment) >>> 0;
      const w = ((state >>> lcg.shift_right) - halfRange) / halfRange;
      const states = lp[channel]!;
      for (let k = 0; k < 3; k += 1) {
        states[k] = states[k]! + (w - states[k]!) * pink.coefficients[k]!;
      }
      const p = pink.weights[0]! * states[0]!
        + pink.weights[1]! * states[1]!
        + pink.weights[2]! * states[2]!;
      out[channel]![i] = p;
    }
  }
  return out;
}

/** Tone recurrence with the fixture's stored constants (no trig call). */
function toneSamples(frames: number, signal: ToneBurstSignal): Float64Array {
  const out = new Float64Array(frames);
  let yPrev = 0;
  let y = signal.sin_omega;
  for (let i = 0; i < frames; i += 1) {
    out[i] = y;
    const next = signal.two_cos_omega * y - yPrev;
    yPrev = y;
    y = next;
  }
  return out;
}

function buildSignals(
  c: FixtureCase,
  generator: GeneratorSpec,
): { readonly a: Float64Array[]; readonly b: Float64Array[] } {
  const { frames, channels, signal } = c;
  const a = Array.from({ length: channels }, () => new Float64Array(frames));
  const b = Array.from({ length: channels }, () => new Float64Array(frames));
  switch (signal.kind) {
    case "pink_scaled": {
      const p = pinkNoise(frames, channels, signal.lcg_seed, generator);
      for (let channel = 0; channel < channels; channel += 1) {
        for (let i = 0; i < frames; i += 1) {
          const av = signal.a_amplitude * p[channel]![i]!;
          a[channel]![i] = av;
          b[channel]![i] = av * signal.b_gain;
        }
      }
      break;
    }
    case "tone_burst_vs_quiet_tone": {
      const y = toneSamples(frames, signal);
      for (let i = 0; i < frames; i += 1) {
        const active = i % signal.burst_period_frames < signal.burst_on_frames;
        for (let channel = 0; channel < channels; channel += 1) {
          if (active) a[channel]![i] = signal.a_amplitude * y[i]!;
          b[channel]![i] = signal.b_amplitude * y[i]!;
        }
      }
      break;
    }
    case "noise_with_burst": {
      const p = pinkNoise(frames, channels, signal.lcg_seed, generator);
      for (let channel = 0; channel < channels; channel += 1) {
        for (let i = 0; i < frames; i += 1) {
          const envGain = i < signal.quiet_frames ? signal.quiet_gain : 1;
          const sample = p[channel]![i]!;
          const av = (signal.a_amplitude * envGain) * sample;
          a[channel]![i] = av;
          const burst = i >= signal.burst_start_frames && i < signal.burst_end_frames
            ? (signal.a_amplitude * signal.burst_gain) * sample
            : 0;
          b[channel]![i] = av + burst;
        }
      }
      break;
    }
    case "silent_a_noise_b": {
      const p = pinkNoise(frames, channels, signal.lcg_seed, generator);
      for (let channel = 0; channel < channels; channel += 1) {
        for (let i = 0; i < frames; i += 1) {
          a[channel]![i] = 0;
          b[channel]![i] = signal.b_amplitude * p[channel]![i]!;
        }
      }
      break;
    }
    case "pink_triangle_programme":
      throw new Error("programme_set_amp B must be rendered through the wasm stage");
  }
  return { a, b };
}

function buildProgrammeA(c: FixtureCase, signal: ProgrammeSignal, generator: GeneratorSpec): Float64Array[] {
  const { frames, channels } = c;
  const p = pinkNoise(frames, channels, signal.lcg_seed, generator);
  const a = Array.from({ length: channels }, () => new Float64Array(frames));
  for (let channel = 0; channel < channels; channel += 1) {
    for (let i = 0; i < frames; i += 1) {
      const x = (i % signal.envelope_period_frames) / signal.envelope_period_frames;
      const tri = 1 - Math.abs(2 * x - 1);
      const env = signal.envelope_low + (signal.envelope_high - signal.envelope_low) * tri;
      a[channel]![i] = (signal.amplitude * env) * p[channel]![i]!;
    }
  }
  return a;
}

const WASM_URL = new URL(`../../assets/wasm/${HARMONICS_LOCK.artifact}`, import.meta.url);
let wasmModulePromise: Promise<VerifiedHarmonicsModule> | null = null;

function loadWasmOnce(): Promise<VerifiedHarmonicsModule> {
  if (wasmModulePromise === null) {
    wasmModulePromise = Promise.resolve().then(() =>
      loadHarmonicsWasm(readFileSync(WASM_URL), HARMONICS_LOCK.sha256)
    );
  }
  return wasmModulePromise;
}

const differences: { readonly id: string; readonly delta: number }[] = [];

function expectedTotalBlocks(c: FixtureCase): number {
  const rate = c.sample_rate;
  const hopFrames = Math.max(1, Math.round(MEASUREMENT.hop_seconds * rate));
  const completeHops = Math.floor(c.analyzed_frames / hopFrames);
  return Math.max(0, completeHops - (MEASUREMENT.block_hops - 1));
}

describe("level offset parity with the native fixture", () => {
  it("covers all 10 fixture cases", () => {
    expect(CASES).toHaveLength(10);
  });

  for (const c of CASES) {
    it(c.id, async (ctx) => {
      const rate = c.sample_rate;
      let a: Float64Array[];
      let b: Float64Array[];

      if (c.signal.kind === "pink_triangle_programme") {
        const signal = c.signal;
        expect(signal.stage.kind).toBe("harmonics_stage");
        expect(signal.stage.system).toBe("set_amp");
        expect(signal.stage.source_clip).toBe(true);
        expect(signal.stage.block_frames).toBe(1024);
        a = buildProgrammeA(c, signal, GENERATOR);

        let module: VerifiedHarmonicsModule;
        try {
          module = await loadWasmOnce();
        } catch (error: unknown) {
          const reason = error instanceof Error ? error.message : String(error);
          ctx.skip(`vendored Harmonics WASM could not load in this test environment: ${reason}`);
          return;
        }
        const rendered = await renderPassage(module, a, rate, signal.stage.system, {
          yieldEveryMs: 10_000,
        });
        expect(rendered.latencyFrames).toBe(c.latency_frames);
        expect(c.analyzed_frames).toBe(c.frames - rendered.latencyFrames);
        expect(rendered.wet).toHaveLength(c.channels);
        const analyzed = c.analyzed_frames;
        // Native: A_analyzed = A[0..analyzed], B_analyzed = stage(A)[latency..frames].
        // renderPassage returns the latency-compensated stage output for all
        // `frames` dry frames, so its first `analyzed` frames are that trim.
        a = a.map((channel) => channel.subarray(0, analyzed));
        b = rendered.wet.map((channel) => channel.subarray(0, analyzed));
      } else {
        expect(c.latency_frames).toBe(0);
        expect(c.analyzed_frames).toBe(c.frames);
        ({ a, b } = buildSignals(c, GENERATOR));
      }

      const measured = measureLevelOffset(a, b, rate);
      const offsetOnly = measuredOffsetDb(a, b, rate);
      const totalBlocks = expectedTotalBlocks(c);
      expect(totalBlocks).toBe(c.total_blocks);

      if (c.offset_db === null) {
        expect(measured).toBeNull();
        expect(offsetOnly).toBeNull();
        expect(c.kept_blocks).toBe(0);
        console.log(`${c.id}: offset=null kept=0/${c.kept_blocks} total=${totalBlocks}/${c.total_blocks}`);
        return;
      }

      expect(measured).not.toBeNull();
      const result = measured!;
      const offset = result.offset_db;
      expect(offsetOnly).toBe(offset);
      expect(result.blocks).toBe(c.kept_blocks);
      expect(result.seconds).toBeCloseTo(c.kept_blocks * MEASUREMENT.hop_seconds, 12);
      const delta = offset - c.offset_db;
      differences.push({ id: c.id, delta });
      const absDelta = Math.abs(delta);
      console.log(
        `${c.id}: offset ts=${offset.toFixed(12)} native=${c.offset_db.toFixed(12)} ` +
          `delta=${delta.toExponential(6)} dB kept=${result.blocks}/${c.kept_blocks} ` +
          `total=${totalBlocks}/${c.total_blocks}`,
      );
      expect(absDelta).toBeLessThanOrEqual(0.01);
    }, TEST_TIMEOUT_MS);
  }

  afterAll(() => {
    if (differences.length === 0) return;
    let worst = differences[0]!;
    for (const entry of differences) {
      if (Math.abs(entry.delta) > Math.abs(worst.delta)) worst = entry;
    }
    console.log(
      `level parity max |offset delta| = ${Math.abs(worst.delta).toExponential(6)} dB (${worst.id})`,
    );
  });
});

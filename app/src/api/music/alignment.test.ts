import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import lock from "../../assets/wasm/harmonics.lock.json";
import { checkAlignmentLag, loudestWindowStart } from "./alignment";
import { loadHarmonicsWasm, type VerifiedHarmonicsModule } from "./harmonicsWasm";
import { renderPassage } from "./renderCore";
import { noise, tone } from "./testSupport";

const FS = 48_000;
const WASM_URL = new URL("../../assets/wasm/harmonics-2-3598832c.wasm", import.meta.url);
let realModule: Promise<VerifiedHarmonicsModule> | null = null;

function loadRealModule(): Promise<VerifiedHarmonicsModule> {
  realModule ??= loadHarmonicsWasm(readFileSync(WASM_URL), lock.sha256);
  return realModule;
}

async function realRender(
  dry: readonly Float64Array[],
  sampleRate: number,
  systemId: string,
): Promise<readonly Float64Array[]> {
  const module = await loadRealModule();
  const result = await renderPassage(module, dry, sampleRate, systemId, { yieldEveryMs: 10_000 });
  return result.wet;
}

function shifted(signal: Float64Array[], delay: number): Float64Array[] {
  return signal.map((channel) => {
    const out = new Float64Array(channel.length);
    for (let i = 0; i < channel.length; i += 1) {
      const j = i - delay;
      out[i] = j >= 0 && j < channel.length ? channel[j]! : 0;
    }
    return out;
  });
}

/** Chord-like tones with harmonics and slow amplitude movement, stereo. */
function musicLike(frames: number, sampleRate: number): Float64Array[] {
  const notes = [220, 329.63, 440, 659.25, 880, 1318.51];
  const out: Float64Array[] = [];
  for (let channel = 0; channel < 2; channel += 1) {
    const data = new Float64Array(frames);
    for (let i = 0; i < frames; i += 1) {
      const t = i / sampleRate;
      const swell = 0.55 + 0.35 * Math.sin(2 * Math.PI * 0.7 * t + channel * 0.4);
      let sample = 0;
      for (let n = 0; n < notes.length; n += 1) {
        const frequency = notes[n]!;
        const phase = channel * 0.13 + n * 0.37;
        sample += Math.sin(2 * Math.PI * frequency * t + phase) / (n + 1);
        sample += 0.35 * Math.sin(2 * Math.PI * 2 * frequency * t + phase) / (n + 1);
      }
      data[i] = 0.22 * swell * sample;
    }
    out.push(data);
  }
  return out;
}

describe("alignment lag check", () => {
  it("accepts identical sample-aligned sides with peak at lag 0", () => {
    const dry = noise(FS * 3, 0.2, 2);
    const wet = dry.map((channel) => channel.map((v) => v * 0.5));
    const result = checkAlignmentLag(dry, wet, FS);
    expect(result.ok).toBe(true);
    expect(result.peakLag).toBe(0);
    expect(result.correlationAtZero).toBeGreaterThan(0.999999);
    expect(result.polarityInverted).toBe(false);
    expect(result.lags.map((s) => s.lag)).toEqual([-8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
  });

  it("refuses a one-sample shift", () => {
    const dry = noise(FS * 3, 0.2, 2);
    const wet = shifted(dry, 1);
    const result = checkAlignmentLag(dry, wet, FS);
    expect(result.ok).toBe(false);
    expect(result.peakLag).toBe(1);
  });

  it("refuses a negative shift too", () => {
    const dry = noise(FS * 3, 0.2, 2);
    const wet = shifted(dry, -2);
    const result = checkAlignmentLag(dry, wet, FS);
    expect(result.ok).toBe(false);
    expect(result.peakLag).toBe(-2);
  });

  it("keeps opposite polarity as a flag, not a timing refusal, when aligned", () => {
    const dry = noise(FS * 3, 0.2, 1);
    const wet = dry.map((channel) => channel.map((v) => -v));
    const result = checkAlignmentLag(dry, wet, FS);
    expect(result.peakLag).toBe(0);
    expect(result.ok).toBe(true);
    expect(result.polarityInverted).toBe(true);
  });

  it("refuses silence (no correlation energy)", () => {
    const silent = [new Float64Array(FS * 2)];
    const result = checkAlignmentLag(silent, silent, FS);
    expect(result.ok).toBe(false);
  });

  it("checks the loudest 2 s, so a shifted loud section is caught even with quiet material elsewhere", () => {
    const frames = FS * 8;
    const dry = noise(frames, 0.002, 1, 7);
    const loud = noise(FS * 2, 0.4, 1, 99);
    dry[0]!.set(loud[0]!, FS * 4);
    const wet = shifted(dry, 1);
    const result = checkAlignmentLag(dry, wet, FS);
    expect(result.windowStartFrame).toBe(FS * 4);
    expect(result.windowFrames).toBe(FS * 2);
    expect(result.ok).toBe(false);
    expect(result.peakLag).toBe(1);
  });

  it("finds the loudest window start", () => {
    const data = new Float64Array(1000);
    data[500] = 1;
    const start = loudestWindowStart([data], 100);
    // Any window containing the single loud sample is equally loud; the first
    // such window is chosen.
    expect(start).toBeLessThanOrEqual(500);
    expect(start + 100).toBeGreaterThan(500);
    expect(loudestWindowStart([new Float64Array(10)], 100)).toBe(0);
  });

  it.each([
    [44_100, "set_amp"],
    [44_100, "class_a_ss_amp"],
    [48_000, "set_amp"],
    [48_000, "class_a_ss_amp"],
  ] as const)("accepts a real-wasm 6 s 50 Hz stereo sine at %i Hz (%s)", async (rate, systemId) => {
    const dry = tone(6 * rate, rate, 50, 0.5, 2);
    const wet = await realRender(dry, rate, systemId);
    const result = checkAlignmentLag(dry, wet, rate);
    expect(result.ok).toBe(true);
  }, 60_000);

  it.each([
    [44_100, "set_amp"],
    [44_100, "class_a_ss_amp"],
    [48_000, "set_amp"],
    [48_000, "class_a_ss_amp"],
  ] as const)("accepts real-wasm noise at %i Hz (%s)", async (rate, systemId) => {
    const dry = noise(2 * rate, 0.25, 1, 0x51f15e + rate);
    const wet = await realRender(dry, rate, systemId);
    const result = checkAlignmentLag(dry, wet, rate);
    expect(result.ok).toBe(true);
  }, 60_000);

  const materials: readonly [string, (frames: number, rate: number) => Float64Array[]][] = [
    ["noise", (frames) => noise(frames, 0.2, 2, 0xabc123)],
    ["music-like material", musicLike],
  ];
  for (const [material, make] of materials) {
    for (const delay of [1, 3, 8]) {
      it(`refuses a deliberate ${delay}-frame shift of B on ${material}`, () => {
        const dry = make(3 * FS, FS);
        const wet = shifted(dry, delay);
        const result = checkAlignmentLag(dry, wet, FS);
        expect(result.ok).toBe(false);
        expect(result.peakLag).toBe(delay);
      });
    }
  }
});

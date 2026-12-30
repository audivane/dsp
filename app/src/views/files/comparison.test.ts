import { ComparisonDeck } from "./comparisonDeck";
import { describe, expect, it } from "vitest";
import { verifyExport } from "../../lib/ab/abBlind";
import { answerTrial, comparisonKey, finishRun, prepareComparison, startRun, type PreparedPair } from "./comparisonLogic";

function tone() {
  return Float32Array.from({ length: 48000 }, (_, i) => 0.4 * Math.sin(Math.floor(i / 2) * 0.12));
}
function pair(): PreparedPair {
  const a = tone();
  const b = a.slice();
  b[20] += 0.2;
  return { a, b, identical: false, codecOnly: true, labels: ["/private/file", "test.wav"], recipe: { kbps: 128 } };
}

describe("file comparison", () => {
  it("rejects invalid, silent, too short and unsafe samples", () => {
    const p = pair();
    p.a[0] = NaN;
    expect(() => prepareComparison(p)).toThrow(/samples/);
    p.a.fill(0);
    expect(() => prepareComparison(p)).toThrow(/audible/);
    p.a = tone();
    p.b.fill(1e-10);
    expect(() => prepareComparison(p)).toThrow(/audible/);
    p.b = tone();
    p.a[0] = p.b[0] = 12;
    expect(() => prepareComparison(p)).toThrow(/headroom/);
    p.a = p.b = tone().slice(0, 100);
    expect(() => prepareComparison(p)).toThrow(/400/);
  });
  it("matches interleaved stereo and computes a ceiling-safe residual", () => {
    const p = pair();
    p.a[1] = 1;
    p.b[1] = -1;
    const {
      channels: [a, b, diff],
      maxGain,
      evidence,
    } = prepareComparison(p);
    expect(a[1][0]).toBeCloseTo(evidence.gains.linear_a);
    expect(diff[1][0]).toBeCloseTo(a[1][0] - b[1][0]);
    expect(diff[1][0] * 10 ** (maxGain / 20)).toBeLessThanOrEqual(10 ** (-1 / 20));
    expect(maxGain).toBeLessThan(0);
  });
  it("gates exact and level-matched nulls and applies alignment only to codec tests", () => {
    const p = pair();
    expect(prepareComparison({ ...p, b: p.a, identical: true }).blocked).toMatch(/match/);
    p.b = p.a.map((v) => v / 2);
    expect(prepareComparison({ ...p, identical: true }).blocked).toMatch(/different audio/);
    expect(prepareComparison(p).blocked).toMatch(/match/);
    p.b = p.a.slice();
    p.b.copyWithin(6, 0);
    expect(prepareComparison(p).blocked).toMatch(/alignment/);
    expect(prepareComparison({ ...p, codecOnly: false }).blocked).toBeNull();
  });
  it("scores complete runs only and exports verifiable trials without labels", async () => {
    const p = pair();
    const audio = prepareComparison(p);
    let run = await startRun(8);
    expect(() => finishRun(run, p, audio, null)).toThrow();
    expect(finishRun(run, p, audio, "Device changed").result).toBeNull();
    for (const truth of run.sequence) run = answerTrial(run, truth);
    expect(() => answerTrial(run, "A")).toThrow();
    expect(() => finishRun(run, p, { ...audio, blocked: "null" }, null)).toThrow();
    const record = finishRun(run, p, audio, null);
    expect(record.result).toMatchObject({ k: 8, n: 8, pass: true });
    expect(JSON.stringify(record)).not.toContain("/private");
    expect(await verifyExport(record)).toBe(true);
  });
  it("recognizes local keys but ignores held keys and modifier shortcuts", () => {
    const event = { key: "A", ctrlKey: false, altKey: false, metaKey: false, repeat: false, isComposing: false };
    expect(comparisonKey(event)).toBe("a");
    for (const key of ["a", "b", "x", "f", "j", " "]) {
      expect(comparisonKey({ ...event, key, ctrlKey: true })).toBe("ignore");
      expect(comparisonKey({ ...event, key, repeat: true })).toBe("ignore");
    }
    expect(comparisonKey({ ...event, key: "v" })).toBeNull();
  });
});

function makeDeck() {
  const noop = () => {};
  let starts = 0;
  const context = {
    currentTime: 0,
    state: "running",
    createBuffer: (_channels: number, frames: number, sampleRate: number) => ({
      length: frames,
      sampleRate,
      duration: frames / sampleRate,
      getChannelData: () => new Float32Array(frames),
    }),
    createBufferSource: () => ({ connect: noop, disconnect: noop, start: () => starts++, stop: noop }),
    createGain: () => ({
      connect: noop,
      disconnect: noop,
      gain: { cancelScheduledValues: noop, setValueAtTime: noop, setTargetAtTime: noop, linearRampToValueAtTime: noop },
    }),
  };
  const deck = new ComparisonDeck(context as unknown as AudioContext, prepareComparison(pair()), -18);
  return { deck, context, starts: () => starts };
}

describe("comparison playback clock", () => {
  it("credits X on switch and pause before the next frame, clearing credit for each trial", () => {
    const { deck, context } = makeDeck();
    deck.select("x", "a", 0, true);
    context.currentTime = 0.16;
    deck.select("b", "b", 0, true);
    expect(deck.heardX).toBe(true);
    deck.resetTrial();
    expect(deck.heardX).toBe(false);
    deck.select("x", "b", 0, true);
    context.currentTime = 0.32;
    deck.pause();
    expect(deck.heardX).toBe(true);
  });

  it("caps late ticks at the end of non-looped audio", () => {
    const { deck, context } = makeDeck();
    deck.setLoop(false);
    deck.move(0.4, null);
    deck.select("x", "a", 0, true);
    context.currentTime = 1;
    deck.tick();
    expect(deck.heardX).toBe(false);
    deck.select("x", "a", 0, true);
    context.currentTime = 2;
    deck.tick();
    expect(deck.heardX).toBe(true);
  });

  it("disables looping after a wrap without restarting either source", () => {
    const { deck, context, starts } = makeDeck();
    deck.select("a", "a", 0, true);
    context.currentTime = 1.1;
    deck.setLoop(false);
    expect(starts()).toBe(2);
    context.currentTime = 1.2;
    expect(deck.position()).toBeCloseTo(0.2);
    deck.pause();
    expect(deck.position()).toBeCloseTo(0.2);
  });

  it("recognizes a frozen context clock and resets the timeout on progress", () => {
    const { deck, context } = makeDeck();
    deck.watchClock(0);
    expect(deck.stalled(1000)).toBe(false);
    context.currentTime = 1;
    expect(deck.stalled(2000)).toBe(false);
    expect(deck.stalled(4000)).toBe(true);
  });
});

import { describe, expect, it } from "vitest";
import { bufferFrames, bufferLabel, bufferMs, quantumChoices, validQuantum } from "./bufferSize";

describe("buffer size", () => {
  it("accepts what the engine validates", () => {
    expect(validQuantum(32)).toBe(true);
    expect(validQuantum(1024)).toBe(true);
    expect(validQuantum(8192)).toBe(true);
    expect(validQuantum(16)).toBe(false);
    expect(validQuantum(1000)).toBe(false);
    expect(validQuantum(16384)).toBe(false);
  });

  it("keeps a size set elsewhere in the list", () => {
    expect(quantumChoices(1024)).toEqual([128, 256, 512, 1024, 2048, 4096]);
    expect(quantumChoices(64)).toEqual([64, 128, 256, 512, 1024, 2048, 4096]);
    expect(quantumChoices(8192)).toEqual([128, 256, 512, 1024, 2048, 4096, 8192]);
  });

  it("times a buffer as the engine scales it", () => {
    expect(bufferMs(1024, 48000)).toBeCloseTo(21.33, 2);
    expect(bufferMs(1024, 96000)).toBeCloseTo(21.33, 2);
    // The nearest power of two to 21.33 ms at 44.1 kHz is 1024 frames.
    expect(bufferFrames(1024, 44100)).toBe(1024);
    expect(bufferMs(1024, 44100)).toBeCloseTo(23.22, 2);
    expect(bufferFrames(1024, 176400)).toBe(4096);
    // Capped at 8192 frames.
    expect(bufferMs(4096, 384000)).toBeCloseTo(21.33, 2);
    expect(bufferMs(1024, 0)).toBeCloseTo(21.33, 2);
  });

  it("labels a setting by its target time", () => {
    expect([128, 256, 512, 1024, 2048, 4096].map(bufferLabel)).toEqual(["2.7 ms", "5.3 ms", "11 ms", "21 ms", "43 ms", "85 ms"]);
  });
});

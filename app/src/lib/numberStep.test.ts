import { describe, expect, it } from "vitest";
import { nudge, relativeStep, snap } from "./numberStep";

it("a fixed step moves by it, Shift by a tenth, on its grid", () => {
  expect(nudge(-3, 1, false, { step: 0.5 })).toBe(-2.5);
  expect(nudge(-3, -1, true, { step: 0.5 })).toBe(-3.05);
  expect(nudge(0.1, 1, false, { step: 0.1 })).toBe(0.2);
  expect(nudge(0.2, 1, false, { step: 0.1 })).toBe(0.3);
});

it("an off-grid value lands on the grid in the nudge's direction first", () => {
  expect(nudge(3.14, 1, false, { step: 0.5 })).toBe(3.5);
  expect(nudge(3.14, -1, false, { step: 0.5 })).toBe(3);
});

it("without a step it moves by two significant digits, Shift by three", () => {
  expect(nudge(3000, 1, false)).toBe(3100);
  expect(nudge(0.47, 1, false)).toBe(0.48);
  expect(nudge(46, -1, false)).toBe(45);
  expect(nudge(46, 1, true)).toBe(46.1);
  expect(relativeStep(250, 1)).toBe(10);
});

it("a nudge down from a decade and back up returns to it", () => {
  const down = nudge(1000, -1, false);
  expect(down).toBe(990);
  expect(nudge(down, 1, false)).toBe(1000);
  expect(nudge(nudge(0.1, -1, false), 1, false)).toBe(0.1);
  // Negative values mirror it: -1000 up goes to -990.
  expect(nudge(-1000, 1, false)).toBe(-990);
});

it("zero steps by a hundredth of the range, else by 1", () => {
  expect(nudge(0, 1, false, { min: -60, max: 0 })).toBe(0);
  expect(nudge(0, -1, false, { min: -60, max: 0 })).toBe(-0.1);
  expect(nudge(0, 1, false)).toBe(1);
  expect(nudge(0, 1, true)).toBe(0.1);
});

it("stays within the range", () => {
  expect(nudge(-59.8, -1, false, { step: 0.5, min: -60, max: 0 })).toBe(-60);
  expect(nudge(0, 1, false, { step: 0.5, min: -60, max: 0 })).toBe(0);
  expect(nudge(51, -1, false, { min: 50, max: 1000 })).toBe(50);
});

it("snaps without float noise", () => {
  expect(snap(0.30000000000000004, 0.1)).toBe(0.3);
  expect(snap(1234.5, 100)).toBe(1200);
});

describe("ladder", () => {
  const ladder = [10, 20, 25, 50, 100, 250, 500, 1000];
  it("walks the listed values, from on or between them", () => {
    expect(nudge(100, 1, false, { ladder })).toBe(250);
    expect(nudge(100, -1, false, { ladder })).toBe(50);
    expect(nudge(47, 1, false, { ladder })).toBe(50);
    expect(nudge(47, -1, false, { ladder })).toBe(25);
  });
  it("stays at the ends and inside the range", () => {
    expect(nudge(1000, 1, false, { ladder })).toBe(1000);
    expect(nudge(5, -1, false, { ladder, min: 1 })).toBe(5);
    expect(nudge(500, 1, false, { ladder, max: 800 })).toBe(800);
  });
  it("Shift keeps the fine relative step", () => {
    expect(nudge(100, 1, true, { ladder })).toBe(101);
  });
});

describe("fineStep", () => {
  // The overlay offset: 0.5 dB steps, Shift 0.1 dB (its stored resolution), so every fine nudge
  // survives the 0.1 dB rounding in both directions and on both signs.
  const offset = { step: 0.5, fineStep: 0.1, min: -60, max: 60 };
  const stored = (v: number) => Math.round(v * 10) / 10;

  it("Shift moves by the fine step, the plain step is unchanged", () => {
    expect(nudge(0, 1, false, offset)).toBe(0.5);
    expect(nudge(0, -1, false, offset)).toBe(-0.5);
    expect(nudge(0, 1, true, offset)).toBe(0.1);
    expect(nudge(0, -1, true, offset)).toBe(-0.1);
    expect(nudge(-0.5, -1, true, offset)).toBe(-0.6);
    expect(nudge(-0.5, 1, true, offset)).toBe(-0.4);
  });

  it("every fine nudge changes the stored value and reverses exactly", () => {
    for (const v0 of [-60, -12.3, -0.5, -0.1, 0, 0.1, 0.5, 12.3, 59.9]) {
      for (const dir of [1, -1] as const) {
        const v1 = stored(nudge(v0, dir, true, offset));
        if ((dir > 0 && v0 >= 60) || (dir < 0 && v0 <= -60)) expect(v1).toBe(v0);
        else {
          expect(v1).not.toBe(v0);
          expect(stored(nudge(v1, dir > 0 ? -1 : 1, true, offset))).toBe(v0);
        }
      }
    }
  });

  it("without it Shift stays a tenth of the step", () => {
    expect(nudge(0, 1, true, { step: 0.5 })).toBe(0.05);
  });
});

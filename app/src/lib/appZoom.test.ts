import { describe, expect, it } from "vitest";
import { snapZoom, stepZoom, zoomKey, zoomLabel } from "./appZoom";

describe("app zoom", () => {
  it("snaps to an offered level", () => {
    expect(snapZoom(1)).toBe(1);
    expect(snapZoom(1.3)).toBe(1.25);
    expect(snapZoom(4)).toBe(1.5);
    expect(snapZoom(0.2)).toBe(0.8);
    expect(snapZoom(Number.NaN)).toBe(1);
  });

  it("steps through the levels and stops at the ends", () => {
    expect(stepZoom(1, 1)).toBe(1.1);
    expect(stepZoom(1.1, 1)).toBe(1.25);
    expect(stepZoom(1.5, 1)).toBe(1.5);
    expect(stepZoom(1, -1)).toBe(0.9);
    expect(stepZoom(0.8, -1)).toBe(0.8);
    expect(stepZoom(1.25, 0)).toBe(1);
    // An off-ladder value steps from its nearest level.
    expect(stepZoom(1.3, 1)).toBe(1.5);
  });

  it("reads Ctrl+=, Ctrl+-, Ctrl+0 on the main row and the keypad", () => {
    const k = (key: string, code?: string, more: Partial<{ altKey: boolean; ctrlKey: boolean }> = {}) =>
      zoomKey({ key, code, ctrlKey: true, altKey: false, ...more });
    expect(k("=", "Equal")).toBe(1);
    expect(k("+", "Equal")).toBe(1);
    expect(k("+", "NumpadAdd")).toBe(1);
    expect(k("-", "Minus")).toBe(-1);
    expect(k("_", "Minus")).toBe(-1);
    expect(k("-", "NumpadSubtract")).toBe(-1);
    expect(k("0", "Digit0")).toBe(0);
    expect(k("Insert", "Numpad0")).toBe(0);
    expect(k("z", "KeyZ")).toBeNull();
    expect(k("=", "Equal", { ctrlKey: false })).toBeNull();
    expect(k("=", "Equal", { altKey: true })).toBeNull();
  });

  it("labels a level in percent", () => {
    expect(zoomLabel(1.25)).toBe("125 %");
    expect(zoomLabel(0.9)).toBe("90 %");
  });
});

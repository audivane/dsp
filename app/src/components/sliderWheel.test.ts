import { describe, expect, it } from "vitest";
import { WHEEL_NOTCH_PX, WheelAccumulator, wheelDirection, wheelNotchPx } from "./sliderWheel";

// Event shapes recorded from WebKitGTK 2.50 (the app on Linux) with an X11
// wheel: one notch is 82 px with a legacy wheelDelta of 120, and Shift moves
// both to the X axis.
const GTK_DOWN = { deltaX: 0, deltaY: 82, deltaMode: 0, wheelDeltaX: 0, wheelDeltaY: -120, shiftKey: false };
const GTK_UP = { deltaX: 0, deltaY: -82, deltaMode: 0, wheelDeltaX: 0, wheelDeltaY: 120, shiftKey: false };
const GTK_SHIFT_DOWN = { deltaX: 82, deltaY: 0, deltaMode: 0, wheelDeltaX: -120, wheelDeltaY: 0, shiftKey: true };
const GTK_SHIFT_UP = { deltaX: -82, deltaY: 0, deltaMode: 0, wheelDeltaX: 120, wheelDeltaY: 0, shiftKey: true };

describe("wheelNotchPx", () => {
  it("reads one WebKitGTK notch as one notch", () => {
    expect(wheelNotchPx(GTK_DOWN)).toBe(WHEEL_NOTCH_PX);
    expect(wheelNotchPx(GTK_UP)).toBe(-WHEEL_NOTCH_PX);
  });

  it("reads Shift+wheel turned sideways by the webview as the vertical wheel", () => {
    expect(wheelNotchPx(GTK_SHIFT_DOWN)).toBe(WHEEL_NOTCH_PX);
    expect(wheelNotchPx(GTK_SHIFT_UP)).toBe(-WHEEL_NOTCH_PX);
    expect(wheelDirection(wheelNotchPx(GTK_SHIFT_UP))).toBe(1);
    expect(wheelDirection(wheelNotchPx(GTK_SHIFT_DOWN))).toBe(-1);
    // Chromium (WebView2) shape: 100 px per notch, sideways with Shift.
    expect(wheelNotchPx({ deltaX: -100, deltaY: 0, wheelDeltaX: 120, shiftKey: true })).toBe(-100);
  });

  it("reads Shift+wheel left vertical as is", () => {
    expect(wheelNotchPx({ deltaX: 0, deltaY: -100, shiftKey: true })).toBe(-100);
  });

  it("ignores a sideways gesture without Shift", () => {
    expect(wheelNotchPx({ deltaX: 40, deltaY: 3, shiftKey: false })).toBe(0);
    expect(wheelNotchPx({ ...GTK_SHIFT_DOWN, shiftKey: false })).toBe(0);
  });

  it("goes by the pixels when the legacy delta is not whole notches", () => {
    expect(wheelNotchPx({ deltaX: 0, deltaY: 12.5, wheelDeltaY: -15, shiftKey: false })).toBe(12.5);
    // Lines (Firefox) and exact 120-px notches still normalise.
    expect(wheelNotchPx({ deltaX: 0, deltaY: 3, deltaMode: 1, shiftKey: false })).toBe(100);
    expect(wheelNotchPx({ deltaX: 0, deltaY: 240, shiftKey: false })).toBe(200);
  });

  it("treats non-finite deltas as none", () => {
    expect(wheelNotchPx({ deltaX: Number.NaN, deltaY: 0, shiftKey: true })).toBe(0);
    expect(wheelNotchPx({ deltaX: 0, deltaY: Number.POSITIVE_INFINITY, shiftKey: false })).toBe(0);
  });

  it("gives one step per WebKitGTK notch, plain or shifted", () => {
    for (const ev of [GTK_DOWN, GTK_SHIFT_DOWN]) {
      const acc = new WheelAccumulator();
      let total = 0;
      for (let i = 0; i < 5; i++) total += acc.pushPx(wheelNotchPx(ev), i * 10).steps;
      expect(total).toBe(-5);
    }
    const acc = new WheelAccumulator();
    expect(acc.pushPx(wheelNotchPx(GTK_SHIFT_UP), 0).steps).toBe(1);
  });

  it("adds fractional shifted touchpad deltas up to one notch", () => {
    const acc = new WheelAccumulator();
    let steps = 0;
    for (let i = 0; i < 4; i++) steps += acc.pushPx(wheelNotchPx({ deltaX: WHEEL_NOTCH_PX / 4, deltaY: 0, shiftKey: true }), i).steps;
    expect(steps).toBe(-1);
  });
});

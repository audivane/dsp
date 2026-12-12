import { describe, expect, it } from "vitest";
import type { WindowsDriverState, WindowsInput } from "../../api/types";
import { windowsDriverMissing, windowsDriverNote, windowsInputsNote } from "./windowsDriver";

const status = (driver?: WindowsDriverState, inputs: WindowsInput[] = []) => ({
  windows_endpoints: driver ? { attached: false, last_error: null, driver, player_outputs: true, inputs } : undefined,
});

describe("windows driver state", () => {
  it("hides driver features only for the limited version", () => {
    expect(windowsDriverMissing(status({ state: "not_installed" }))).toBe(true);
    expect(windowsDriverMissing(status({ state: "not_loaded", reason: "x" }))).toBe(false);
    expect(windowsDriverMissing(status({ state: "installed" }))).toBe(false);
    expect(windowsDriverMissing(status())).toBe(false);
    expect(windowsDriverMissing(null)).toBe(false);
  });

  it("explains a driver that is missing, not running or pending", () => {
    expect(windowsDriverNote(status({ state: "installed" }))).toBeNull();
    expect(windowsDriverNote(status())).toBeNull();
    expect(windowsDriverNote(status({ state: "not_installed" }))).toMatch(/Test Mode/);
    expect(windowsDriverNote(status({ state: "not_loaded", reason: "Windows Test Mode is off." }))).toContain("Windows Test Mode is off.");
    expect(windowsDriverNote(status({ state: "pending" }))).toMatch(/Restart Windows/);
  });

  it("has no em dashes", () => {
    for (const s of [status({ state: "not_installed" }), status({ state: "pending" }), status({ state: "not_loaded", reason: "r" })]) {
      expect(windowsDriverNote(s)).not.toContain("—");
    }
  });

  it("names the input that plays and the muted ones", () => {
    const installed = { state: "installed" } as const;
    expect(windowsInputsNote(status(installed))).toBeNull();
    const alone: WindowsInput[] = [{ sink: "dsp", source: "windows", heard: true }];
    expect(windowsInputsNote(status(installed, alone))).toBeNull();
    const note = windowsInputsNote(
      status(installed, [
        { sink: "dsp", source: "windows", heard: true },
        { sink: "dsp", source: "player", heard: false },
        { sink: "direct", source: "player", heard: false },
      ]),
    );
    expect(note?.text).toBe("Playing from DSP (Audivane). Audivane DSP and Audivane Direct are muted until it stops.");
    expect(note?.muted.map((m) => m.name)).toEqual(["Audivane DSP", "Audivane Direct"]);
    expect(note?.text).not.toContain("—");
    const one = windowsInputsNote(
      status(installed, [
        { sink: "direct", source: "windows", heard: false },
        { sink: "direct", source: "player", heard: true },
      ]),
    );
    expect(one?.text).toBe("Playing from Audivane Direct. Direct (Audivane) is muted until it stops.");
    expect(one?.muted).toEqual([{ sink: "direct", source: "windows", name: "Direct (Audivane)" }]);
  });
});

import { describe, expect, it, vi } from "vitest";
import type { HarmonicsClipProbe, HarmonicsConfig } from "../../api/generated";
import { MOCK_HARMONICS_SYSTEMS } from "../../api/mock/mockHarmonics";
import { calibrateGain, calibrationState, withPostGain } from "./gainStaging";
import { configFromPath, pathFromConfig, playingInputGainDb, type Amplifier } from "./harmonicsDevices";

const rate = 48000;
const stock = MOCK_HARMONICS_SYSTEMS.find(s => s.id === "tube_preamps_class_a")!.config;
const drive = (config: HarmonicsConfig) => playingInputGainDb(pathFromConfig(config)!.devices.at(-1) as Amplifier);
const reply = (clip?: number, extra?: Partial<HarmonicsClipProbe>) => ({
  rate_hz: rate,
  amp_clip_db: clip,
  clip_probe: { status: clip == null ? "no_crossing" as const : "crossing" as const, rate_hz: rate, channels: 2, ...extra },
});

describe("power amp calibration", () => {
  it("solves a fractional target on the loaded path and preserves quiet gain in one result", async () => {
    const base: HarmonicsConfig = { ...stock, post_gain_db: -1, amp_protection: "limiter", enabled: false };
    const result = await calibrateGain(base, -2.75, base, rate, async c => {
      expect(c.enabled).toBe(true);
      expect(c.amp_protection).toBe("off");
      const change = drive(c) - drive(base);
      return reply(-change, { quiet_gain_db: change * 0.8 + c.post_gain_db! });
    });
    expect(drive(result) - drive(base)).toBeCloseTo(2.75);
    expect(result.post_gain_db).toBe(-3.2);
    expect(result.amp_protection).toBe("limiter");
    expect(result.enabled).toBe(false);
    expect(result.devices.slice(0, -2)).toEqual(base.devices.slice(0, -2));
    expect(base.post_gain_db).toBe(-1);
  });

  it("changes only the active gain and compensation on an imported graph with its own order and jack IDs", async () => {
    const base = structuredClone(stock);
    const powerId = pathFromConfig(base)!.devices.at(-1)!.id;
    base.devices.reverse();
    base.edges.reverse();
    for (const d of base.devices) {
      if (d.kind === "amplifier") d.import_revision = "revision";
      for (const jack of d.inputs) jack.id = "feed";
      for (const jack of d.outputs) jack.id = "send";
      if (d.kind === "load") d.sections[0].input = "feed";
    }
    for (const edge of base.edges) {
      edge.from.jack = "send";
      edge.to.jack = "feed";
    }
    const result = await calibrateGain(base, -3, base, rate, async trial => {
      expect(trial.edges).toEqual(base.edges);
      expect(trial.devices.map(d => d.id)).toEqual(base.devices.map(d => d.id));
      const change = drive(trial) - drive(base);
      return reply(-change, { quiet_gain_db: change });
    });
    const expected = structuredClone(base);
    const amp = expected.devices.find(d => d.id === powerId)!;
    if (amp.kind !== "amplifier") throw new Error("Expected the stock power amp");
    amp.input_gain_db = Math.round((drive(base) + 3) * 100) / 100;
    expect(result).toEqual({ ...expected, post_gain_db: -3 });
  });

  it("matches the previous preamp even when the new clip point is already right", async () => {
    const path = pathFromConfig(stock)!;
    const [pre, ...rest] = path.devices as Amplifier[];
    const replacement = configFromPath({ ...path, devices: [{ ...pre, preset: "new-preamp" }, ...rest] }, stock);
    const result = await calibrateGain(replacement, 0, stock, rate, async c =>
      reply(0.08, { quiet_gain_db: c.devices === stock.devices ? -1 : 1 }));
    expect(result.post_gain_db).toBe(-2);
  });

  it("refuses to match across a new import, system or load reference", async () => {
    const path = pathFromConfig(stock)!;
    const [pre, ...rest] = path.devices as Amplifier[];
    const replacement = configFromPath({ ...path, devices: [{ ...pre, import_revision: "next" }, ...rest] }, stock);
    const newLoad = configFromPath({ ...path, termination: { kind: "speaker", load: { kind: "resistor", ohm: 4 } } }, stock);
    const measure = vi.fn(async () => reply(0, { quiet_gain_db: 0 }));
    for (const next of [replacement, newLoad, { ...stock, system: "another-system" }]) {
      await expect(calibrateGain(next, 0, stock, rate, measure)).rejects.toThrow(/reference changed/);
    }
    expect(measure).not.toHaveBeenCalled();
    expect(await calibrateGain(replacement, 0, undefined, rate, measure)).toBe(replacement);
  });

  it("only confirms an acknowledged fit in the original context", () => {
    const config = withPostGain(stock, -2);
    const receipt = { config, context: "48k-current-load" };
    expect(calibrationState(receipt, receipt.context, stock, config, false)).toBe("pending");
    expect(calibrationState(receipt, receipt.context, config, undefined, false)).toBe("confirmed");
    expect(calibrationState(receipt, receipt.context, config, null, false)).toBe("discard");
    expect(calibrationState(receipt, receipt.context, config, undefined, true)).toBe("discard");
    expect(calibrationState(receipt, receipt.context, stock, undefined, false)).toBe("discard");
    expect(calibrationState(receipt, "new-load", config, undefined, false)).toBe("discard");
    expect(calibrationState(receipt, "96k", config, undefined, false)).toBe("discard");
  });

  it("starts a bounded search only for a completed sweep above the knob", async () => {
    const found = await calibrateGain(stock, 1.5, undefined, rate, async c => {
      const clip = 10 - (drive(c) - drive(stock));
      return reply(clip > 4 ? undefined : clip);
    });
    expect(drive(found) - drive(stock)).toBeCloseTo(8.5);
    const absent = vi.fn(async () => reply());
    await expect(calibrateGain(stock, 0, undefined, rate, absent)).rejects.toThrow(/out of reach/);
    expect(absent.mock.calls.length).toBeLessThanOrEqual(10);
  });

  it.each([
    { ...reply(-3), stale: true }, reply(0, { channels: 1 }), reply(0, { rate_hz: 44100 }),
    reply(undefined, { status: "unavailable" }), reply(undefined, { status: "crossing" }),
    reply(-3, { upstream_compression_db: 0.5 }), reply(undefined, { upstream_device: "first_preamp" }),
    reply(NaN), { rate_hz: rate, amp_clip_db: 0 },
  ])("stops on invalid or upstream-limited measurements %#", async r => {
    const read = vi.fn(async () => r);
    await expect(calibrateGain(stock, -3, undefined, rate, read)).rejects.toThrow();
    expect(read).toHaveBeenCalledTimes(1);
  });

  it("refuses a flat response and a gain change that would join mismatched solver rates", async () => {
    const flat = vi.fn(async () => reply(1));
    await expect(calibrateGain(stock, -3, undefined, rate, flat)).rejects.toThrow(/out of reach/);
    expect(flat).toHaveBeenCalledTimes(2);
    const path = pathFromConfig(stock)!;
    const [a, b, power] = path.devices as Amplifier[];
    const mismatch = configFromPath({ ...path, devices: [a, b, {
      ...power, incomingOhm: undefined, trim_db: 0, input_gain_db: 3, circuit: { ...power.circuit!, solver_rate: "high" },
    }] }, stock);
    const read = vi.fn(async () => reply(-3));
    await expect(calibrateGain(mismatch, 0, undefined, rate, read)).rejects.toThrow(/same solver rate/);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it("never silently clamps compensation or guesses a quiet reference", async () => {
    expect(withPostGain(withPostGain(stock, -6), 0)).not.toHaveProperty("post_gain_db");
    await expect(calibrateGain(stock, -3, stock, rate, async () => reply(-3))).rejects.toThrow(/quiet reference/);
    const base = withPostGain(stock, -23);
    await expect(calibrateGain(base, -3, base, rate, async c => {
      const change = drive(c) - drive(base);
      return reply(-change, { quiet_gain_db: change - 23 });
    })).rejects.toThrow(/24 dB/);
  });
});

import { describe, expect, it } from "vitest";
import type { ImpedanceCurve, LoadRef, OutputStage } from "../../api/types";
import {
  LOAD_PRESETS,
  circuitAt,
  circuitResponse,
  coreCornersHz,
  dampingFactor,
  outputStagePreset,
  stageFromPreset,
  stageLoad,
} from "./outputStage";

const flat = (ohm: number): ImpedanceCurve => ({ name: "flat", points: [{ hz: 1, ohm }, { hz: 1000, ohm }, { hz: 200000, ohm }] });
const at = (freqs: number[], db: number[], f: number) => db[freqs.findIndex((x) => Math.abs(x - f) < 1e-9)];

describe("a stage's default load", () => {
  const archetype = (id: string): LoadRef => ({ kind: "archetype", id });
  it("uses the headphone preset's default load", () => {
    expect(stageLoad(stageFromPreset(outputStagePreset("otl_headphone")!))).toEqual(archetype("headphone_dynamic_300"));
  });
});

describe("circuit", () => {
  it("puts the quoted corners where they are, into a resistive nominal load", () => {
    const freqs = [15, 1000, 50000];
    const low = circuitResponse({ enabled: true, source_ohm: 3, nominal_ohm: 8, low_hz: 15 }, flat(8), freqs);
    expect(at(freqs, low.db, 15)).toBeCloseTo(-3.01, 1);
    expect(low.referenceDb).toBeCloseTo(20 * Math.log10(8 / 11), 2);
    const high = circuitResponse({ enabled: true, source_ohm: 0, nominal_ohm: 4, high: { hz: 50000, q: Math.SQRT1_2 } }, flat(4), freqs);
    expect(at(freqs, high.db, 50000)).toBeCloseTo(-3.01, 1);
    expect(at(freqs, high.db, 1000)).toBeCloseTo(0, 2);
    // Global feedback keeps the closed-loop bass corner at low_hz and puts
    // the core's corner at the network's with the closed-loop source.
    const fb: OutputStage = { enabled: true, source_ohm: 0.8, nominal_ohm: 8, low_hz: 6, feedback: { db: 14, open_loop_low_hz: 6 } };
    const mag = (f: number) => Math.hypot(...circuitAt(fb, [8, 0], f).h);
    expect(20 * Math.log10(mag(6) / mag(1000))).toBeCloseTo(-3.0103, 2);
    expect(coreCornersHz(fb)![0]).toBeCloseTo(1.6337794445284797, 9);
  });
  it("follows the load's impedance with a high output impedance", () => {
    const load = LOAD_PRESETS.find((l) => l.id === "ported_2way_8")!.curve;
    const freqs = [20, 50, 1000, 3000];
    const r = circuitResponse(stageFromPreset(outputStagePreset("se_pentode")!), load, freqs);
    const spread = Math.max(...r.db) - Math.min(...r.db);
    expect(spread).toBeGreaterThan(1);
    const ss = circuitResponse(stageFromPreset(outputStagePreset("solid_state")!), load, freqs);
    expect(Math.max(...ss.db.map(Math.abs))).toBeLessThan(0.1);
    expect(dampingFactor(stageFromPreset(outputStagePreset("set_triode")!))).toBeCloseTo(8 / 3, 1);
    expect(dampingFactor({ enabled: true, source_ohm: 0, nominal_ohm: 8 })).toBeNull();
  });
});

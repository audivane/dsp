import { describe, expect, it } from "vitest";
import type { ChebyshevLayer, FluxLayer } from "../../api/types";
import { MOCK_HARMONICS_PRESETS } from "../../api/mock/mockHarmonics";
import { biasPoint, chebApplied, chebPoly, chebReference, fluxDrive, fluxH3Db, project, sagTrace } from "./harmonicsCurves";

const preset = <T>(id: string) => MOCK_HARMONICS_PRESETS.find((p) => p.id === id)!.layer as unknown as T;

describe("harmonicsCurves", () => {

  it("reads the drive as the engine does: the curve's harmonics at that level", () => {
    const l = { ...preset<ChebyshevLayer>("se_triode_high_mu"), drive_db: -12, amount: 1 };
    const a = chebApplied(l);
    const d = Math.pow(10, -12 / 20);
    const h = project((x) => chebPoly(chebReference(l), d * x));
    expect(a[0]).toBeCloseTo(h[2] / h[1], 9);
    // H2 falls about 1 dB per dB of drive.
    expect(20 * Math.log10(Math.abs(a[0]))).toBeCloseTo(l.levels_db[0]! - 12, 0);
  });

  it("moves a fixed bias with the rail, within the certified reach", () => {
    const base = { ...preset<ChebyshevLayer>("pp_triode"), drive_db: 0, amount: 1, tilt: undefined };
    const l: ChebyshevLayer = { ...base, sag: { depth_db: 3, attack_ms: 20, release_ms: 200 }, bias: { depth: -0.1, attack_ms: 300, release_ms: 2000, kind: "fixed" } };
    const tr = sagTrace(l);
    const z = Math.pow(10, 3 / 20);
    // The engine's mapping: the depth at the full sag, 0 at rest.
    expect(biasPoint(true, -0.1, 0, 1 / z, z, -0.1)).toBeCloseTo(-0.1 / z, 12);
    expect(biasPoint(true, -0.1, 0, 1, z, -0.1)).toBe(-0 * 0.1);
    const loud = Math.min(...tr.bias);
    expect(loud).toBeLessThan(-0.01);
    // Cut at the reach.
    const cut = sagTrace(l, -0.005);
    expect(Math.min(...cut.bias)).toBeCloseTo(-0.005, 9);
  });

  it("keeps a push-pull pair's shifted output odd", () => {
    const base = { ...preset<ChebyshevLayer>("pp_triode"), drive_db: 0, amount: 1, tilt: undefined };
    const se: ChebyshevLayer = { ...base, sag: undefined, bias: { depth: -0.2, attack_ms: 300, release_ms: 2000 } };
    const pp: ChebyshevLayer = { ...se, bias: { ...se.bias!, topology: "push_pull" } };
    const a = sagTrace(se);
    const b = sagTrace(pp);
    const last = a.h2.length - 1;
    // Single-ended: the shift adds H2; the pair keeps the curve's own H2.
    expect(a.h2[last]).toBeGreaterThan(a.h2Rest[last] + 3);
    expect(b.h2[last]).toBeCloseTo(b.h2Rest[last], 3);
  });

  it("calibrates a flux layer's drive to its H3 target", () => {
    const l = preset<FluxLayer>("output_transformer");
    const g = fluxDrive(l);
    expect(fluxH3Db(l, g, l.calibration_hz, 1)).toBeCloseTo(l.target_h3_db, 1);
    // Lower in level and above the corner, H3 falls.
    expect(fluxH3Db(l, g, l.calibration_hz, 0.125)).toBeLessThan(l.target_h3_db - 30);
    expect(fluxH3Db(l, g, 5000, 1)).toBeLessThan(l.target_h3_db - 20);
  });

});

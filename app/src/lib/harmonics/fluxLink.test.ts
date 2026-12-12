import { describe, expect, it } from "vitest";
import type { FluxLayer, OutputStage } from "../../api/types";
import type { LayerSettings } from "./harmonicsDevices";
import { FLUX_FULL_POWER_H3_DB, resolveFlux, resolveFluxLinks } from "./fluxLink";

const layer = (ratio: number | null): FluxLayer => ({
  enabled: true,
  corner_hz: 100,
  max_boost_db: 24,
  target_h3_db: -50,
  calibration_hz: 40,
  ...(ratio === null ? {} : { follow_output: { enabled: true, power_ratio: ratio } }),
});
const stage = (low: number | null): OutputStage => ({ enabled: true, source_ohm: 2, nominal_ohm: 8, ...(low === null ? {} : { low_hz: low }) });

describe("flux link (mirror of audivane_protocol::flux_link)", () => {

  it("resolves a transformer core against the stage's core corners, as the engine does", () => {
    // pp_amp's linked core behind pp_feedback (the protocol crate's resolution).
    const core: FluxLayer = { ...layer(4.5), transformer: { material: "grain_oriented_steel" }, follow_output: { enabled: true, power_ratio: 4.5, headroom_db: 4 } };
    const fb: OutputStage = { enabled: true, source_ohm: 0.8, nominal_ohm: 8, low_hz: 6, feedback: { db: 14, open_loop_low_hz: 6 } };
    const r = resolveFlux(core, fb);
    expect(r.corner_hz).toBeCloseTo(1.6337794445284797, 9);
    expect(r.target_h3_db).toBeCloseTo(-51.299156454434794, 9);
    expect(r.calibration_hz).toBe(27);
    expect(r.calibration_level_db).toBe(4);
    expect(r.calibration_thd).toBe(true);
    // Without feedback the core turns at the bass corner, 1 % THD at full power.
    const plain = resolveFlux(core, stage(6));
    expect(plain.corner_hz).toBe(6);
    expect(plain.target_h3_db).toBeCloseTo(FLUX_FULL_POWER_H3_DB, 12);
    // A config resolves only its following layers, and only when one follows.
    const c: LayerSettings = { layers: [{ kind: "flux", ...layer(null) }], dc_block: true, output_stage: stage(10) };
    expect(resolveFluxLinks(c)).toBe(c);
    const linked = { ...c, layers: [...c.layers, { kind: "flux" as const, ...layer(3) }] };
    const resolved = resolveFluxLinks(linked);
    expect(resolved.layers[0]).toEqual(c.layers[0]);
    expect(resolved.layers[1].kind === "flux" && resolved.layers[1].calibration_hz).toBeCloseTo(30, 12);
  });
});

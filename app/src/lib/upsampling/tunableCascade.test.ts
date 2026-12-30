import { describe, expect, it } from "vitest";
import type { TunableReport, TunableStage, UpsamplerResponse } from "../../api/types";
import {
  cascadeReadout,
  fixedRows,
  kaiserRows,
  moveRow,
  plainRefusal,
  previewMatches,
  previewRequest,
  refusalsByRow,
  resizeRows,
  setRowType,
  stageCountFor,
  startingDesign,
  type TunableDesign,
} from "./tunableCascade";

const ell: TunableStage = { type: "elliptic", order: 12, passband_end: 0.6, ripple_db: 0.02, stop_db: 110 };

describe("rows", () => {
  it("one row per doubling, power-of-two ratios only", () => {
    expect(stageCountFor({ up: 2, down: 1 })).toBe(1);
    expect(stageCountFor({ up: 64, down: 1 })).toBe(6);
    expect(stageCountFor({ up: 6, down: 1 })).toBeNull();
    expect(stageCountFor({ up: 128, down: 1 })).toBeNull();
    expect(stageCountFor({ up: 160, down: 147 })).toBeNull();
  });

  it("starts from Kaiser rows, or a cascade preset expanded with its name", () => {
    const k = startingDesign({ kind: "interpolator", method: "cosine" }, 3);
    expect(k.stages.map((s) => s.type)).toEqual(["kaiser", "kaiser", "kaiser"]);
    expect(k.stages[0]).toMatchObject({ passband_end: 0.9, stop_db: 120, phase: "linear" });
    expect(k.stages[1]).toMatchObject({ passband_end: 0.5 });
    const c = startingDesign({ kind: "cascade", stage: "elliptic" }, 2);
    expect(c).toEqual({ based_on: "cascade_elliptic", kind: "tunable_cascade", stages: fixedRows("elliptic", 2) });
  });

  it("drops rows at the output end and restores them first when the ratio grows back", () => {
    const rows = [kaiserRows(1)[0], ell, { type: "fixed", stage: "fir" } as const];
    const down = resizeRows(rows, 1);
    expect(down.rows).toEqual([rows[0]]);
    expect(down.note).toBe("×2 takes 1 stage: stages 2 and 3 dropped from the output end.");
    const up = resizeRows(down.rows, 3, down.spare);
    expect(up.rows).toEqual(rows);
    expect(up.note).toBe("×8 takes 3 stages: stages 2 and 3 restored as you had them at the output end.");
    const fresh = resizeRows(rows, 4);
    expect(fresh.rows).toHaveLength(4);
    expect(fresh.rows[3]).toEqual({ type: "fixed", stage: "fir" });
    expect(resizeRows([rows[0]], 2).rows[1]).toMatchObject({ type: "kaiser", passband_end: 0.5 });
    expect(fresh.note).toContain("stage 4 added at the output end");
    expect(resizeRows(rows, 3).note).toBeNull();
  });

  it("keeps the band and depth across a type change, and moves rows", () => {
    const rows = [ell, kaiserRows(2)[1]];
    const k = setRowType(rows, 0, "kaiser");
    expect(k[0]).toEqual({ type: "kaiser", phase: "linear", passband_end: 0.6, stop_db: 110 });
    expect(setRowType(k, 0, "elliptic")[0]).toMatchObject({ type: "elliptic", passband_end: 0.6, stop_db: 110 });
    expect(setRowType(rows, 1, "fixed")[1]).toEqual({ type: "fixed", stage: "fir" });
    expect(moveRow(rows, 0, 1)).toEqual([rows[1], rows[0]]);
    expect(moveRow(rows, 1, 5)).toEqual(rows);
  });
});

describe("refusals in plain words", () => {
  const rows = [kaiserRows(1)[0], ell];
  it("names the row and field of a bound", () => {
    const r = plainRefusal({ path: "design.stages[1].order", message: "must be between 2 and 32 (got 40)" }, rows);
    expect(r).toMatchObject({ index: 1, field: "order", text: "Stage 2 order must be 2 to 32.", detail: "Got 40." });
    expect(plainRefusal({ path: "design.stages[0].passband_end_hz", message: "must be between 1000 and 750000 (got 5)" }).text).toBe("Stage 1 passband end in Hz must be 1,000 to 750,000 Hz.");
  });

  it("shortens the engine's stage messages, the numbers going to the detail", () => {
    const order = plainRefusal({ path: "design.stages[1].order", message: "Stage 2 needs a higher order or a lower passband end: at order 3 its 120 dB stopband starts at 1.412 of its input Nyquist, past the Nyquist" }, rows);
    expect(order.text).toBe("Stage 2 needs a higher order or a lower passband end.");
    expect(order.detail).toBe("At order 3 its 120 dB stopband starts at 1.412 of its input Nyquist, past the Nyquist.");
    const taps = plainRefusal({ path: "design.stages[0].passband_end", message: "Stage 1 exceeds 1023 taps (1601 needed for 120 dB from 0.98 of its input Nyquist). Widen the transition or lower the depth." });
    expect(taps).toMatchObject({ index: 0, field: "passband_end", text: "Stage 1 exceeds 1,023 taps. Widen the transition or lower the depth." });
  });

  it("says IIR phase is fixed", () => {
    expect(plainRefusal({ path: "design.stages[1].phase", message: "unknown field `phase`" }, rows).text).toMatch(/^IIR phase is fixed/);
  });

  it("puts the list's own refusals first and the rows' under their row", () => {
    const { list, rows: byRow } = refusalsByRow(
      [
        { path: "design.stages", message: "x8 takes 3 x2 stages, one per doubling; the list has 2" },
        { path: "design", message: "a tunable cascade other than a cascade preset's rows has no runtime yet" },
        { path: "design.stages[1].stop_db", message: "the cascade's images reach -96.20 dB at 24100 Hz, short of the 110 dB its stages ask for: stage 2 covers that band" },
        { path: "design.stages[1].stop_db", message: "the cascade's images reach -96.20 dB at 24100 Hz, short of the 110 dB its stages ask for: stage 2 covers that band" },
      ],
      rows,
    );
    expect(list.map((r) => r.text)).toEqual(["×8 takes 3 ×2 stages, one per doubling; the list has 2.", expect.stringMatching(/^This list has no runtime yet/)]);
    expect(byRow.get(1)).toHaveLength(1);
    expect(byRow.get(1)![0].text).toBe("Stage 2 limits the combined image depth.");
  });
});

function response(over: Partial<UpsamplerResponse>): UpsamplerResponse {
  return {
    source_rate: 44100,
    output_rate: 176400,
    ratio: 4,
    rate_ratio: { up: 4, down: 1 },
    taps: 0,
    phase: "linear",
    filter_window: "kaiser",
    effective_cutoff: 1,
    effective_kaiser_beta: 0,
    sample_leak_db: -40,
    freqs_hz: [],
    magnitude_db: [],
    impulse: [1],
    impulse_peak: 0,
    passband_ripple_db: 0,
    minus_0_1_db_hz: 0,
    minus_3_db_hz: 0,
    stopband_start_hz: 0,
    stopband_atten_db: 0,
    latency_samples: 1764,
    crossings: [],
    device_landings: [],
    ...over,
  };
}

describe("previews", () => {
  const d: TunableDesign = { kind: "tunable_cascade", stages: [kaiserRows(1)[0], ell] };

  it("asks the engine for a stage of the whole list", () => {
    expect(previewRequest(d, 44100, null)).toEqual({ design: d, rate: 44100, stage: null });
    expect(previewRequest(d, 44100, 1)).toEqual({ design: d, rate: 44100, stage: 1 });
    expect(previewRequest(d, 44100, 5).stage).toBeNull();
  });

  it("treats a reply for an older draft, another rate or another stage as stale", () => {
    const req = previewRequest(d, 44100, null);
    expect(previewMatches(response({ design: d }), req)).toBe(true);
    const older: TunableDesign = { ...d, stages: [d.stages[0], { ...ell, order: 10 }] };
    expect(previewMatches(response({ design: older }), req)).toBe(false);
    expect(previewMatches(response({ design: d, source_rate: 48000 }), req)).toBe(false);
    expect(previewMatches(null, req)).toBe(false);
    const stage = previewRequest(d, 44100, 1);
    expect(previewMatches(response({ design: d }), stage)).toBe(false);
    const alone = { design: d, source_rate: 88200, output_rate: 176400, ratio: 2, rate_ratio: { up: 2, down: 1 } };
    expect(previewMatches(response({ ...alone, stage: 1 }), stage)).toBe(true);
    // Another stage, or the whole list, is not this stage alone.
    expect(previewMatches(response({ ...alone, stage: 0 }), stage)).toBe(false);
    expect(previewMatches(response({ ...alone, source_rate: 44100, stage: 1 }), stage)).toBe(false);
    expect(previewMatches(response({ ...alone, stage: 1 }), req)).toBe(false);
  });

  it("matches a list of one fixed recipe that comes back as its preset", () => {
    const fixed: TunableDesign = { kind: "tunable_cascade", stages: fixedRows("fir", 2) };
    expect(previewMatches(response({ design: { kind: "cascade", stage: "fir" } }), previewRequest(fixed, 44100, null))).toBe(true);
    expect(previewMatches(response({ design: { kind: "cascade", stage: "elliptic" } }), previewRequest(fixed, 44100, null))).toBe(false);
  });
});

describe("readouts", () => {
  const report: TunableReport = {
    requested_db: 110,
    requested_stage: 1,
    image_db: 50,
    image_hz: 22050,
    image_stage: 0,
    pass_hz: 17640,
    pass_dev_db: 0.03,
    pass_stage: 0,
    bounded_peak_db: 1.7,
    delay_frames: 1764,
    span_frames: 9000,
    image_warning: "the images reach -50.0 dB at 22050 Hz, above -60 dB: stage 1's fixed filter is shallow there",
    notes: [],
    stages: [],
  };

  it("reads the engine's report: depth asked and reached, limiting stage, passband, peak, warning, delay", () => {
    const t = cascadeReadout(response({ latency_samples: 1764, plan: { grid_up: 4, grid_down: 1, grid_taps: 0, grid_taps_exact: true, workspace_bytes: 0, resident_bytes: 0, tunable: report } }));
    expect(t).not.toBeNull();
    expect(t!.requested).toEqual({ db: 110, stage: 1 });
    expect(t!.image).toEqual({ db: 50, hz: 22050, stage: 0 });
    expect(t!.pass).toEqual({ db: 0.03, edgeHz: 17640, stage: 0 });
    expect(t!.boundedPeakDb).toBe(1.7);
    expect(t!.delayMs).toBeCloseTo(10);
    expect(t!.short).toBe(true);
    expect(t!.imageWarning).toBe("The images reach -50.0 dB at 22050 Hz, above -60 dB: stage 1's fixed filter is shallow there.");
  });

  it("has nothing to read without the engine's report", () => {
    expect(cascadeReadout(response({}))).toBeNull();
  });
});

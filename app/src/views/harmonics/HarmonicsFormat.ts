/** Readout numbers as the harmonics page shows them. */

import type { HarmonicsAlias, HarmonicsReadout, HarmonicsReadoutPoint } from "../../api/types";
import { fmtDb, fmtFreq, fmtRate } from "../../lib/format";
import { fmtPctValue, type HarmUnit } from "../../lib/harmonics/harmonicsPlot";

// JSON represents a nonfinite native measurement as null.
export const fmtGm = (value: number | null | undefined) =>
  value != null && Number.isFinite(value) ? value.toFixed(3) : "unavailable";

/** 40 → "40 Hz", 1000 → "1 kHz". */
export const fmtHz = (f: number) => (f >= 1000 ? `${fmtFreq(f).slice(0, -1)} kHz` : `${fmtFreq(f)} Hz`);
export const fmtLevel = (db: number, unit: HarmUnit = "db") => (db <= -199 ? "none" : unit === "pct" ? fmtPctValue(db) : `${fmtDb(db, 1)} dB`);
export const fmtAlias = (a: HarmonicsAlias, unit: HarmUnit) => `H${a.order} → ${fmtHz(a.freq_hz)} ${fmtLevel(a.level_db, unit)}`;
/** The aliasing fact's tooltip: what was measured, and where the loudest alias lands. */
export const aliasingTitle = (r: HarmonicsReadout) =>
  `Measured: a 0 dBFS ${fmtHz(r.aliasing.tone_hz)} sine through the whole stage at ${fmtRate(r.rate_hz)}; every partial it folds back into 20 Hz–20 kHz, summed, relative to the fundamental.` +
  (r.aliasing.worst_db > -199 ? ` Loudest: ${fmtDb(r.aliasing.worst_db, 1)} dBc at ${fmtHz(r.aliasing.worst_hz)}.` : "") +
  " Warned above −60 dBc (below that it is far under audibility on music).";
/** Each point's folded orders at one level of the readout against frequency, one line per tone. */
export const aliasedLines = (sweep: readonly HarmonicsReadoutPoint[] | undefined, levelDbfs: number, unit: HarmUnit) =>
  (sweep ?? [])
    .filter((p) => p.input_dbfs === levelDbfs && p.aliased?.length)
    .map((p) => `${fmtHz(p.freq_hz)}: ${p.aliased!.map((a) => fmtAlias(a, unit)).join(", ")}`)
    .join("\n");
/** ", loudest H5 of 20 kHz → 4 kHz at −58 dB" for the freq-plot note (empty when none). */
export const loudestText = (sweep: readonly HarmonicsReadoutPoint[] | undefined, levelDbfs: number, unit: HarmUnit) => {
  let top: { p: HarmonicsReadoutPoint; a: HarmonicsAlias } | undefined;
  for (const p of sweep ?? []) if (p.input_dbfs === levelDbfs) for (const a of p.aliased ?? []) if (!top || a.level_db > top.a.level_db) top = { p, a };
  return top ? `; loudest H${top.a.order} of ${fmtHz(top.p.freq_hz)} → ${fmtHz(top.a.freq_hz)} at ${fmtLevel(top.a.level_db, unit)}` : "";
};
/**
 * The sine table in one line: "THD at 1 kHz / 40 Hz: −33.8 / −31.6 dB at
 * 0 dBFS, −51.9 / −51.9 dB at −18 dBFS" (and a note when orders fold back).
 */
export function pointsSummary(points: readonly HarmonicsReadoutPoint[], unit: HarmUnit): string {
  const freqs = [...new Set(points.map((p) => p.freq_hz))];
  const levels = [...new Set(points.map((p) => p.input_dbfs))];
  if (!freqs.length) return "No test sines.";
  const at = levels.map((l) => {
    const txt = freqs.map((f) => {
      const point = points.find((p) => p.freq_hz === f && p.input_dbfs === l);
      if (!point || point.failure) return "unavailable";
      if (point.thd_db <= -199) return "none";
      return unit === "pct" ? fmtPctValue(point.thd_db) : `${fmtDb(point.thd_db, 1)} dB`;
    }).join(" / ");
    return `${txt} at ${fmtDb(l, 0, false)} dBFS`;
  });
  const folds = points.some((p) => p.aliased?.length) ? " / some orders fold back" : "";
  return `THD at ${freqs.map(fmtHz).join(" / ")}: ${at.join(", ")}${folds}`;
}

export const fmtThd = (db: number, unit: HarmUnit) => (db <= -199 ? "none" : unit === "pct" ? `${fmtPctValue(db)} / ${fmtDb(db, 1)} dB` : `${fmtDb(db, 1)} dB / ${fmtPctValue(db)}`);

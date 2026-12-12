import type { DesignCheck, RateAdmission, RateNote, RatePlan } from "../../../api/types";
import { fmtInt, fmtRate, fmtRateShort, fmtTaps } from "../../../lib/format";
import { RECOMMENDED_PRESET } from "../../../lib/upsampling/upsamplerRecommended";

export function fmtBytes(n: number): string {
  if (n >= 2 ** 30) return `${(n / 2 ** 30).toFixed(n >= 10 * 2 ** 30 ? 0 : 1)} GiB`;
  if (n >= 2 ** 20) return `${(n / 2 ** 20).toFixed(n >= 10 * 2 ** 20 ? 0 : 1)} MiB`;
  if (n >= 2 ** 10) return `${Math.round(n / 2 ** 10)} KiB`;
  return `${Math.round(n)} B`;
}

export function fmtCpu(load: number | undefined): string {
  if (load === undefined) return "-";
  const pct = load * 100;
  return `${pct < 1 ? pct.toFixed(2) : pct < 10 ? pct.toFixed(1) : Math.round(pct)}%`;
}

const ratioLabel = (r: { up: number; down: number }) => (r.down === 1 ? `×${r.up}` : `${r.up}/${r.down}`);

export interface PlanRow {
  rate: number;
  rateText: string;
  ratioText: string;
  tapsText: string;
  tapsTip: string;
  memoryText: string;
  memoryTip: string;
  cpuText: string;
  /** Over the CPU share (`status.limits.cpu_share`): this rate falls back to a lighter filter. */
  over: boolean;
  cpuTip: string;
  /** The design does not build here: the rate plays this instead ("plays Recommended: too short here …"). */
  fallback: string | null;
}

/**
 * One readout row per planned source rate. With the engine's CPU share,
 * a row over it is marked: the engine admits a design that fits the rate
 * playing and falls back per rate where it does not.
 */
export function planRows(plans: readonly RatePlan[], cpuShare?: number, notes: readonly RateNote[] = []): PlanRow[] {
  return [...plans]
    .sort((a, b) => a.source_rate - b.source_rate)
    .map(({ source_rate, ratio, plan }) => {
      const over = cpuShare !== undefined && plan.cpu_load !== undefined && plan.cpu_load > cpuShare;
      const note = notes.find((n) => n.source_rate === source_rate && n.plays);
      return {
        fallback: note ? `plays ${playsLabel(note.plays!)}: ${note.message}` : null,
        rate: source_rate,
        rateText: fmtRate(source_rate),
        ratioText: plan.bridge
          ? `${fmtRate(source_rate)} ×${plan.grid_up} to ${fmtRate(plan.bridge.intermediate_rate)} to ${fmtRate(source_rate * ratio.up / ratio.down)}`
          : ratioLabel(ratio),
        tapsText: plan.grid_taps === 0 ? "fixed" : `${plan.grid_taps_exact ? "" : "≤ "}${fmtTaps(plan.grid_taps)}`,
        tapsTip:
          plan.grid_taps === 0
            ? "This kind runs its own fixed filters: no kernel to size"
            : `${fmtInt(plan.grid_taps)} taps on the ${plan.grid_up}× grid${plan.grid_taps_exact ? "" : " (an upper bound: the engine sizes it when it designs the kernel)"}`,
        memoryText: fmtBytes(plan.resident_bytes),
        memoryTip: `${fmtBytes(plan.resident_bytes)} while it runs (both channels), up to ${fmtBytes(plan.workspace_bytes)} while it is built`,
        cpuText: fmtCpu(plan.cpu_load) + (over ? " · falls back" : ""),
        over,
        cpuTip: over
          ? `Over the CPU budget (${fmtCpu(cpuShare)} of a core): a ${fmtRate(source_rate)} source falls back to a lighter filter at the same output rate (the last setting that ran, else the engine's light filter). The rates within it run this design.`
          : "Share of one CPU core one pipeline takes, as the engine prices it",
      };
    });
}

/** "Recommended", "a lighter Recommended", or the design's name. */
export function playsLabel(plays: string): string {
  if (plays === RECOMMENDED_PRESET) return "Recommended";
  if (plays === `${RECOMMENDED_PRESET}_light`) return "a lighter Recommended";
  return plays;
}

const joinAnd = (xs: string[]) => (xs.length < 2 ? xs.join("") : `${xs.slice(0, -1).join(", ")} and ${xs[xs.length - 1]}`);

/** "44.1k ×8". */
const rateAt = (rate: number, ratio?: { up: number; down: number }) => (ratio ? `${fmtRateShort(rate)} ${ratioLabel(ratio)}` : fmtRateShort(rate));

/**
 * The Custom editor's note for a design applied with fallbacks: "Applied at
 * 44.1k ×8 and 48k ×8. 176.4k ×4 and 192k ×4 play Recommended." Null when it
 * builds at every rate it plays (or is refused).
 */
export function fallbackNote(check: DesignCheck | null | undefined): string | null {
  if (!check?.advice?.applied) return null;
  const falls = check.notes.filter((n) => n.plays);
  if (falls.length === 0) return null;
  const ratioOf = (rate: number) => check.plans.find((p) => p.source_rate === rate)?.ratio;
  const fallRates = new Set(falls.map((n) => n.source_rate));
  const applied = check.plans.filter((p) => !fallRates.has(p.source_rate)).map((p) => rateAt(p.source_rate, p.ratio));
  const plays = [...new Set(falls.map((n) => n.plays!))].map(playsLabel).join(" or ");
  const fallText = joinAnd(falls.map((n) => rateAt(n.source_rate, ratioOf(n.source_rate))));
  return `${applied.length ? `Applied at ${joinAnd(applied)}. ` : ""}${fallText} ${falls.length === 1 ? "plays" : "play"} ${plays}.`;
}

/** What a fallback row plays and why, in a few words ("Recommended: too short here …"). */
function fallbackText(r: RateAdmission): string {
  const f = r.fallback!;
  const what = f.action === "reverted" ? "the last setting that ran" : f.action === "recommended" ? "Recommended" : "the engine's light filter";
  const why = f.cause === "overload" ? "it overloaded there" : f.cause === "design" ? (f.reason ? `this design is ${f.reason}` : "this design does not build there") : `over the CPU budget at ${fmtCpu(r.load)}`;
  return `${what}; ${why}`;
}

/**
 * The applied setting per source rate (`status.upsampler_rates`), in a
 * line: null when it runs at every rate (or nothing is reported).
 */
export function perRateNote(rows: readonly RateAdmission[] | undefined): string | null {
  if (!rows?.some((r) => r.fallback)) return null;
  const runs = rows.filter((r) => !r.fallback).map((r) => fmtRate(r.source_rate));
  const falls = rows.filter((r) => r.fallback).map((r) => `${fmtRate(r.source_rate)} (${fallbackText(r)})`);
  const head = runs.length ? `Runs this filter at ${runs.join(", ")}. ` : "";
  return `${head}Falls back at ${falls.join(", ")}, at the same output rate.`;
}

/**
 * The rate playing now plays a fallback (`status.upsampler_fallback_now`):
 * "Playing Recommended at 176.4 kHz: this design is too long for an
 * equiripple design here." Null otherwise.
 */
export function fallbackNowNote(row: RateAdmission | null | undefined): string | null {
  if (!row?.fallback) return null;
  const f = row.fallback;
  const what = f.action === "reverted" ? "the last setting that ran" : f.action === "recommended" ? "Recommended" : "the engine's light filter";
  const why =
    f.cause === "design"
      ? f.reason
        ? `your design is ${f.reason}`
        : "your design does not build at this rate"
      : f.cause === "overload"
        ? "your filter overloaded at this rate"
        : `your filter is over the CPU budget at this rate (${fmtCpu(row.load)})`;
  return `Playing ${what} at ${fmtRate(row.source_rate)}: ${why}.`;
}

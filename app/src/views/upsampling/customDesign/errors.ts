import type { FieldError } from "../../../api/types";

/** Where a field error shows in the editor. */
export type ErrorGroup = "kind" | "window" | "length" | "cutoff" | "phase" | "samples" | "decimation" | "rates" | "numerics" | "target" | "general";

const ADVANCED_GROUPS: readonly ErrorGroup[] = ["samples", "decimation", "rates", "numerics"];
export const isAdvancedGroup = (g: ErrorGroup) => ADVANCED_GROUPS.includes(g);

export function errorGroup(path: string): ErrorGroup {
  const p = path.replace(/^chain\.upsampler\./, "");
  if (p === "target" || p === "source_rate") return "target";
  const seg = p.startsWith("design.") ? p.slice("design.".length).split(/[.[]/)[0] : null;
  switch (seg) {
    case "kind":
    case "method":
      return "kind";
    case "passband_end":
    case "stopband_start":
      return "cutoff";
    case "window":
      return "window";
    case "length":
    case "lobes":
    case "block":
      return "length";
    case "cutoff":
      return "cutoff";
    case "phase":
      return "phase";
    case "preserve_samples":
      return "samples";
    case "decimation":
      return "decimation";
    case "rates":
      return "rates";
    case "numerics":
      return "numerics";
    default:
      return "general";
  }
}

/** The field a daemon refusal names (`chain.upsampler.design.window.beta: must be ...`), or null. */
export function refusalField(message: string): FieldError | null {
  // The app's error text may start with a capital and end with a full stop.
  const m = /^(?:chain\.upsampler\.)?(design(?:\.[a-z_]+(?:\[\d+\])?)*|target): (.*)$/is.exec(message.trim());
  if (!m) return null;
  const path = m[1].charAt(0).toLowerCase() + m[1].slice(1);
  return { path, message: m[2].replace(/\.$/, "") };
}

/** Errors grouped by where they show. */
export function groupErrors(errors: readonly FieldError[]): Partial<Record<ErrorGroup, FieldError[]>> {
  const out: Partial<Record<ErrorGroup, FieldError[]>> = {};
  for (const e of errors) (out[errorGroup(e.path)] ??= []).push(e);
  return out;
}

/** The field name in plain words, for an error shown away from its field. */
export function fieldLabel(path: string): string {
  const p = path.replace(/^chain\.upsampler\./, "").replace(/^design\.?/, "");
  const last = p.split(".").pop() ?? p;
  const words: Record<string, string> = {
    beta: "β",
    alpha: "α",
    stopband_db: "Stopband",
    sidelobe_ratio: "Sidelobes",
    nw: "NW",
    taper: "Taper",
    sampling: "Window sampling",
    type: "Window",
    taps: "Length",
    budget: "Accuracy",
    rule: "Length",
    lobes: "Lobes",
    block: "Block",
    value: "Cutoff",
    mode: "Cutoff",
    passband_end: "Band edges",
    stopband_start: "Band edges",
    attenuation_db: "Depth",
    mix: "Blend",
    method: p === "method" ? "Design method" : "Phase method",
    preserve_samples: "Original samples",
    base_taps: "Decimation base",
    length: p.startsWith("decimation") ? "Decimation" : "Length",
    fallback_window: "Fallback window",
    path: "Arithmetic",
    grid_cutoff: "Grid cutoff",
    rates: "Ratios",
    phase: "Phase",
    window: "Window",
    cutoff: "Cutoff",
    target: "Rate",
  };
  return words[last.replace(/\[\d+\]$/, "")] ?? (p || "Design");
}

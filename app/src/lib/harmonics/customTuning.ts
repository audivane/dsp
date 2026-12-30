import type { CustomOverrides, CustomPart } from "../../api/generated";

export type OverrideKey = keyof CustomOverrides;

// SI limits from custom/registry.rs. An absent value uses the model default.
export const OVERRIDE_LIMITS = {
  idss: { min: 1e-4, max: 0.1, unit: "A", label: "Idss" },
  vp: { min: 0.2, max: 8, unit: "V", label: "Pinch-off magnitude" },
  lambda: { min: 0, max: 0.2, unit: "1/V", label: "Lambda" },
  cgs: { min: 1e-13, max: 1e-9, unit: "F", label: "Cgs" },
  cgd: { min: 1e-13, max: 1e-9, unit: "F", label: "Cgd" },
  bf: { min: 5, max: 1000, unit: "", label: "Forward beta" },
  k: { min: 0.001, max: 100, unit: "A/V²", label: "K" },
  vt: { min: 0.1, max: 10, unit: "V", label: "Threshold" },
} satisfies Record<OverrideKey, { min: number; max: number; unit: string; label: string }>;

export function overrideKeys(kind: CustomPart["kind"]): readonly OverrideKey[] {
  switch (kind) {
    case "jfet": return ["idss", "vp", "lambda", "cgs", "cgd"];
    case "bjt": return ["bf"];
    case "mosfet": return ["k", "vt", "lambda"];
    default: return [];
  }
}

export function overrideProblem(kind: CustomPart["kind"], key: string, value: unknown): string | undefined {
  const allowed = overrideKeys(kind).find((name) => name === key);
  if (!allowed) return `Unsupported override ${key}.`;
  const { min, max, unit } = OVERRIDE_LIMITS[allowed];
  if (typeof value !== "number" || !(value >= min && value <= max)) {
    return `${key} must be between ${min} and ${max}${unit && " " + unit}.`;
  }
}

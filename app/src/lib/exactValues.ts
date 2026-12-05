// The "Exact component values" lists: every number and switch in a settings
// object, with a human label, a unit and a rounded display. Paths are the
// engine's field names; the label table below names them, and a field it
// does not know still shows, named from its key.

export type Step = string | number;
export type ExactLeaf = { path: Step[]; value: number | boolean; label: string; unit: string };

/** Not shown: identifiers, the on/off of a whole part, fitted tables nobody edits by hand. */
const SKIP = new Set(["preset", "enabled", "load", "curves", "donor_layer"]);

/** Unit suffixes on field names. */
const SUFFIX: [RegExp, string][] = [
  [/_v_rms$/, "V RMS"], [/_db$/, "dB"], [/_ms$/, "ms"], [/_hz$/, "Hz"], [/^hz$/, "Hz"], [/_ohm$/, "Ω"],
  [/_uf$/, "µF"], [/_nf$/, "nF"], [/_mh$/, "mH"], [/_h$/, "H"], [/_um$/, "µm"], [/_ips$/, "ips"], [/^db$/, "dB"], [/_v$/, "V"],
];

/** Field names, by key (the unit comes from the suffix). */
const LEAF: Record<string, string> = {
  drive_db: "Drive", amount: "Amount", invert_even: "Even orders inverted",
  headroom: "headroom", knee: "knee", conduct: "conduction", onset: "onset", conduct_from: "conduction from",
  charge_ms: "charge time", recover_ms: "recovery", recovery_ms: "recovery",
  depth_db: "depth", depth: "depth", attack_ms: "attack", release_ms: "release",
  hz: "corner", db: "level", slope: "slope", q: "Q",
  exponent: "exponent", low_exponent: "exponent below nominal", primary_cutoff: "primary cutoff", oversample: "oversampled",
  supply_gain: "supply gain", idle: "idle current", feedback_db: "feedback", loop_hz: "loop corner", rc_ms: "decoupling RC",
  power_ratio: "power ratio", headroom_db: "headroom", gap: "gap", dc_bias: "DC bias", hysteresis: "hysteresis",
  low_even: "Bass rise on even orders",
  corner_hz: "Corner", max_boost_db: "Bass boost", target_h3_db: "H3 level", calibration_hz: "Calibrated at",
  calibration_level_db: "Calibration level", calibration_thd: "Calibrated on THD",
  saturation: "Saturation", width: "Loop width", asymmetry: "Asymmetry", speed_ips: "speed", sol_gap_db: "gap loss",
  bias_db: "bias", head_bump_db: "head bump", head_bump_hz: "head bump at", gap_um: "head gap",
  nominal_ohm: "Nominal load", low_hz: "Transformer bass corner", open_loop_low_hz: "open-loop bass corner",
  secondary_v_rms: "Secondary voltage", winding_ohm: "Winding resistance", reservoir_uf: "Reservoir capacitor",
  choke_h: "Choke inductance", choke_ohm: "Choke resistance", filter_uf: "Filter capacitor", mains_hz: "Mains frequency",
};

/** Sections, by the path of string keys to them (`#` an index). */
const SECTION: Record<string, string> = {
  "clip.positive": "Positive clip", "clip.negative": "Negative clip", "clip.blocking": "Grid blocking", clip: "Clip",
  "tilt.low": "Bass rise", "tilt.high": "Treble rise", tilt: "Tilt",
  sag: "Sag", "sag.screen": "Screen sag", bias: "Bias", load_law: "Load law", crossover: "Crossover", shared_supply: "Plate feed",
  transformer: "Core", follow_output: "Output link", bass_eq: "Bass EQ", machine: "Tape machine",
  high: "Treble resonance", feedback: "Global feedback",
};

const capital = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);

export function exactUnit(key: string): string {
  return SUFFIX.find(([re]) => re.test(key))?.[1] ?? "";
}

/** A field's label: its section, then its name ("Positive clip: headroom", "H4 level"). */
export function exactLabel(path: readonly Step[]): string {
  const last = path[path.length - 1];
  const keys = path.filter((s): s is string => typeof s === "string");
  if (keys[0] === "levels_db" && typeof last === "number") return `H${last + 2} level`;
  if (keys[0] === "tilt" && keys[1] === "orders") {
    const order = path[2];
    const shelf = keys[2] === "low" ? "bass rise" : "treble rise";
    return `H${typeof order === "number" ? order + 2 : "?"} ${shelf}: ${LEAF[keys[3]] ?? keys[3]}`;
  }
  const key = typeof last === "string" ? last : keys[keys.length - 1] ?? "";
  const name = LEAF[key] ?? key.replace(/_(db|ms|hz|ohm|uf|nf|mh|h|um|ips|v_rms|v)$/, "").replaceAll("_", " ");
  const index = typeof last === "number" ? ` ${last + 1}` : "";
  for (let n = keys.length - 1; n > 0; n--) {
    const section = SECTION[keys.slice(0, n).join(".")];
    if (section) return `${section}: ${name}${index}`;
  }
  return capital(name) + index;
}

/** How a value shows: dB to two decimals, everything else to four significant digits. */
export function exactFormat(unit: string): (v: number) => string {
  if (unit === "dB") return (v) => String(Number(v.toFixed(2)));
  return (v) => (Number.isInteger(v) ? String(v) : String(Number(v.toPrecision(4))));
}

export function exactLeaves(value: unknown, keys?: readonly string[], path: Step[] = []): ExactLeaf[] {
  if (typeof value === "number" || typeof value === "boolean") {
    const key = [...path].reverse().find((s): s is string => typeof s === "string") ?? "";
    return [{ path, value, label: exactLabel(path), unit: typeof value === "number" ? exactUnit(key) : "" }];
  }
  if (Array.isArray(value)) return value.flatMap((item, index) => exactLeaves(item, undefined, [...path, index]));
  if (!value || typeof value !== "object") return [];
  return Object.entries(value).flatMap(([key, field]) =>
    SKIP.has(key) || (keys && path.length === 0 && !keys.includes(key)) ? [] : exactLeaves(field, undefined, [...path, key]));
}

/** `value` with the field at `path` set to `next` (an unknown path leaves it as it was). */
export function withExact(value: unknown, [step, ...rest]: readonly Step[], next: number | boolean): unknown {
  if (step === undefined) return next;
  if (typeof step === "number" && Array.isArray(value) && step < value.length) {
    return value.map((item, index) => index === step ? withExact(item, rest, next) : item);
  }
  if (typeof step === "string" && value && typeof value === "object" && Object.hasOwn(value, step)) {
    const record = value as Record<string, unknown>;
    return { ...record, [step]: withExact(record[step], rest, next) };
  }
  return value;
}

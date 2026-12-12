// What loading a global preset will do, from the metadata the app already
// has: the preset's parts (`presetCovers`), the pages' active names and the
// modification flags in status. No preset values are read or compared, so
// nothing here claims a part sounds the same or different.

import type { FollowerConfig, OutputEqMode, OutputsConfig, PartPresetState, PresetInfo, PresetPart, PresetState } from "../api/types";
import { DEFAULT_MAX_FOLLOWERS } from "./device/followers";
import { PART_NAME, PRESET_PARTS, presetCovers } from "./presetParts";

/** Short part names for lists in the menu. */
export const SHORT_PART: Record<PresetPart, string> = {
  eq: "EQ",
  convolution: "Convolution",
  stereo: "Stereo",
  harmonics: "Harmonics",
  upsampling: "Upsampling",
  output: "Output side",
};

/** What the output part spans (four pages, loaded together). */
export const OUTPUT_GROUP = "DC block, pitch, limiter and output";

/** The scope of a global preset in a few words, every part named. */
export function scopeText(parts: PresetPart[]): string {
  const held = PRESET_PARTS.filter((x) => parts.includes(x));
  if (held.length === PRESET_PARTS.length) return "All parts";
  const left = PRESET_PARTS.filter((x) => !held.includes(x));
  // Name the shorter side, so five parts read "All but Stereo".
  if (left.length < held.length) return `All but ${left.map((x) => SHORT_PART[x]).join(" + ")}`;
  return held.map((x) => SHORT_PART[x]).join(" + ");
}

export type PreviewPart = {
  part: PresetPart;
  /** The page's active preset, which the load clears (even when its values match). */
  clears: string | null;
  /** That page's preset has unsaved changes, per status. */
  modified: boolean;
};

export type PresetPreview = {
  name: string;
  /** The entry has no parts list (older engines, or every part ticked): it holds every part. */
  legacy: boolean;
  parts: PreviewPart[];
  /** Parts the load leaves exactly as they are. */
  kept: PresetPart[];
  /**
   * The active global preset, when it has unsaved changes and shares a part
   * with this load. Its flag covers all its parts at once, so the changes
   * may or may not be on a shared part.
   */
  globalAtRisk: string | null;
  /** How the extra outputs take the EQ this load replaces; null when it holds no EQ or none are saved. */
  followers: FollowerEq | null;
  /** Changes whenever anything above, or the preset file, changes. */
  key: string;
};

/** Saved extra outputs by EQ mode (`OutputEqMode`), from config alone. */
export type FollowerEq = {
  /** Take Main EQ as it is. */
  inherit: number;
  /** Of those, parked past the output limit (saved, not running). */
  inheritParked: number;
  /** Take Main EQ with changes of their own on top. */
  custom: number;
  /** Own or Off: their EQ is independent of Main. */
  independent: number;
};

/** A follower's EQ mode, as `FollowerConfig::eq_mode` reads it. */
export function followerEqMode(f: FollowerConfig): OutputEqMode {
  const patch = f.chain_patch;
  if (!patch || !("eq" in patch) || patch.eq === undefined) return "inherit";
  if (patch.eq === null) return "off";
  return f.replace_eq ? "own" : "custom";
}

export function followerEq(outputs: OutputsConfig | null | undefined): FollowerEq | null {
  const list = outputs?.followers ?? [];
  if (list.length === 0) return null;
  const limit = outputs?.max_followers ?? DEFAULT_MAX_FOLLOWERS;
  const out: FollowerEq = { inherit: 0, inheritParked: 0, custom: 0, independent: 0 };
  list.forEach((f, i) => {
    const mode = followerEqMode(f);
    if (mode === "inherit") {
      out.inherit++;
      if (i >= limit) out.inheritParked++;
    } else if (mode === "custom") out.custom++;
    else out.independent++;
  });
  return out;
}

const devices = (n: number) => (n === 1 ? "1 device" : `${n} devices`);

/** Short lines for the pane, e.g. "2 devices follow Main EQ (1 parked)." */
export function followerLines(f: FollowerEq): string[] {
  const one = (n: number, single: string, many: string) => (n === 1 ? single : many);
  const lines: string[] = [];
  if (f.inherit) lines.push(`${devices(f.inherit)} ${one(f.inherit, "follows", "follow")} Main EQ${f.inheritParked ? ` (${f.inheritParked} parked)` : ""}.`);
  if (f.custom) lines.push(`${devices(f.custom)} ${one(f.custom, "adds its own changes", "add their own changes")} to Main EQ and may change too.`);
  if (f.independent) lines.push(`${devices(f.independent)} with Own or Off EQ ${one(f.independent, "keeps its", "keep their")} EQ.`);
  return lines;
}

export type PreviewInputs = {
  presets: PresetInfo[];
  /** `Status.preset`, when status has arrived. */
  preset?: PresetState | null;
  /** `Status.part_presets`. */
  partPresets?: PartPresetState[] | null;
  /** `config.active_part_presets`, the fallback before status. */
  activePartPresets?: Partial<Record<PresetPart, string>> | null;
  /** `config.outputs`: the extra outputs and how they take the EQ. */
  outputs?: OutputsConfig | null;
};

/** The page's active name and flag, as `activePreset` / `presetModified` read them. */
function pageState(part: PresetPart, s: PreviewInputs): { name: string | null; modified: boolean } {
  const st = s.partPresets?.find((x) => x.part === part);
  return { name: st?.name ?? s.activePartPresets?.[part] ?? null, modified: !!st?.modified };
}

/** The preview for global preset `name`, or null when the list no longer has it. */
export function presetPreview(name: string, s: PreviewInputs): PresetPreview | null {
  const info = s.presets.find((p) => !p.part && p.name === name);
  if (!info) return null;
  const covers = presetCovers(info);
  const parts = covers.map((part) => {
    const page = pageState(part, s);
    return { part, clears: page.name, modified: page.name !== null && page.modified };
  });
  const kept = PRESET_PARTS.filter((x) => !covers.includes(x));
  // A modified global preset: its one flag covers all its parts, so the edit
  // can only be at risk where those meet this load's (all, when its entry is
  // gone), and even then it may sit on a part this load leaves alone.
  let globalAtRisk: string | null = null;
  if (s.preset?.modified) {
    const cur = s.presets.find((p) => !p.part && p.name === s.preset!.name);
    const curParts = cur ? presetCovers(cur) : PRESET_PARTS;
    if (curParts.some((x) => covers.includes(x))) globalAtRisk = s.preset.name;
  }
  const legacy = !info.parts?.length;
  const followers = covers.includes("eq") ? followerEq(s.outputs) : null;
  const key = JSON.stringify([info.name, info.modified_unix, covers, parts, globalAtRisk, followers]);
  return { name: info.name, legacy, parts, kept, globalAtRisk, followers, key };
}

/** One line per part for the pane, e.g. "Output: DC block, pitch, limiter and output". */
export function partLabel(part: PresetPart): string {
  return part === "output" ? `${PART_NAME.output}: ${OUTPUT_GROUP}` : PART_NAME[part];
}

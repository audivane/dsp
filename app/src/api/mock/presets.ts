// Presets and room calibration: the preset store and the loaded bundle, as the
// app reads them. `presetPart` and `presetName` carry `this: MockDaemon`:
// TypeScript drops `never`-call narrowing under ThisType.

import { PRESET_PARTS, presetCovers, presetMatches } from "../../lib/presetParts";
import { convList } from "../../lib/chain";
import { type MockPreset, bandsCountOfChain, presetKey } from "./model";
import type { CalibrationStatus, PresetInfo, PresetPart } from "../types";
import type { MockDaemon } from "./daemon";

export const presetsMethods = {
  listPresets(): PresetInfo[] {
    const order = (part: PresetPart | undefined) => (part ? PRESET_PARTS.indexOf(part) + 1 : 0);
    return [...this.presets.values()].map((p) => this.info(p)).sort((a, b) => order(a.part) - order(b.part) || a.name.localeCompare(b.name));
  },
  info(p: MockPreset): PresetInfo {
    const parts = presetCovers(p);
    return {
      name: p.name,
      ...(p.part ? { part: p.part } : {}),
      parts,
      modified_unix: p.modified_unix,
      bands: parts.includes("eq") ? bandsCountOfChain(p.chain) : 0,
      convolution: parts.includes("convolution") ? convList(p.chain).length : 0,
    };
  },
  presetPart(this: MockDaemon, part: unknown): PresetPart | undefined {
    if (part === undefined || part === null) return undefined;
    if (!PRESET_PARTS.includes(part as PresetPart)) this.bad(`unknown preset part ${JSON.stringify(part)}`);
    return part as PresetPart;
  },
  activeName(part: PresetPart | undefined): string | null {
    return part ? (this.config.active_part_presets?.[part] ?? null) : this.config.active_preset;
  },
  setActiveName(part: PresetPart | undefined, name: string | null) {
    if (!part) {
      this.config.active_preset = name;
      return;
    }
    const map = { ...(this.config.active_part_presets ?? {}) };
    if (name) map[part] = name;
    else delete map[part];
    this.config.active_part_presets = map;
  },
  presetState(part: PresetPart | undefined): { name: string; modified: boolean } | null {
    const name = this.activeName(part);
    const preset = name ? this.presets.get(presetKey(part, name)) : undefined;
    return preset ? { name: preset.name, modified: !presetMatches(preset, this.config.chain) } : null;
  },
  calibrationStatus(): CalibrationStatus | null {
    const c = this.config.calibration;
    if (!c) return null;
    return {
      label: c.label,
      path: c.path,
      design_rate_hz: c.design_rate_hz,
      enabled: c.enabled ?? true,
      devices: [
        ...(c.master ? [{ role: "master", device: this.config.device, entries: c.master.matrix?.length ?? 0, gain_db: c.master.gain_db, manifest_gain_db: c.master_manifest_gain_db ?? c.master.gain_db, trim_ms: 0, installed: true }] : []),
        ...c.followers.map((f) => ({ role: "follower", device: f.device, entries: f.item.matrix?.length ?? 0, gain_db: f.item.gain_db, manifest_gain_db: f.manifest_gain_db ?? f.item.gain_db, trim_ms: f.trim_ms, installed: true })),
      ],
      warnings: [],
    };
  },
  presetName(this: MockDaemon, name: unknown): string {
    if (typeof name !== "string" || name.trim().length < 1 || name.length > 64) this.bad("preset names are 1 to 64 characters");
    return name.trim();
  },
} satisfies ThisType<MockDaemon>;

export type PresetsSlice = typeof presetsMethods;

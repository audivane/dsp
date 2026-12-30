// Presets and room calibration: the preset store and the loaded bundle, as the
// app reads them. Methods that throw through `bad` carry `this: MockDaemon`:
// TypeScript drops `never`-call narrowing under ThisType.

import { parseApo } from "../../lib/eq/apo";
import { PRESET_PARTS, applyPreset, presetCovers, presetMatches } from "../../lib/presetParts";
import { convList, emptyEq } from "../../lib/chain";
import { clone } from "./fixtures";
import { type MockPreset, bandsCountOfChain, defaultChain, presetKey } from "./model";
import type { CalibrationStatus, Preset, PresetInfo, PresetPart } from "../types";
import type { MockDaemon } from "./daemon";
import type { Call } from "../generated/Call";

type PresetParams<M extends Call["method"]> = Extract<Call, { method: M }> extends { params: infer P } ? P : never;

export const presetsMethods = {
  listPresets(): PresetInfo[] {
    const order = (part: PresetPart | undefined) => (part ? PRESET_PARTS.indexOf(part) + 1 : 0);
    return [...this.presets.values()].map((p) => this.info(p)).sort((a, b) => order(a.part) - order(b.part) || a.name.localeCompare(b.name));
  },
  getPreset(this: MockDaemon, p: PresetParams<"get_preset">): Preset {
    const part = this.presetPart(p.part);
    const pr = this.presets.get(presetKey(part, this.presetName(p.name)));
    if (!pr) this.bad(`no preset named "${String(p.name)}"`);
    const { modified_unix: _, ...preset } = pr;
    return clone(preset);
  },
  savePreset(this: MockDaemon, p: PresetParams<"save_preset">): PresetInfo {
    const cfg = this.config;
    const part = this.presetPart(p.part);
    const name = this.presetName(p.name);
    const key = presetKey(part, name);
    if (this.presets.has(key) && !p.overwrite) this.conflict(`a preset named "${name}" already exists; pass overwrite to replace it`);
    let parts: PresetPart[] | undefined;
    const requested = p.parts;
    if (!part && Array.isArray(requested)) {
      parts = PRESET_PARTS.filter((x) => requested.includes(x));
      if (!parts.length) this.bad("a preset must hold at least one part");
      if (parts.length === PRESET_PARTS.length) parts = undefined;
    }
    // Chain A is stored as it is (the EQ keeps its own name), like the daemon.
    const pr: MockPreset = { version: 1, name, ...(part ? { part } : {}), ...(parts ? { parts } : {}), chain: clone(cfg.chain), modified_unix: Math.floor(Date.now() / 1000) };
    this.presets.set(key, pr);
    this.setActiveName(part, name);
    this.emitPresets();
    this.emitConfig();
    return this.info(pr);
  },
  loadPreset(this: MockDaemon, p: PresetParams<"load_preset">): void {
    const cfg = this.config;
    const part = this.presetPart(p.part);
    const pr = this.presets.get(presetKey(part, this.presetName(p.name)));
    if (!pr) this.bad(`no preset named "${String(p.name)}"`);
    const chain = applyPreset(cfg.chain, pr);
    this.validateLiveStages({ ...cfg, chain });
    cfg.chain = chain;
    this.setActiveName(part, pr.name);
    // A global preset replaces its parts: their pages' names go, like the daemon.
    if (!part) for (const covered of presetCovers(pr)) this.setActiveName(covered, null);
  },
  blankPreset(this: MockDaemon, p: PresetParams<"blank_preset">): void {
    const cfg = this.config;
    const part = this.presetPart(p.part);
    if (!part) this.bad("blank_preset needs a part");
    cfg.chain = applyPreset(cfg.chain, { version: 1, name: "", part, chain: defaultChain(emptyEq()) });
    this.setActiveName(part, null);
  },
  deletePreset(this: MockDaemon, p: PresetParams<"delete_preset">): null {
    const part = this.presetPart(p.part);
    const name = this.presetName(p.name);
    if (!this.presets.delete(presetKey(part, name))) this.bad(`no preset named "${name}"`);
    if (this.activeName(part) === name) this.setActiveName(part, null);
    this.emitPresets();
    this.emitConfig();
    return null;
  },
  renamePreset(this: MockDaemon, p: PresetParams<"rename_preset">): PresetInfo {
    const part = this.presetPart(p.part);
    const from = this.presetName(p.from);
    const to = this.presetName(p.to);
    const pr = this.presets.get(presetKey(part, from));
    if (!pr) this.bad(`no preset named "${from}"`);
    if (from !== to && this.presets.has(presetKey(part, to))) this.conflict(`a preset named "${to}" already exists`);
    this.presets.delete(presetKey(part, from));
    const next = { ...pr, name: to, modified_unix: Math.floor(Date.now() / 1000) };
    this.presets.set(presetKey(part, to), next);
    if (this.activeName(part) === from) this.setActiveName(part, to);
    this.emitPresets();
    this.emitConfig();
    return this.info(next);
  },
  importApo(this: MockDaemon, p: PresetParams<"import_apo">): PresetInfo {
    const name = this.presetName(p.name);
    let parsed;
    try {
      parsed = parseApo(String(p.text), name);
    } catch (e) {
      this.bad(e instanceof Error ? e.message : "could not read the file");
    }
    if (!parsed.profile.name) parsed.profile.name = name;
    // An EQ preset: loading it touches nothing else. Not loaded; an existing name is replaced.
    const pr: MockPreset = { version: 1, name, part: "eq", chain: defaultChain(parsed.profile), modified_unix: Math.floor(Date.now() / 1000) };
    this.presets.set(presetKey("eq", name), pr);
    this.emitPresets();
    return this.info(pr);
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
      removed_lead_ms: 0,
      enabled: c.enabled ?? true,
      devices: [
        ...(c.master ? [{ role: "master", device: this.config.device, entries: c.master.matrix?.length ?? 0, gain_db: c.master.gain_db, manifest_gain_db: c.master_manifest_gain_db ?? c.master.gain_db, trim_ms: 0, installed: true }] : []),
        ...c.followers.map((f) => ({ role: "follower", device: f.device, entries: f.item.matrix?.length ?? 0, gain_db: f.item.gain_db, manifest_gain_db: f.manifest_gain_db ?? f.item.gain_db, trim_ms: f.trim_ms, installed: !f.removed })),
      ],
      warnings: [],
    };
  },
  presetName(this: MockDaemon, name: unknown): string {
    const trimmed = typeof name === "string" ? name.trim() : "";
    if (!trimmed) this.bad("preset name must not be empty");
    if ([...trimmed].length > 64) this.bad("preset name is longer than 64 characters");
    if (/\p{Cc}/u.test(trimmed)) this.bad("preset name must not contain control characters");
    return trimmed;
  },
} satisfies ThisType<MockDaemon>;

export type PresetsSlice = typeof presetsMethods;

// Presets: the pickers' lists, load, save, rename, delete, revert and APO preset import.

import type { AppStore } from "../store";
import type { PresetInfo, PresetPart } from "../../api/types";
import { parseApo, presetNameFromFile } from "../../lib/apo";
import { convList } from "../../lib/chain";
import { PART_NAME, PRESET_PARTS, presetCovers } from "../../lib/presetParts";
import { errorText } from "../shared";

export const presetsMethods = {
  // it, the global ones in the top bar.

  activePreset(part?: PresetPart): string | null {
    if (part) return this.state.status?.part_presets?.find((x) => x.part === part)?.name ?? this.state.config?.active_part_presets?.[part] ?? null;
    return this.state.status?.preset?.name ?? this.state.config?.active_preset ?? null;
  },

  presetModified(part?: PresetPart): boolean {
    if (part) return !!this.state.status?.part_presets?.find((x) => x.part === part)?.modified;
    return !!this.state.status?.preset?.modified;
  },

  /** The list entries of one picker: a page's presets, or the global ones. */
  presetsOf(part?: PresetPart): PresetInfo[] {
    return this.state.presets.filter((p) => (p.part ?? undefined) === part);
  },

  /** Refresh editor state for the parts replaced by a successful preset load. */
  afterPresetLoad(parts: PresetPart[] = ["eq"]) {
    if (parts.includes("harmonics")) {
      const config = this.state.config?.chain.harmonics;
      this.set({ harmonicsEditorOrigin: config ? { config, deviceIds: {} } : null });
    }
    if (!parts.includes("eq")) return;
    this.history.clear();
    this.syncHistory();
    this.set({ selectedBand: 0, eqDraft: null });
  },

  partsOfPreset(name: string, part?: PresetPart): PresetPart[] {
    if (part) return [part];
    const info = this.state.presets.find((p) => !p.part && p.name === name);
    return info ? presetCovers(info) : [...PRESET_PARTS];
  },

  async loadPreset(name: string, part?: PresetPart) {
    const parts = this.partsOfPreset(name, part);
    await this.mutate(() => this.call("load_preset", part ? { name, part } : { name }), `Loaded “${name}”`, () => this.afterPresetLoad(parts));
  },

  /** "New (blank)": the page's part back to its defaults, with no preset active, so "Save as" names it. */
  async blankPreset(part: PresetPart) {
    await this.mutate(() => this.call("blank_preset", { part }), `${PART_NAME[part]} reset to defaults, not saved yet`, () => this.afterPresetLoad([part]));
  },

  /** Put a `PresetInfo` reply into the list now; the `presets` event confirms it. */
  upsertPreset(info: PresetInfo, replaces?: string) {
    const same = (p: PresetInfo) => (p.part ?? undefined) === (info.part ?? undefined);
    const list = this.state.presets.filter((p) => !(same(p) && (p.name === info.name || p.name === replaces)));
    list.push(info);
    const order = (p: PresetInfo) => (p.part ? PRESET_PARTS.indexOf(p.part) + 1 : 0);
    list.sort((a, b) => order(a) - order(b) || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    this.set({ presets: list });
  },

  async savePreset(part?: PresetPart) {
    const name = this.activePreset(part);
    if (!name) return;
    // Saving over a global preset keeps the parts it holds.
    const info = part ? undefined : this.state.presets.find((p) => !p.part && p.name === name);
    const parts = info && info.parts?.length && info.parts.length < PRESET_PARTS.length ? info.parts : undefined;
    await this.mutate(
      async () => this.upsertPreset(await this.call<PresetInfo>("save_preset", { name, overwrite: true, ...(part ? { part } : {}), ...(parts ? { parts } : {}) })),
      `Saved “${name}”`,
    );
  },

  /** Save as a new (or replaced) preset; `parts` (global presets only) defaults to every part. */
  async savePresetAs(name: string, part?: PresetPart, parts?: PresetPart[]): Promise<boolean> {
    const n = name.trim();
    if (!n) return false;
    const subset = !part && parts && parts.length < PRESET_PARTS.length ? parts : undefined;
    return this.mutate(async () => {
      const exists = this.presetsOf(part).some((p) => p.name === n);
      this.upsertPreset(await this.call<PresetInfo>("save_preset", { name: n, overwrite: exists, ...(part ? { part } : {}), ...(subset ? { parts: subset } : {}) }));
    }, `Saved “${n}”`);
  },

  async renamePreset(from: string, to: string, part?: PresetPart): Promise<boolean> {
    const t = to.trim();
    if (!t || t === from) return false;
    return this.mutate(async () => this.upsertPreset(await this.call<PresetInfo>("rename_preset", { from, to: t, ...(part ? { part } : {}) }), from), `Renamed to “${t}”`);
  },

  async deletePreset(name: string, part?: PresetPart) {
    await this.mutate(async () => {
      await this.call("delete_preset", part ? { name, part } : { name });
      this.set({ presets: this.state.presets.filter((p) => !((p.part ?? undefined) === part && p.name === name)) });
    }, `Deleted “${name}”`);
  },

  async revertPreset(part?: PresetPart) {
    const name = this.activePreset(part);
    if (!name) return;
    const parts = this.partsOfPreset(name, part);
    await this.mutate(() => this.call("load_preset", part ? { name, part } : { name }), `Reverted to “${name}”`, () => this.afterPresetLoad(parts));
  },

  /**
   * ParametricEQ.txt import: the daemon stores the file as a new EQ preset,
   * then we load it. It changes the EQ only (an older engine without page
   * presets stores a whole-chain preset: the toast then says which stages
   * it turned off).
   */
  async importApoPreset(text: string, fileName: string) {
    if (this.state.caps.presets === false) {
      this.importApoToEq(text, fileName);
      return;
    }
    // The daemon stores text without filters as an empty preset; catch that here.
    try {
      const parsed = parseApo(text, "x").profile;
      if (parsed.bands.length === 0 && !parsed.tone) {
        this.toast(`No filters found in ${fileName}.`, "error");
        return;
      }
    } catch (e) {
      this.toast(`Could not read ${fileName}. ${errorText(e)}`, "error");
      return;
    }
    await this.queue.run(async () => {
      const base = presetNameFromFile(fileName);
      try {
        const before = (await this.freshConfig()).chain;
        // Names are unique per picker; an older engine keeps them all global.
        const taken = new Set(this.state.presets.filter((p) => !p.part || p.part === "eq").map((p) => p.name));
        let name = base;
        for (let i = 2; taken.has(name); i++) name = `${base.slice(0, 58)} (${i})`;
        const info = await this.call<PresetInfo>("import_apo", { name, text });
        this.upsertPreset(info);
        await this.call("load_preset", info.part ? { name: info.name, part: info.part } : { name: info.name });
        await this.refreshConfig();
        await this.refreshPresets();
        this.afterPresetLoad(info.part ? [info.part] : presetCovers(info));
        const after = this.state.config?.chain;
        const off: string[] = [];
        if (after && !info.part) {
          if (convList(before).some((c) => c.enabled) && !convList(after).some((c) => c.enabled)) off.push("convolution");
          if (before.upsampler.target !== "off" && after.upsampler.target === "off") off.push("upsampling");
        }
        this.set({ view: "eq", eqMode: "linked" });
        this.toast(`Imported “${info.name}”` + (off.length ? ` (EQ only: ${off.join(" and ")} off)` : ""));
      } catch (e) {
        this.toast(`Could not import ${fileName}. ${errorText(e)}`, "error");
      }
    });
  }
} satisfies ThisType<AppStore>;

export type PresetsSlice = typeof presetsMethods;

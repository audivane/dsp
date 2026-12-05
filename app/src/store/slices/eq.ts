// The EQ: drafts, throttled edits, undo history, sections, APO import and export.

import type { AppStore } from "../store";
import type { Band, EqProfile } from "../../api/types";
import { parseApo, presetNameFromFile, toApo } from "../../lib/apo";
import { addSection, clearSection, deepEqual, emptyEq, EQ_PROFILE_VERSION, type EqSection, hasSection, removeSection, sectionBands, sectionEnabled, sectionSet, setSectionEnabled, withSectionBands } from "../../lib/chain";
import { freeBandFreq, profileAutoPreampDb } from "../../lib/eqmath";
import { errorText, stash } from "../shared";
import type { EqEdit } from "../types";

export const eqMethods = {
  /** The EQ as shown: the drag draft, else the daemon's. */
  eq(): EqProfile | null {
    const cfg = this.state.config;
    if (cfg && !cfg.chain.eq && !this.state.eqDraft) return this.state.eqOff ?? emptyEq(cfg.active_preset ?? "");
    return this.state.eqDraft ?? cfg?.chain.eq ?? null;
  },

  /** Whether the EQ is on in the engine's config. */
  eqOn(): boolean {
    return !!this.state.config?.chain.eq;
  },

  graphRate(): number {
    return this.state.status?.graph_rate || this.state.config?.rate.default_rate || 48000;
  },

  /** Apply global auto preamp across combined L/R responses when it is on. */
  withAutoPreamp(eq: EqProfile | null): EqProfile | null {
    if (!eq || !this.state.autoPreamp) return eq;
    const fs = this.graphRate();
    const preamp_db = Math.floor(profileAutoPreampDb(eq, fs) * 10) / 10 || 0;
    return { ...eq, version: EQ_PROFILE_VERSION, preamp_db };
  },

  /** Let the composed pending edits through to the queue. */
  flushEq() {
    const fn = this.eqPending;
    this.eqPending = null;
    if (!fn) return;
    void this.queue.latest<EqEdit>(
      "eq",
      fn,
      (f) => this.runEq(f),
      (older, newer) => (eq) => newer(older(eq)),
    );
  },

  /** More EQ edits are on their way: leave the draft up. */
  eqBusy(): boolean {
    return this.eqDragging || this.eqPending !== null || this.queue.waiting("eq") > 0;
  },

  /** Queued job: apply `fn` to the daemon's EQ as it is now. */
  async runEq(fn: EqEdit) {
    try {
      const cfg = await this.freshConfig();
      const eq = this.withAutoPreamp(fn(cfg.chain.eq ?? null));
      await this.call("set_eq", eq);
      if (this.eqBusy()) return;
      await this.refreshConfig();
      if (this.eqBusy()) return;
      const echoed = this.state.config?.chain.eq ?? null;
      if ((eq?.left && !echoed?.left) || (eq?.right && !echoed?.right)) {
        this.set({ caps: { ...this.state.caps, perChannel: false }, eqMode: "linked" });
        this.toast("This engine version cannot set the channels separately yet.", "error");
      }
      this.setStageError("eq", null);
      this.set({ eqDraft: null });
    } catch (e) {
      this.toast(errorText(e), "error");
      this.setStageError("eq", errorText(e));
      if (this.eqBusy()) return;
      this.set({ eqDraft: null });
      await this.refreshConfig().catch(() => undefined);
    }
  },

  syncHistory() {
    this.set({ canUndo: this.history.canUndo, canRedo: this.history.canRedo });
  },

  /**
   * One EQ edit. The draft shows it at once (applied to what is shown); the
   * daemon gets it when its turn in the queue comes, applied to the EQ the
   * daemon holds then. `drag` sends at most ~25 times a second.
   */
  editEq(fn: EqEdit, mode: "commit" | "drag" = "commit", record = mode === "commit") {
    if (record) {
      this.history.record(this.eq());
      this.syncHistory();
    }
    const shown = this.withAutoPreamp(fn(this.eq()));
    // Off: edits stay here (and in local storage) until the power button.
    if (!this.eqOn() && !this.eqPowering && !this.state.eqDraft) {
      if (shown) {
        stash("eq", shown);
        this.set({ eqOff: shown });
      }
      return;
    }
    this.set({ eqDraft: shown });
    const prev = this.eqPending;
    this.eqPending = prev ? (eq) => fn(prev(eq)) : fn;
    this.eqThrottle.push(true);
    if (mode === "commit") {
      this.eqDragging = false;
      this.eqThrottle.flush();
    }
  },

  /** Commit a whole EQ (records undo unless `record` is false). */
  commitEq(next: EqProfile | null, record = true) {
    this.editEq(() => next, "commit", record);
  },

  /** Start a drag: one undo step for the whole gesture. */
  beginEqDrag() {
    this.history.record(this.eq());
    this.syncHistory();
    this.eqDragging = true;
  },

  /** Release: the final value always goes out. */
  endEqDrag() {
    if (!this.eqDragging) return;
    this.eqDragging = false;
    if (this.eqThrottle.pending) {
      this.eqThrottle.flush();
      return;
    }
    // Everything was sent while dragging (so no echo cleared the draft): settle now.
    void this.queue.run(async () => {
      if (this.eqBusy() || !this.state.eqDraft) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.eqBusy()) this.set({ eqDraft: null });
    });
  },

  /** The section currently being edited. */
  editedSet() {
    return sectionSet(this.eq(), this.state.eqMode);
  },

  /** Edit the bands of the selected section. */
  editBands(fn: (bands: Band[]) => Band[], mode: "commit" | "drag" = "commit") {
    const section = this.state.eqMode;
    const fallback = this.state.config?.active_preset ?? "";
    this.editEq((cur) => {
      const eq = cur ?? emptyEq(fallback);
      return withSectionBands(eq, section, fn(sectionBands(eq, section)));
    }, mode);
  },

  updateBand(i: number, patch: Partial<Band>, mode: "commit" | "drag" = "commit") {
    this.editBands((bands) => bands.map((b, j) => (j === i ? { ...b, ...patch } : b)), mode);
  },

  addBand(band: Partial<Band> = {}) {
    this.editBands((bands) => [...bands, { kind: "peaking" as const, freq_hz: freeBandFreq(bands), gain_db: 0, q: 1, enabled: true, ...band }]);
    this.set({ selectedBand: this.editedSet().bands.length - 1 });
  },

  deleteBand(i: number) {
    this.editBands((bands) => bands.filter((_, j) => j !== i));
    const n = this.editedSet().bands.length;
    const sel = this.state.selectedBand;
    this.set({ selectedBand: sel > i ? sel - 1 : sel === i ? Math.min(i, n - 1) : sel });
  },

  selectBand(i: number) {
    this.set({ selectedBand: i });
  },

  setManualPreamp(db: number) {
    this.set({ autoPreamp: false });
    this.editEq((cur) => ({ ...(cur ?? emptyEq()), version: EQ_PROFILE_VERSION, preamp_db: db }));
  },

  setAutoPreamp(on: boolean) {
    this.set({ autoPreamp: on });
    if (on) this.editEq((eq) => eq, "commit", false);
  },

  setEqSection(section: EqSection) {
    const eq = this.eq();
    if (this.state.caps.perChannel === false && section !== "linked") {
      this.toast("This engine version cannot set the channels separately yet.", "error");
      return;
    }
    if (section !== "linked" && eq && !hasSection(eq, section)) {
      this.addSection(section);
      return;
    }
    const bands = sectionBands(eq, section).length;
    this.set({
      eqMode: section,
      selectedBand: bands > 0 ? Math.min(Math.max(0, this.state.selectedBand), bands - 1) : -1,
    });
  },

  addSection(section: "left" | "right") {
    if (this.state.caps.perChannel === false) {
      this.toast("This engine version cannot set the channels separately yet.", "error");
      return;
    }
    const fallback = this.state.config?.active_preset ?? "";
    this.editEq((cur) => addSection(cur ?? emptyEq(fallback), section));
    this.set({ eqMode: section, selectedBand: -1 });
  },

  toggleSectionEnabled(section: EqSection) {
    const eq = this.eq();
    if (!eq || !hasSection(eq, section)) return;
    this.editEq((cur) => (cur ? setSectionEnabled(cur, section, !sectionEnabled(cur, section)) : cur));
  },

  clearSection(section: EqSection) {
    const eq = this.eq();
    if (!eq || !hasSection(eq, section)) return;
    this.editEq((cur) => (cur ? clearSection(cur, section) : cur));
    if (this.state.eqMode === section) this.set({ selectedBand: -1 });
  },

  removeSection(section: "left" | "right") {
    const eq = this.eq();
    if (!eq || !hasSection(eq, section)) return;
    this.editEq((cur) => (cur ? removeSection(cur, section) : cur));
    if (this.state.eqMode === section) {
      const bands = sectionBands(eq, "linked").length;
      this.set({ eqMode: "linked", selectedBand: bands > 0 ? 0 : -1 });
    }
  },

  undo() {
    const prev = this.history.undo(this.eq());
    if (prev === null && !this.history.canRedo) return;
    this.syncHistory();
    this.commitEq(prev, false);
  },

  redo() {
    if (!this.history.canRedo) return;
    const next = this.history.redo(this.eq());
    this.syncHistory();
    this.commitEq(next, false);
  },

  /** Replace the EQ with a ParametricEQ.txt (the EQ header's Import). */
  importApoToEq(text: string, fileName: string) {
    try {
      const { profile, warnings } = parseApo(text, presetNameFromFile(fileName));
      if (profile.bands.length === 0) {
        this.toast(`No filters found in ${fileName}.`, "error");
        return;
      }
      const keepPreamp = profile.preamp_db !== 0;
      if (keepPreamp) this.set({ autoPreamp: false });
      this.commitEq(profile);
      this.set({ eqMode: "linked", selectedBand: 0, view: "eq" });
      this.toast(`Imported ${profile.bands.length} filters from ${fileName}` + (warnings.length ? ` (${warnings.length} lines skipped)` : ""));
    } catch (e) {
      this.toast(`Could not read ${fileName}. ${errorText(e)}`, "error");
    }
  },

  exportApoText(): string {
    return toApo(this.eq() ?? emptyEq());
  },

  async copyApo() {
    try {
      await this.transport.copyText(this.exportApoText());
      this.toast(`Copied ${this.eq()?.bands.length ?? 0} filters as ParametricEQ.txt`);
    } catch {
      this.toast("Copying is blocked here.", "error");
    }
  },

  eqEnabled(): boolean {
    return !!this.state.config?.chain.eq;
  },

  setEqEnabled(on: boolean) {
    const fallback = this.state.config?.active_preset ?? "";
    if (!on) {
      this.editEq((cur) => {
        if (cur) {
          stash("eq", cur);
          this.set({ eqOff: cur });
        }
        return null;
      });
    } else {
      this.eqPowering = true;
      try {
        this.editEq((cur) => cur ?? stash<EqProfile>("eq") ?? emptyEq(fallback));
      } finally {
        this.eqPowering = false;
      }
    }
  },

  isDirty(): boolean {
    return this.presetModified();
  },

  /** For tests: whether the current EQ equals the daemon's. */
  eqInSync(): boolean {
    return deepEqual(this.eq(), this.state.config?.chain.eq ?? null);
  }
} satisfies ThisType<AppStore>;

export type EqSlice = typeof eqMethods;

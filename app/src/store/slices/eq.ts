// The EQ: drafts, throttled edits, undo history, sections, APO import and export.
// Edits go to the EQ page's target (`eqTarget`): the main output's EQ here, a
// follower's own EQ through ./outputEq. Controls that only exist for the main
// output (power, presets, compare) call the main paths by name.

import type { AppStore } from "../store";
import type { Band, EqProfile } from "../../api/types";
import { parseApo, presetNameFromFile, toApo } from "../../lib/eq/apo";
import { addSection, bandCount, clearSection, deepEqual, emptyEq, EQ_PROFILE_VERSION, type EqSection, hasSection, removeSection, sectionBands, sectionEnabled, sectionSet, setSectionEnabled, withSectionBands } from "../../lib/chain";
import { freeBandFreq, profileAutoPreampDb } from "../../lib/eq/eqmath";
import { History } from "../../lib/eq/history";
import { type Throttle, throttleLatest } from "../../lib/throttle";
import { EQ_INTERVAL_MS, errorText, stash } from "../shared";
import type { EqEdit } from "../types";

export class EqGestureState {
  readonly history = new History<EqProfile | null>(100);
  readonly throttle: Throttle<true>;
  /** EQ edits made since the throttle last let them through, composed. */
  pending: EqEdit | null = null;
  dragging = false;
  powering = false;

  constructor(store: AppStore) {
    this.throttle = throttleLatest(() => store.flushEq(), EQ_INTERVAL_MS);
  }
}

export const eqMethods = {
  /** The targeted EQ as shown: the drag draft, else the daemon's. */
  eq(): EqProfile | null {
    const target = this.state.eqTarget;
    return target === null ? this.mainEqShown() : this.outputEqShown(target);
  },

  /** The main output's EQ as shown, whatever the target. */
  mainEqShown(): EqProfile | null {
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
    const fn = this.eqGestures.pending;
    this.eqGestures.pending = null;
    if (!fn) return;
    void this.queue.latest<EqEdit>(
      "eq",
      fn,
      (f) => this.runEq(f),
      (older, newer) => (eq) => newer(older(eq)),
    );
  },

  flushEqThrottle() {
    const { throttle } = this.eqGestures;
    if (throttle.pending) throttle.flush();
  },

  eqThrottlePending(): boolean {
    return this.eqGestures.throttle.pending;
  },

  /** More EQ edits are on their way: leave the draft up. */
  eqBusy(): boolean {
    return this.eqGestures.dragging || this.eqGestures.pending !== null || this.queue.waiting("eq") > 0;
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
    const history = this.eqHistoryOf(this.state.eqTarget);
    this.set({ canUndo: history.canUndo, canRedo: history.canRedo });
  },

  resetEqAfterPresetLoad() {
    this.eqGestures.history.clear();
    this.syncHistory();
    this.set({ selectedBand: 0, eqDraft: null });
  },

  /**
   * One EQ edit of the target. The draft shows it at once (applied to what
   * is shown); the daemon gets it when its turn in the queue comes, applied
   * to the EQ the daemon holds then. `drag` sends at most ~25 times a
   * second. A drag's moves only reach the target it began on.
   */
  editEq(fn: EqEdit, mode: "commit" | "drag" = "commit", record = mode === "commit") {
    const target = this.state.eqTarget;
    // A drag's moves and its closing value belong to the target it began on.
    if ((mode === "drag" || !record) && this.eqDragTarget !== undefined && this.eqDragTarget !== target) return;
    if (target !== null) {
      this.editOutputEq(target, fn, mode, record);
      return;
    }
    this.editMainEq(fn, mode, record);
  },

  /** One edit of the main output's EQ, whatever the target. */
  editMainEq(fn: EqEdit, mode: "commit" | "drag" = "commit", record = mode === "commit") {
    const gestures = this.eqGestures;
    if (record) {
      gestures.history.record(this.mainEqShown());
      this.syncHistory();
    }
    const shown = this.withAutoPreamp(fn(this.mainEqShown()));
    // Off: edits stay here (and in local storage) until the power button.
    if (!this.eqOn() && !gestures.powering && !this.state.eqDraft) {
      if (shown) {
        stash("eq", shown);
        this.set({ eqOff: shown });
      }
      return;
    }
    this.set({ eqDraft: shown });
    const prev = gestures.pending;
    gestures.pending = prev ? (eq) => fn(prev(eq)) : fn;
    gestures.throttle.push(true);
    if (mode === "commit") {
      gestures.dragging = false;
      gestures.throttle.flush();
    }
  },

  /** Commit a whole EQ (records undo unless `record` is false). */
  commitEq(next: EqProfile | null, record = true) {
    this.editEq(() => next, "commit", record);
  },

  /** Start a drag on the target: one undo step for the whole gesture. */
  beginEqDrag() {
    const target = this.state.eqTarget;
    this.eqDragTarget = target;
    if (target !== null) {
      if (!this.eqEditable(target)) return;
      // Bound now, before the first move: the profile, revision and mode
      // shown at pointer-down. A read during the drag does not move it.
      if (!this.outputEqBase(target)) return;
      const g = this.outputEqGesture(target);
      g.halted = false;
      g.history.record(this.eq());
      this.syncHistory();
      g.dragging = true;
      return;
    }
    this.eqGestures.history.record(this.eq());
    this.syncHistory();
    this.eqGestures.dragging = true;
  },

  /** Release: the final value always goes out, to the target the drag began on. */
  endEqDrag() {
    const target = this.eqDragTarget !== undefined ? this.eqDragTarget : this.state.eqTarget;
    this.eqDragTarget = undefined;
    this.endEqDragOn(target);
  },

  endEqDragOn(target: string | null) {
    if (target !== null) {
      this.endOutputEqDrag(target);
      return;
    }
    const gestures = this.eqGestures;
    if (!gestures.dragging) return;
    gestures.dragging = false;
    if (gestures.throttle.pending) {
      gestures.throttle.flush();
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
    if (!this.eqEditable()) return;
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
    if (!this.eqEditable()) return;
    this.editBands((bands) => [...bands, { kind: "peaking" as const, freq_hz: freeBandFreq(bands), gain_db: 0, q: 1, enabled: true, ...band }]);
    this.set({ selectedBand: this.editedSet().bands.length - 1 });
  },

  deleteBand(i: number) {
    if (!this.eqEditable()) return;
    this.editBands((bands) => bands.filter((_, j) => j !== i));
    const n = this.editedSet().bands.length;
    const sel = this.state.selectedBand;
    this.set({ selectedBand: sel > i ? sel - 1 : sel === i ? Math.min(i, n - 1) : sel });
  },

  selectBand(i: number) {
    this.set({ selectedBand: i });
  },

  setManualPreamp(db: number) {
    if (!this.eqEditable()) return;
    this.set({ autoPreamp: false });
    this.editEq((cur) => ({ ...(cur ?? emptyEq()), version: EQ_PROFILE_VERSION, preamp_db: db }));
  },

  setAutoPreamp(on: boolean) {
    this.set({ autoPreamp: on });
    // Applied to the target only: a follower's page never re-sends the main EQ.
    if (on && this.eqEditable()) this.editEq((eq) => eq, "commit", false);
  },

  setEqSection(section: EqSection) {
    const eq = this.eq();
    if (this.state.caps.perChannel === false && section !== "linked") {
      this.toast("This engine version cannot set the channels separately yet.", "error");
      return;
    }
    if (section !== "linked" && eq && !hasSection(eq, section)) {
      if (this.eqEditable()) this.addSection(section);
      return;
    }
    const bands = sectionBands(eq, section).length;
    this.set({
      eqMode: section,
      selectedBand: bands > 0 ? Math.min(Math.max(0, this.state.selectedBand), bands - 1) : -1,
    });
  },

  addSection(section: "left" | "right") {
    if (!this.eqEditable()) return;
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
    if (!eq || !hasSection(eq, section) || !this.eqEditable()) return;
    this.editEq((cur) => (cur ? setSectionEnabled(cur, section, !sectionEnabled(cur, section)) : cur));
  },

  clearSection(section: EqSection) {
    const eq = this.eq();
    if (!eq || !hasSection(eq, section) || !this.eqEditable()) return;
    this.editEq((cur) => (cur ? clearSection(cur, section) : cur));
    if (this.state.eqMode === section) this.set({ selectedBand: -1 });
  },

  removeSection(section: "left" | "right") {
    const eq = this.eq();
    if (!eq || !hasSection(eq, section) || !this.eqEditable()) return;
    this.editEq((cur) => (cur ? removeSection(cur, section) : cur));
    if (this.state.eqMode === section) {
      const bands = sectionBands(eq, "linked").length;
      this.set({ eqMode: "linked", selectedBand: bands > 0 ? 0 : -1 });
    }
  },

  /** Undo on the target (each target keeps its own history). */
  undo() {
    const target = this.state.eqTarget;
    if (!this.eqEditable(target)) return;
    const history = this.eqHistoryOf(target);
    const prev = history.undo(this.eq());
    if (prev === null && !history.canRedo) return;
    this.syncHistory();
    this.commitEqTo(target, prev);
  },

  /** Commit a whole EQ to one target, without an undo step (undo and redo). */
  commitEqTo(target: string | null, next: EqProfile | null) {
    if (target === null) this.editMainEq(() => next, "commit", false);
    else this.editOutputEq(target, () => next, "commit", false);
  },

  redo() {
    const target = this.state.eqTarget;
    if (!this.eqEditable(target)) return;
    const history = this.eqHistoryOf(target);
    if (!history.canRedo) return;
    const next = history.redo(this.eq());
    this.syncHistory();
    this.commitEqTo(target, next);
  },

  /**
   * Replace an EQ with a ParametricEQ.txt: the target's (the EQ header's
   * Import), or the main output's (`null`, the preset menu's fallback).
   */
  importApoToEq(text: string, fileName: string, to?: string | null) {
    const target = to === undefined ? this.state.eqTarget : to;
    if (target !== null && !this.eqEditable(target)) {
      this.toast(this.eqLockedReason(target) ?? "This device's EQ cannot be edited now.", "error");
      return;
    }
    try {
      const { profile, warnings } = parseApo(text, presetNameFromFile(fileName));
      const count = bandCount(profile);
      if (!count && !profile.tone) {
        this.toast(`No filters found in ${fileName}.`, "error");
        return;
      }
      const keepPreamp = profile.preamp_db !== 0;
      if (keepPreamp) this.set({ autoPreamp: false });
      if (target === null) this.editMainEq(() => profile);
      else this.editOutputEq(target, () => profile);
      this.showImportedEq(target);
      const filters = count ? `${count} filter${count === 1 ? "" : "s"}` : "tone controls";
      this.toast(`Imported ${filters} from ${fileName}` + (warnings.length ? ` (${warnings.length} lines skipped)` : ""));
    } catch (e) {
      this.toast(`Could not read ${fileName}. ${errorText(e)}`, "error");
    }
  },

  showImportedEq(target: string | null) {
    this.setEqTarget(target);
    const eq = this.eq();
    const sections: EqSection[] = ["linked", "left", "right"];
    const populated = sections.find((section) => sectionBands(eq, section).length > 0);
    this.set({ eqMode: populated ?? "linked", selectedBand: populated ? 0 : -1, view: "eq" });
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

  /** The main output's EQ power (the sidebar's and the main EQ page's). */
  setEqEnabled(on: boolean) {
    const fallback = this.state.config?.active_preset ?? "";
    if (!on) {
      this.editMainEq((cur) => {
        if (cur) {
          stash("eq", cur);
          this.set({ eqOff: cur });
        }
        return null;
      });
    } else {
      this.eqGestures.powering = true;
      try {
        this.editMainEq((cur) => cur ?? stash<EqProfile>("eq") ?? emptyEq(fallback));
      } finally {
        this.eqGestures.powering = false;
      }
    }
  },

  isDirty(): boolean {
    return this.presetModified();
  },

  /** For tests: whether the main EQ shown equals the daemon's. */
  eqInSync(): boolean {
    return deepEqual(this.mainEqShown(), this.state.config?.chain.eq ?? null);
  }
} satisfies ThisType<AppStore>;

export type EqSlice = typeof eqMethods;

// Per-device EQ: the EQ page's target (the main output or one follower) and
// the follower's EQ ownership (`get_output_eq`, `set_output_eq`).
//
// A follower is addressed by its daemon-issued `output_id`, never by its ALSA
// name, so a replug that renames a DAC keeps its edits on it and two renamed
// DACs cannot swap them. Every write carries the revision the edit was based
// on; a stale or missing target is refused by the daemon and the app shows
// that instead of trying again. A follower target never falls back to the
// main output on its own: its edits stop until the user picks a target.

import type { AppStore } from "../store";
import { ErrorCode, isUnknownMethod } from "../../api/transport";
import type { EqProfile, OutputEqEntry, OutputEqMode, OutputEqState, SetOutputEqParams } from "../../api/types";
import { emptyEq, hasSection, sectionBands } from "../../lib/chain";
import { History } from "../../lib/eq/history";
import { type Throttle, throttleLatest } from "../../lib/throttle";
import { EQ_INTERVAL_MS, errorText } from "../shared";
import type { EqEdit } from "../types";

/** The state a follower's queued changes build on: what the user saw, then each write the engine accepted. */
export interface OutputEqBase {
  revision: string;
  mode: OutputEqMode;
  profile: EqProfile | null;
}

/** One follower's EQ gesture: its own undo, throttle and pending edits. */
export class OutputEqGesture {
  readonly history = new History<EqProfile | null>(100);
  readonly throttle: Throttle<true>;
  pending: EqEdit | null = null;
  dragging = false;
  /** An edit of this gesture was refused: the rest of it is not sent. */
  halted = false;
  /** Bumped when queued edits stop applying (a refusal, a mode change, a reconnect). */
  gen = 0;
  /**
   * Set when the user acts on this follower while nothing is under way,
   * from the state shown then; moved on only by this window's accepted
   * writes, never by a read. Null while idle.
   */
  base: OutputEqBase | null = null;
  /** Its mode and profile as this window last knew them: a read that differs is a change made elsewhere. */
  seen: string | null = null;

  constructor(store: AppStore, id: string) {
    this.throttle = throttleLatest(() => store.flushOutputEq(id), EQ_INTERVAL_MS);
  }
}

const GONE_TEXT = "This device is no longer in the list, so its EQ was not changed.";
const STALE_TEXT = "This device's EQ changed elsewhere, so the change was not applied. Check it and try again.";
const NOT_OWN_TEXT = "This device no longer has its own EQ, so the change was not applied.";
const UPDATE_TEXT = "This engine cannot set an EQ per device. Update the engine to use it.";

/** Why a follower's EQ cannot be edited now, or null when it can. */
export function outputEqLockedReason(entry: OutputEqEntry | null | undefined, cap: boolean | null): string | null {
  if (cap === false) return UPDATE_TEXT;
  if (cap === null) return "Reading this device's EQ.";
  if (!entry) return "This device is no longer in the list. Pick another device or the main output.";
  switch (entry.mode) {
    case "own":
      return null;
    case "inherit":
      return "This device plays the main EQ. Choose Own to give it an EQ of its own.";
    case "off":
      return "This device plays no EQ. Choose Own to give it an EQ of its own.";
    case "custom":
      return "This device has changes of its own set outside this page. Make it its own to edit it here.";
  }
}

function entryKey(e: OutputEqEntry): string {
  return JSON.stringify([e.mode, e.profile]);
}

function outputEqParams(output_id: string, revision: string, mode: OutputEqMode, profile: EqProfile | null): SetOutputEqParams {
  // Own carries a whole profile; inherit and off carry none.
  return (mode === "own" ? { output_id, revision, mode, profile } : { output_id, revision, mode }) as SetOutputEqParams;
}

export const outputEqMethods = {
  /** The engine has per-device EQ and at least one follower has an ID. */
  outputEqKnown(): boolean {
    return this.state.outputEqCap === true && this.followers().some((f) => !!f.output_id);
  },

  outputEqEntry(id: string): OutputEqEntry | null {
    return this.state.outputEq?.followers.find((f) => f.output_id === id) ?? null;
  },

  /**
   * A follower's EQ as shown: its draft, else the state a gesture under way
   * is bound to (a read during it does not move what it edits), else what
   * the engine resolved.
   */
  outputEqShown(id: string): EqProfile | null {
    const drafts = this.state.outputEqDrafts;
    if (id in drafts) return drafts[id];
    const base = this.outputEqGestures.get(id)?.base;
    if (base) return base.profile;
    return this.outputEqEntry(id)?.profile ?? null;
  },

  /** Whether edits of this target go through (the main output's always do). */
  eqEditable(of?: string | null): boolean {
    const target = of === undefined ? this.state.eqTarget : of;
    if (target === null) return true;
    return this.state.outputEqCap === true && this.outputEqEntry(target)?.mode === "own";
  },

  /** Why the targeted EQ cannot be edited, or null. */
  eqLockedReason(of?: string | null): string | null {
    const target = of === undefined ? this.state.eqTarget : of;
    if (target === null) return null;
    return outputEqLockedReason(this.outputEqEntry(target), this.state.outputEqCap);
  },

  outputEqGesture(id: string): OutputEqGesture {
    let g = this.outputEqGestures.get(id);
    if (!g) {
      g = new OutputEqGesture(this, id);
      this.outputEqGestures.set(id, g);
    }
    return g;
  },

  /** The undo history of a target. */
  eqHistoryOf(target: string | null): History<EqProfile | null> {
    return target === null ? this.eqGestures.history : this.outputEqGesture(target).history;
  },

  /**
   * Edit another target's EQ. A drag in progress ends on the target it
   * began on; its later moves are dropped, so they cannot reach the new one.
   */
  setEqTarget(target: string | null) {
    if (target === this.state.eqTarget) return;
    const bound = this.eqDragTarget;
    if (bound !== undefined) {
      this.endEqDragOn(bound);
      this.eqDragTarget = bound;
    }
    const eq = target === null ? this.mainEqShown() : this.outputEqShown(target);
    const mode = this.state.eqMode;
    const section = mode === "linked" || hasSection(eq, mode) ? mode : "linked";
    const bands = sectionBands(eq, section).length;
    this.set({ eqTarget: target, eqMode: section, selectedBand: bands > 0 ? Math.min(Math.max(0, this.state.selectedBand), bands - 1) : -1 });
    this.syncHistory();
    if (target !== null) void this.refreshOutputEq();
  },

  /** Open the EQ page on a follower (its card's EQ button). */
  openOutputEq(id: string) {
    this.setEqTarget(id);
    this.setView("eq");
  },

  /** Read the followers' EQ again (one read at a time; a request during one reads once more after it). */
  refreshOutputEq(): Promise<void> {
    if (this.state.outputEqCap === false) return Promise.resolve();
    if (this.outputEqRefresh) {
      this.outputEqRefreshAgain = true;
      return this.outputEqRefresh;
    }
    const run = async () => {
      try {
        do {
          this.outputEqRefreshAgain = false;
          const seq = ++this.outputEqSeq;
          const epoch = this.state.connEpoch;
          try {
            const state = await this.call<OutputEqState>("get_output_eq");
            if (epoch === this.state.connEpoch) this.applyOutputEq(state, seq);
          } catch (e) {
            if (isUnknownMethod(e)) {
              this.set({ outputEqCap: false, outputEq: null });
              return;
            }
          }
        } while (this.outputEqRefreshAgain);
      } finally {
        this.outputEqRefresh = null;
      }
    };
    this.outputEqRefresh = run();
    return this.outputEqRefresh;
  },

  /**
   * Hold an answer unless one sent later was applied already. A follower
   * whose EQ changed elsewhere while this window had nothing under way for
   * it loses its undo history: undo must not write over that change.
   */
  applyOutputEq(state: OutputEqState, seq: number) {
    if (seq < this.outputEqApplied) return;
    this.outputEqApplied = seq;
    let historyChanged = false;
    for (const e of state.followers) {
      const g = this.outputEqGestures.get(e.output_id);
      if (!g) continue;
      const key = entryKey(e);
      if (g.seen !== null && g.seen !== key && g.base === null && (g.history.canUndo || g.history.canRedo)) {
        g.history.clear();
        historyChanged = true;
      }
      if (g.base === null) g.seen = key;
    }
    this.set({ outputEq: state, outputEqCap: true });
    if (historyChanged) this.syncHistory();
  },

  /** The state a change to `id` builds on: the gesture's, else the one shown now. */
  outputEqBase(id: string): OutputEqBase | null {
    const g = this.outputEqGesture(id);
    if (g.base) return g.base;
    const held = this.state.outputEq;
    const entry = held?.followers.find((f) => f.output_id === id);
    if (!held || !entry) return null;
    g.base = { revision: held.revision, mode: entry.mode, profile: entry.profile ? structuredClone(entry.profile) : null };
    g.seen = entryKey(entry);
    return g.base;
  },

  /** An accepted write: the next queued change builds on what the engine returned. */
  outputEqAccepted(id: string, reply: OutputEqState, seq: number) {
    const g = this.outputEqGesture(id);
    const entry = reply.followers.find((f) => f.output_id === id);
    g.base = entry ? { revision: reply.revision, mode: entry.mode, profile: entry.profile ? structuredClone(entry.profile) : null } : null;
    if (entry) g.seen = entryKey(entry);
    this.applyOutputEq(reply, seq);
    this.setOutputEqError(id, null);
    this.settleOutputEq(id);
  },

  /**
   * Nothing more under way for `id`: drop its draft and its base. The
   * latest read is checked against the last state this window wrote or
   * saw: a change made elsewhere meanwhile (read while the gesture held
   * its base, or before this window's own answer) ends the undo history.
   */
  settleOutputEq(id: string) {
    if (this.outputEqBusy(id)) return;
    this.dropOutputEqDraft(id);
    const g = this.outputEqGesture(id);
    g.base = null;
    const entry = this.outputEqEntry(id);
    const key = entry ? entryKey(entry) : null;
    if (g.seen !== null && key !== g.seen && (g.history.canUndo || g.history.canRedo)) {
      g.history.clear();
      this.syncHistory();
    }
    g.seen = key;
  },

  /** After a config change: read the followers' EQ when a page shows it. */
  outputEqAfterConfig() {
    const s = this.state;
    if (s.outputEqCap === false || this.opts.secondary) return;
    if (!this.followers().some((f) => !!f.output_id)) {
      if (s.outputEq && s.outputEq.followers.length > 0) void this.refreshOutputEq();
      return;
    }
    if (s.outputEq === null || s.eqTarget !== null || s.view === "eq" || s.view === "device") void this.refreshOutputEq();
  },

  /** A new connection: the revision, the held state and the undo history belong to the old one. */
  resetOutputEq() {
    for (const g of this.outputEqGestures.values()) {
      g.gen++;
      g.pending = null;
      g.throttle.cancel();
      g.dragging = false;
      g.halted = false;
      g.base = null;
      g.seen = null;
      g.history.clear();
    }
    this.set({ outputEq: null, outputEqCap: null, outputEqDrafts: {}, outputEqErrors: {} });
    this.syncHistory();
  },

  setOutputEqError(id: string, text: string | null) {
    const cur = this.state.outputEqErrors;
    if (text === null) {
      if (!(id in cur)) return;
      const { [id]: _gone, ...rest } = cur;
      void _gone;
      this.set({ outputEqErrors: rest });
    } else this.set({ outputEqErrors: { ...cur, [id]: text } });
  },

  dropOutputEqDraft(id: string) {
    if (!(id in this.state.outputEqDrafts)) return;
    const { [id]: _gone, ...rest } = this.state.outputEqDrafts;
    void _gone;
    this.set({ outputEqDrafts: rest });
  },

  outputEqBusy(id: string): boolean {
    const g = this.outputEqGestures.get(id);
    return !!g && (g.dragging || g.pending !== null || this.queue.waiting(`output-eq:${id}`) > 0);
  },

  /**
   * One edit of a follower's own EQ: the draft shows it now, the engine
   * gets it in its turn, applied to the state the user saw (moved on only
   * by this window's accepted writes) and guarded by that state's revision.
   */
  editOutputEq(id: string, fn: EqEdit, mode: "commit" | "drag" = "commit", record = mode === "commit") {
    if (!this.eqEditable(id)) {
      if (mode === "commit" && record) this.toast(this.eqLockedReason(id) ?? NOT_OWN_TEXT, "error");
      return;
    }
    const g = this.outputEqGesture(id);
    if (g.halted) {
      if (mode === "drag" || !record) return;
      g.halted = false;
    }
    if (!this.outputEqBase(id)) return;
    const before = this.outputEqShown(id);
    const shown = this.withAutoPreamp(fn(before));
    // An own EQ is always a whole profile.
    if (!shown) return;
    if (record) {
      g.history.record(before);
      this.syncHistory();
    }
    this.set({ outputEqDrafts: { ...this.state.outputEqDrafts, [id]: shown } });
    const prev = g.pending;
    g.pending = prev ? (eq) => fn(prev(eq)) : fn;
    g.throttle.push(true);
    if (mode === "commit") {
      g.dragging = false;
      g.throttle.flush();
    }
  },

  flushOutputEq(id: string) {
    const g = this.outputEqGesture(id);
    const fn = g.pending;
    g.pending = null;
    if (!fn) return;
    void this.queue.latest<{ fn: EqEdit; gen: number }>(
      `output-eq:${id}`,
      { fn, gen: g.gen },
      (v) => this.runOutputEq(id, v.fn, v.gen),
      (older, newer) => (older.gen === newer.gen ? { gen: newer.gen, fn: (eq) => newer.fn(older.fn(eq)) } : newer),
    );
  },

  /** Queued job: send one own-EQ edit, applied to the gesture's base and guarded by its revision. */
  async runOutputEq(id: string, fn: EqEdit, gen: number) {
    const g = this.outputEqGesture(id);
    if (gen !== g.gen) return;
    const epoch = this.state.connEpoch;
    try {
      const base = g.base;
      if (!base) throw new Error(GONE_TEXT);
      if (base.mode !== "own") throw new Error(NOT_OWN_TEXT);
      const next = this.withAutoPreamp(fn(base.profile ? structuredClone(base.profile) : null));
      if (!next) {
        this.settleOutputEq(id);
        return;
      }
      const seq = ++this.outputEqSeq;
      const reply = await this.call<OutputEqState>("set_output_eq", outputEqParams(id, base.revision, "own", next));
      if (epoch !== this.state.connEpoch) return;
      this.outputEqAccepted(id, reply, seq);
    } catch (e) {
      if (epoch === this.state.connEpoch) await this.outputEqFailed(id, e);
    }
  },

  /**
   * A refused change: say why, drop the draft and every edit queued after
   * it (the rest of a drag too), and read the target again. Nothing is
   * resent: the user decides on the state now shown.
   */
  async outputEqFailed(id: string, e: unknown) {
    const g = this.outputEqGesture(id);
    g.gen++;
    g.pending = null;
    g.throttle.cancel();
    if (g.dragging) g.halted = true;
    // Undo steps were recorded against a state the engine did not keep.
    g.base = null;
    g.seen = null;
    g.history.clear();
    this.syncHistory();
    const stale = typeof e === "object" && e !== null && (e as { code?: unknown }).code === ErrorCode.STALE_REVISION;
    const unknown = isUnknownMethod(e);
    this.setOutputEqError(id, stale ? STALE_TEXT : unknown ? UPDATE_TEXT : errorText(e));
    this.dropOutputEqDraft(id);
    if (unknown) {
      this.set({ outputEqCap: false });
      return;
    }
    await this.refreshOutputEq();
  },

  /** A drag on a follower's EQ ended: the last value goes out, then the draft settles. */
  endOutputEqDrag(id: string) {
    const g = this.outputEqGesture(id);
    const halted = g.halted;
    g.halted = false;
    if (!g.dragging) return;
    g.dragging = false;
    if (halted) return;
    if (g.throttle.pending) {
      g.throttle.flush();
      return;
    }
    void this.queue.run(async () => {
      if (this.outputEqBusy(id)) return;
      if (id in this.state.outputEqDrafts) await this.refreshOutputEq();
      this.settleOutputEq(id);
    });
  },

  /**
   * Inherit the main EQ, play none, or keep an own copy. Own starts from
   * what the device plays now (or the main EQ when it plays none) and stays
   * independent of the main EQ from then on, even while they are equal.
   * Custom (changes set outside this page) cannot be chosen, only left.
   */
  setOutputEqMode(id: string, mode: OutputEqMode) {
    if (mode === "custom" || this.state.outputEqCap !== true) return;
    const entry = this.outputEqEntry(id);
    if (!entry || entry.mode === mode) return;
    // Bound to the state shown now (or the one this window's queued writes lead to).
    const shown = this.outputEqShown(id);
    if (!this.outputEqBase(id)) return;
    const g = this.outputEqGesture(id);
    // Edits made in the old mode do not carry over, and neither does undo.
    g.gen++;
    g.pending = null;
    g.throttle.cancel();
    g.dragging = false;
    g.halted = false;
    g.history.clear();
    if (this.eqDragTarget === id) this.eqDragTarget = undefined;
    this.syncHistory();
    this.dropOutputEqDraft(id);
    const seed = mode === "own" ? structuredClone(shown ?? this.state.config?.chain.eq ?? emptyEq(this.state.config?.active_preset ?? "")) : null;
    const gen = g.gen;
    void this.queue.run(() => this.runOutputEqMode(id, mode, seed, gen));
  },

  async runOutputEqMode(id: string, mode: OutputEqMode, seed: EqProfile | null, gen: number) {
    const g = this.outputEqGesture(id);
    if (gen !== g.gen) return;
    const epoch = this.state.connEpoch;
    try {
      const base = g.base;
      if (!base) throw new Error(GONE_TEXT);
      const seq = ++this.outputEqSeq;
      const reply = await this.call<OutputEqState>("set_output_eq", outputEqParams(id, base.revision, mode, seed));
      if (epoch !== this.state.connEpoch) return;
      this.outputEqAccepted(id, reply, seq);
    } catch (e) {
      if (epoch === this.state.connEpoch) await this.outputEqFailed(id, e);
    }
  },
} satisfies ThisType<AppStore>;

export type OutputEqSlice = typeof outputEqMethods;

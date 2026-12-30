// The upsampler: coalesced edits, builds and their outcome, presets and custom designs, rate targets.

import type { AppStore } from "../store";
import { DaemonError, ErrorCode, isUnknownMethod } from "../../api/transport";
import type { DesignCheck, FilterDesign, FilterPreset, RateTarget, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse } from "../../api/types";
import { defaultDesign, patchUpsampler, RECOMMENDED_PRESET } from "../../lib/upsampling/filterDesign";
import { resolveRateRatio, type RateKind } from "../../lib/upsampling/upsamplerRate";
import { isTunable, resizeRows, stageCountFor } from "../../lib/upsampling/tunableCascade";
import { RECOMMENDED_TARGET, recommendedUpsampler } from "../../lib/upsampling/upsamplerRecommended";
import { errorText, stash } from "../shared";
import type { AppState, UpsamplerPatch } from "../types";

/** Reads behind a timed-out `set_upsampler` (each with the build timeout)
 *  before its outcome is left to later config updates. */
const UPS_OUTCOME_WAITS = 3;

function sameUpsampler(a: UpsamplerConfig, b: UpsamplerConfig): boolean {
  return stableJson(a) === stableJson(b);
}

function stableJson(v: unknown): string {
  return JSON.stringify(v, (_, x: unknown) =>
    x && typeof x === "object" && !Array.isArray(x)
      ? Object.fromEntries(Object.entries(x as Record<string, unknown>).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)))
      : x,
  );
}

/** A queued upsampler edit, with the results of every edit folded into it. */
interface UpsEdit {
  fn: (cur: UpsamplerConfig) => UpsamplerConfig;
  okText?: string;
  results: { ok: boolean }[];
}

export const upsamplingMethods = {
  upsampler(): UpsamplerConfig | null {
    return this.state.config?.chain.upsampler ?? null;
  },

  /**
   * Queue an upsampler edit, applied to the daemon's upsampler when it runs.
   * A refusal is shown next to the controls (`upsamplerError`), not as a toast;
   * the next edit that goes through clears it. Edits made while one waits in
   * the queue (a build is out) are folded into it: only the latest is
   * designed, and every caller gets its outcome.
   */
  editUpsampler(fn: (cur: UpsamplerConfig) => UpsamplerConfig, okText?: string): Promise<boolean> {
    if (!this.upsampler()) return Promise.resolve(false);
    const result = { ok: false };
    const edit: UpsEdit = { fn, okText, results: [result] };
    return this.queue
      .latest("upsampler", edit, (e) => this.runUpsamplerEdit(e), (older, newer) => ({
        fn: (c) => newer.fn(older.fn(c)),
        okText: newer.okText ?? older.okText,
        results: [...older.results, ...newer.results],
      }))
      .then(() => result.ok);
  },

  async runUpsamplerEdit(edit: UpsEdit): Promise<void> {
    let ok = false;
    try {
      const cfg = await this.freshConfig();
      const outcome = await this.sendUpsampler(edit.fn(cfg.chain.upsampler), cfg.chain.upsampler);
      await this.refreshConfig();
      if (this.state.upsamplerError !== null) this.set({ upsamplerError: null });
      if (outcome === "applied") {
        if (edit.okText) this.toast(edit.okText);
        ok = true;
      }
    } catch (e) {
      this.set({ upsamplerError: errorText(e) });
      await this.refreshConfig().catch(() => undefined);
    } finally {
      for (const r of edit.results) r.ok = ok;
    }
  },

  /**
   * `set_upsampler`, shown as building while it is out (the engine designs the
   * filter before it answers). A call that timed out is never sent again (by
   * then it may undo a newer change): the engine answers a connection in
   * order, so a read sent behind it there (`afterUpsamplerBuild`) answers once
   * it is done, and the config then says how it went: the ask plays (applied),
   * something else than before plays (superseded by a later change), or what
   * played before still plays (refused; the reason went with the lost reply).
   * If even that read times out, the request stays unresolved and later config
   * updates settle it (`reconcileUps`).
   */
  async sendUpsampler(next: UpsamplerConfig, before: UpsamplerConfig): Promise<"applied" | "superseded"> {
    this.upsBusyStart();
    // A newer change settles what an unresolved older one left showing.
    this.upsUnresolved = null;
    try {
      try {
        await this.call("set_upsampler", next);
        return "applied";
      } catch (e) {
        if (!(e instanceof DaemonError && e.code === ErrorCode.TIMEOUT)) throw e;
      }
      for (let wait = 0; wait < UPS_OUTCOME_WAITS; wait++) {
        const building = this.state.upsBuilding;
        if (building && !building.waiting) this.set({ upsBuilding: { ...building, waiting: true } });
        let now: UpsamplerConfig;
        try {
          now = (await this.transport.afterUpsamplerBuild()).chain.upsampler;
        } catch (e) {
          if (e instanceof DaemonError && e.code === ErrorCode.TIMEOUT) continue;
          throw e;
        }
        if (sameUpsampler(now, next)) return "applied";
        if (!sameUpsampler(now, before)) return "superseded";
        throw new DaemonError(ErrorCode.INTERNAL, "The engine did not apply the filter (its reason was lost when the app stopped waiting). Try it again to see why.");
      }
      this.upsUnresolved = { next, before };
      throw new DaemonError(ErrorCode.INTERNAL, "The engine has not finished the filter yet; the one before plays until it does.");
    } finally {
      this.upsBusyEnd();
    }
  },

  /** Settle [`upsUnresolved`] from a config update: applied or superseded, its error goes. */
  reconcileUps(ups: UpsamplerConfig | undefined, patch: Partial<AppState>) {
    const open = this.upsUnresolved;
    if (!open || !ups || sameUpsampler(ups, open.before)) return;
    this.upsUnresolved = null;
    patch.upsamplerError = null;
  },

  upsBusyStart() {
    if (this.upsBusy++ === 0) this.set({ upsBuilding: { since: Date.now(), waiting: false } });
  },

  upsBusyEnd() {
    if (--this.upsBusy === 0) this.set({ upsBuilding: null, upsBuilds: this.state.upsBuilds + 1 });
  },

  setUpsampler(patch: UpsamplerPatch, okText?: string) {
    if (patch.target && patch.target !== "off") stash("ups", patch.target);
    const follow = this.tunableFollowsTarget(patch);
    if (follow) return this.editUpsampler((cur) => patchUpsampler(cur, follow.patch), okText ?? follow.note);
    return this.editUpsampler((cur) => patchUpsampler(cur, patch), okText);
  },

  /**
   * A new target for a tunable cascade that plays: its rows follow the
   * ratio at the playing rate (dropped or added at the output end, dropped
   * ones kept to come back), sent with the target in one change, since
   * the engine refuses a list that runs at no rate. Null when nothing
   * follows. `commit: false` only says what would be sent.
   */
  tunableFollowsTarget(patch: UpsamplerPatch, commit = true): { patch: UpsamplerPatch; note: string } | null {
    const cur = this.upsampler();
    const d = cur?.design;
    if (!cur || cur.preset || !isTunable(d) || patch.design || patch.preset || !patch.target || patch.target === "off") return null;
    const rate = this.state.status?.graph_rate || this.state.config?.rate.default_rate || 48000;
    const n = stageCountFor(resolveRateRatio(patch.target, rate));
    if (n === null || n === d.stages.length) return null;
    const r = resizeRows(d.stages, n, this.tunableSpare);
    if (commit) this.tunableSpare = r.spare;
    return { patch: { ...patch, design: { ...d, stages: r.rows } }, note: r.note ?? "" };
  },

  setUpsamplerRecommended() {
    if (this.state.upsDraft) this.set({ upsDraft: null });
    this.lastCustomDesign = null;
    stash("ups", RECOMMENDED_TARGET);
    // Off stays off: the rate it will turn on with becomes Recommended's.
    if (this.upsampler()?.target === "off") this.setUpsOffTarget(RECOMMENDED_TARGET);
    return this.editUpsampler((cur) => recommendedUpsampler(cur), "Recommended upsampling");
  },

  setUpsamplerPreset(preset: FilterPreset) {
    const cur = this.upsampler();
    if (cur?.design) this.lastCustomDesign = cur.design;
    return this.setUpsampler({ preset, design: null });
  },

  /**
   * The design a catalogue name (a preset or `"recommended"`) expands to,
   * with `based_on` set (`resolve_design`); kept for "Modified from".
   */
  async resolveDesign(name: string): Promise<FilterDesign> {
    const known = this.state.designBases[name];
    if (known) return known;
    try {
      const design = await this.call<FilterDesign>("resolve_design", { preset: name });
      this.set({ designBases: { ...this.state.designBases, [name]: design }, caps: this.state.caps.designs ? this.state.caps : { ...this.state.caps, designs: true } });
      return design;
    } catch (e) {
      if (isUnknownMethod(e)) this.set({ caps: { ...this.state.caps, designs: false } });
      throw e;
    }
  },

  /**
   * `check_design`: the field errors and per-rate plans of a design, against
   * the current config (or `target`). Never designs a kernel: cheap enough
   * to call as the user types.
   */
  async checkDesign(design: FilterDesign, target?: RateTarget): Promise<DesignCheck> {
    try {
      const res = await this.call<DesignCheck>("check_design", target === undefined ? { design } : { design, target });
      if (this.state.caps.designs !== true) this.set({ caps: { ...this.state.caps, designs: true } });
      return res;
    } catch (e) {
      if (isUnknownMethod(e)) this.set({ caps: { ...this.state.caps, designs: false } });
      throw e;
    }
  },

  /**
   * "Edit as custom": the preset's expansion, with `based_on` set, plays as
   * the custom design (the same sound, now editable).
   */
  async editAsCustom(name: string): Promise<boolean> {
    let design: FilterDesign;
    try {
      design = await this.resolveDesign(name);
    } catch (e) {
      this.set({ upsamplerError: errorText(e) });
      return false;
    }
    return this.editCustomDesign(design);
  },

  /**
   * One edit of the Custom design, checked first: one that passes is sent
   * at once, one that does not stays a draft (shown with its field errors)
   * until it is fixed or discarded, and what played before keeps playing.
   */
  async editCustomDesign(design: FilterDesign, okText?: string): Promise<boolean> {
    const cur = this.upsampler();
    if (!cur) return false;
    const seq = ++this.designSeq;
    this.set({ upsDraft: { ...cur, preset: null, design }, upsamplerError: null });
    // Shown as building from the check on: an automatic length's check
    // searches it at every rate the device lands on.
    this.upsBusyStart();
    try {
      let check: DesignCheck | null = null;
      try {
        check = await this.checkDesign(design);
      } catch {
        // An engine without check_design: let set_upsampler say.
      }
      if (seq !== this.designSeq) return false;
      if (check && check.errors.length > 0) return false;
      const ok = await this.editUpsampler((c) => ({ ...c, preset: null, design }), okText);
      if (ok && seq === this.designSeq) this.set({ upsDraft: null });
      return ok;
    } finally {
      this.upsBusyEnd();
    }
  },

  /**
   * Hold `design` as the Custom draft without sending it: the tunable
   * cascade editor's rows, checked and previewed until Apply
   * (`editCustomDesign`) or Revert (`discardUpsDraft`). What plays stays.
   */
  setDesignDraft(design: FilterDesign) {
    const cur = this.upsampler();
    if (!cur) return;
    // An edit still being checked or sent is superseded by the draft.
    this.designSeq++;
    this.set({ upsDraft: { ...cur, preset: null, design }, upsamplerError: null });
  },

  discardUpsDraft() {
    this.designSeq++;
    if (this.state.upsDraft || this.state.upsamplerError) this.set({ upsDraft: null, upsamplerError: null });
  },

  useBasePreset(name: string) {
    this.discardUpsDraft();
    const cur = this.upsampler();
    if (cur?.design) this.lastCustomDesign = cur.design;
    if (name === RECOMMENDED_PRESET) return this.editUpsampler((c) => ({ ...c, preset: RECOMMENDED_PRESET, design: null }));
    return this.setUpsampler({ preset: name, design: null });
  },

  /**
   * Preset or Custom. Custom plays the last custom design, or else a copy of
   * the running preset (or Recommended), as `editCustomDesign` does; Preset runs
   * `preset` (the view's pick: the last preset used when the rate setting
   * allows it), else the last one used.
   */
  async setUpsamplerMode(mode: "preset" | "custom", preset: FilterPreset | null = null): Promise<boolean> {
    const cur = this.upsampler();
    if (!cur) return false;
    // While a change is being checked or built, what plays now is not what
    // will play: the pick is sent (after it) so the last one wins.
    const settled = this.upsBusy === 0 && this.queue.waiting("upsampler") === 0;
    if (mode === "custom") {
      if (settled && !cur.preset && cur.design) return true;
      if (cur.preset || !cur.design) this.presetBeforeCustom = cur.preset ?? RECOMMENDED_PRESET;
      const design = this.lastCustomDesign;
      return this.editCustomDesign(design ?? defaultDesign());
    }
    if (this.state.upsDraft) this.discardUpsDraft();
    // A preset (Recommended included) already plays.
    if (settled && cur.preset) return true;
    if (cur.design) this.lastCustomDesign = cur.design;
    const back = preset ?? this.presetBeforeCustom ?? this.state.lastUpsPreset ?? RECOMMENDED_PRESET;
    return this.setUpsampler({ preset: back, design: null });
  },

  lastUpsamplerTarget(kind: RateKind): RateTarget | undefined {
    return this.state.lastUpsTargets[kind];
  },

  setUpsamplingEnabled(on: boolean) {
    this.editUpsampler((cur) => {
      if (!on) {
        if (cur.target !== "off") {
          stash("ups", cur.target);
          this.set({ upsOffTarget: cur.target });
        }
        return { ...cur, target: "off" };
      }
      if (cur.target !== "off") return cur;
      return { ...cur, target: stash<UpsamplerConfig["target"]>("ups") ?? { max_rate: 768000 } };
    });
  },

  /** A rate picked while upsampling is off: kept for the power button, not sent. */
  setUpsOffTarget(target: RateTarget) {
    if (target === "off") return;
    stash("ups", target);
    this.set({ upsOffTarget: target });
  },

  upsamplerResponse(config: UpsamplerConfig | null, sourceRate: number | null, window?: ResponseWindowRequest, stage?: number | null): Promise<UpsamplerResponse> {
    return this.transport.upsamplerResponse(config, sourceRate, window, stage);
  }
} satisfies ThisType<AppStore>;

export type UpsamplingSlice = typeof upsamplingMethods;

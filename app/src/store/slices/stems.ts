// Stem playback: drafts, throttled mix edits, the models and their import.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { EngineTransport } from "../../api/engine/transport";
import type { WebTransport } from "../../api/web";
import type { SetStemsParams, StemControl, StemDynamics, StemName, StemStereo, StemsConfig, StemsFallback, StemsLayout, StemsModelInfo, StemsStatus } from "../../api/types";
import { DEFAULT_STEMS, applyStemsPatch, bank as stemBank, control as stemControl, residualOf, soloClear, soloToggle, withDynamics, withStereo } from "../../lib/stems";
import { errorText } from "../shared";

const OLD_ENGINE = "This engine version has no stem playback. Update the engine to use it.";

/** Two patches as one (`newer` wins; controls merge per stem in one bank). */
function mergePatches(older: SetStemsParams, newer: SetStemsParams): SetStemsParams {
  const sameBank = (older.bank ?? older.layout) === (newer.bank ?? newer.layout);
  const retry = older.retry || newer.retry ? true : undefined;
  if (!sameBank && (older.controls || older.reset) && (newer.controls || newer.reset)) return { ...newer, retry };
  return {
    ...older,
    ...newer,
    retry,
    reset: older.reset || newer.reset ? true : undefined,
    controls: older.controls || newer.controls ? { ...(newer.reset ? {} : older.controls), ...newer.controls } : undefined,
  };
}

export const stemsMethods = {
  /** Stems as shown: the draft while an edit is on its way, else the config. */
  stemsConfig(): StemsConfig {
    return this.state.stemsDraft ?? this.state.config?.stems ?? DEFAULT_STEMS;
  },

  stemsBusy(): boolean {
    return this.stemsDragging || this.stemsPending !== null || this.queue.waiting("stems") > 0;
  },

  /**
   * One live stems edit (`set_stems`, only the fields given). `drag` sends
   * at most ~25 times a second; `commit` sends now and ends the drag.
   */
  editStems(patch: SetStemsParams, mode: "commit" | "drag" = "commit") {
    if (!this.state.config) return;
    this.set({ stemsDraft: applyStemsPatch(this.stemsConfig(), patch) });
    this.stemsPending = this.stemsPending ? mergePatches(this.stemsPending, patch) : patch;
    this.stemsDragging = mode === "drag";
    this.stemsThrottle.push(true);
    if (mode === "commit") this.stemsThrottle.flush();
  },

  /** One stem's control in the layout's bank. */
  editStem(stem: StemName, patch: Partial<StemControl>, mode: "commit" | "drag" = "commit") {
    const cfg = this.stemsConfig();
    const next = { ...stemControl(cfg, stem), ...patch };
    this.editStems({ bank: cfg.layout, controls: { [stem]: next } }, mode);
  },

  /** One stem's stereo controls (the stem's other settings kept). */
  editStemStereo(stem: StemName, patch: Partial<StemStereo>, mode: "commit" | "drag" = "commit") {
    const cfg = this.stemsConfig();
    const next = withStereo(stemControl(cfg, stem), patch);
    this.editStems({ bank: cfg.layout, controls: { [stem]: next } }, mode);
  },

  /** One stem's compressor (the stem's other settings kept; `null` removes it). */
  editStemDynamics(stem: StemName, patch: Partial<StemDynamics> | null, mode: "commit" | "drag" = "commit") {
    const cfg = this.stemsConfig();
    const next = withDynamics(stemControl(cfg, stem), patch);
    this.editStems({ bank: cfg.layout, controls: { [stem]: next } }, mode);
  },

  /** The residual's gain or mute. */
  editResidual(patch: Partial<Pick<StemControl, "gain_db" | "muted">>, mode: "commit" | "drag" = "commit") {
    const r = residualOf(this.stemsConfig());
    this.editStems({ residual: { gain_db: r.gain_db, muted: r.muted, eq: [], ...patch } }, mode);
  },

  setStemsFallback(fallback: StemsFallback) {
    this.editStems({ fallback });
  },

  /** Solo `stem` on or off; several can be soloed at once. Writes mutes; the last one off restores them. */
  toggleStemSolo(stem: StemName) {
    const { solo, patch } = soloToggle(this.stemsConfig(), this.state.stemsSolo, stem);
    this.set({ stemsSolo: solo });
    if (patch) this.editStems(patch);
  },

  /** End the solo: the mutes from before it come back. */
  clearStemsSolo() {
    const { patch } = soloClear(this.stemsConfig(), this.state.stemsSolo);
    this.set({ stemsSolo: null });
    if (patch) this.editStems(patch);
  },

  resetStems(layout?: StemsLayout) {
    const cfg = this.stemsConfig();
    const which = layout ?? cfg.layout;
    if (Object.keys(stemBank(cfg, which)).length === 0) return;
    this.editStems({ bank: which, reset: true });
  },

  endStemsDrag() {
    if (!this.stemsDragging) return;
    this.stemsDragging = false;
    if (this.stemsThrottle.pending) {
      this.stemsThrottle.flush();
      return;
    }
    void this.queue.run(async () => {
      if (this.stemsBusy() || !this.state.stemsDraft) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.stemsBusy()) this.set({ stemsDraft: null });
    });
  },

  flushStems() {
    const patch = this.stemsPending;
    this.stemsPending = null;
    if (!patch) return;
    void this.queue.latest<SetStemsParams>("stems", patch, (p) => this.runStems(p), mergePatches);
  },

  async runStems(patch: SetStemsParams) {
    const epoch = this.state.connEpoch;
    try {
      const echo = await this.call<StemsStatus>("set_stems", patch);
      const status = this.state.status;
      if (status && epoch === this.state.connEpoch) this.set({ status: { ...status, stems: echo } });
      if (this.state.stemsError !== null) this.set({ stemsError: null });
      if (this.stemsBusy()) return;
      await this.refreshConfig();
      if (!this.stemsBusy()) this.set({ stemsDraft: null });
    } catch (e) {
      this.set({ stemsError: isUnknownMethod(e) ? OLD_ENGINE : errorText(e) });
      if (this.stemsBusy()) return;
      this.set({ stemsDraft: null });
      await this.refreshConfig().catch(() => undefined);
    }
  },

  /** Load the model again after the guard turned it off, it failed, or the crash marker held it back. */
  retryStems() {
    this.editStems({ retry: true });
  },

  async loadStemsModels() {
    try {
      const models = await this.call<StemsModelInfo[]>("list_stems_models");
      this.set({ stemsModels: models });
    } catch (e) {
      this.set({ stemsModels: [], stemsError: isUnknownMethod(e) ? OLD_ENGINE : errorText(e) });
    }
  },

  async importStemsModel(path?: string) {
    // A model is a folder: the web gateway uploads a folder set where the
    // browser can choose one; the engine then imports it from the gateway's
    // staging folder. Desktop and CLI send an absolute folder path instead.
    if (path === undefined && this.state.transport === "web") {
      try {
        const reply = await (this.transport as WebTransport).uploadStemsModel();
        if (!reply) return;
        this.set({ stemsError: null });
      } catch (e) {
        this.set({ stemsError: errorText(e) });
      }
      return;
    }
    let cleanup: (() => Promise<void>) | undefined;
    try {
      if (path === undefined) {
        const picked = await this.transport.pickStemsModel();
        if (!picked) return;
        path = picked;
        if (this.transport.kind === "engine") {
          const { host } = this.transport as EngineTransport;
          cleanup = () => host.removeHostPath(picked, true).catch(() => {});
        }
      }
      if (!path) return;
      const reply = await this.call<{ import: number }>("import_stems_model", { path });
      if (cleanup) {
        // The RPC only starts the background copy. A newer import also
        // proves this one finished because the daemon has one import slot.
        const release = cleanup;
        const check = () => {
          const job = this.state.status?.stems?.import;
          if (!job || job.n < reply.import || (job.n === reply.import && job.state === "running")) return;
          unsubscribe();
          void release();
        };
        const unsubscribe = this.subscribe(check);
        cleanup = undefined;
        check(); // A fast import can finish before its RPC reply arrives.
      }
      this.set({ stemsError: null });
    } catch (e) {
      await cleanup?.();
      this.set({ stemsError: isUnknownMethod(e) ? OLD_ENGINE : errorText(e) });
    }
  },

  async removeStemsModel(id: string) {
    try {
      await this.call<null>("remove_stems_model", { id });
      await this.loadStemsModels();
    } catch (e) {
      this.set({ stemsError: errorText(e) });
    }
  },

  clearStemsError() {
    this.set({ stemsError: null });
  },
} satisfies ThisType<AppStore>;

export type StemsSlice = typeof stemsMethods;

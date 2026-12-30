import { modelNotice } from "../../lib/harmonics/modelNotice";
// The effect stages: drafts, throttled edits, capabilities, power and the limiter's clip warning.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { ChainConfig, EngineConfig, VolumeConfig } from "../../api/types";
import { CODECS } from "../../lib/liveCodec";
import { deepEqual } from "../../lib/chain";
import { defaultCrossfeed, defaultHarmonics, defaultLimiter } from "../../lib/effects";
import { throttleLatest } from "../../lib/throttle";
import { EQ_INTERVAL_MS, errorText, STAGE_NAME, stash } from "../shared";
import type { AppState, ErrorSlot, StageEdit, StageId, StageValues } from "../types";

const STAGE_METHOD: Record<StageId, string> = {
  opus: "set_codec",
  pitch: "set_pitch",
  crossfeed: "set_crossfeed",
  harmonics: "set_harmonics",
  limiter: "set_limiter",
};

function stageKey(id: StageId): keyof ChainConfig {
  return id === "opus" ? "codec" : id;
}

function readStage<K extends StageId>(chain: ChainConfig, id: K): StageValues[K] {
  return (chain[stageKey(id)] ?? null) as StageValues[K];
}

export const stagesMethods = {
  /**
   * What a config tells about the stages: a field the engine sent is a
   * stage it has. The optional ones (Codec, crossfeed, harmonics) are
   * left out while off, so their absence says nothing.
   */
  stageCapsFromConfig(config: EngineConfig): AppState["stageCaps"] | null {
    const cur = this.state.stageCaps;
    const next = { ...cur };
    const chain = config.chain;
    for (const id of Object.keys(STAGE_METHOD) as StageId[]) {
      if (chain[stageKey(id)] != null) next[id] = true;
    }
    // Pitch and the limiter are always in a config from an engine that has
    // them; without the field the engine predates the stage.
    if (chain.pitch === undefined) next.pitch = false;
    if (chain.limiter === undefined) next.limiter = false;
    // The noise-shaping dither kinds came with the limiter (both after 0.9.4).
    next.ditherKinds = chain.limiter !== undefined;
    const vol = config.volume as Partial<VolumeConfig> | null | undefined;
    // The settings came after the level: a volume without `guard` cannot take them.
    next.volumeSettings = !!vol && !!vol.guard && typeof vol.guard.mode === "string";
    return deepEqual(next, cur) ? null : next;
  },

  /** A stage's settings as shown: the draft of an edit on its way, else the daemon's. */
  stage<K extends StageId>(id: K): StageValues[K] | null {
    const draft = this.state.stageDrafts[id];
    if (draft !== undefined) return draft as StageValues[K];
    const chain = this.state.config?.chain;
    return chain ? readStage(chain, id) : null;
  },

  stageBusy(id: StageId): boolean {
    return this.stageDragging.has(id) || this.stagePending.has(id) || this.queue.waiting(`stage:${id}`) > 0;
  },

  setStageError(slot: ErrorSlot, text: string | null) {
    const cur = this.state.stageErrors;
    if ((cur[slot] ?? null) === text) return;
    const next = { ...cur };
    if (text === null) delete next[slot];
    else next[slot] = text;
    this.set({ stageErrors: next });
  },

  setStageDraft<K extends StageId>(id: K, value: StageValues[K] | undefined) {
    const next = { ...this.state.stageDrafts } as Record<string, unknown>;
    if (value === undefined) delete next[id];
    else next[id] = value;
    this.set({ stageDrafts: next as AppState["stageDrafts"] });
  },

  flushStage(id: StageId) {
    const fn = this.stagePending.get(id);
    this.stagePending.delete(id);
    if (!fn) return;
    void this.queue.latest<StageEdit<StageId>>(
      `stage:${id}`,
      fn,
      (f) => this.runStage(id, f),
      (older, newer) => (v) => newer(older(v)),
    );
  },

  /** Queued job: apply `fn` to the stage as the daemon holds it now. */
  async runStage(id: StageId, fn: StageEdit<StageId>) {
    try {
      const cfg = await this.freshConfig();
      const next = fn(readStage(cfg.chain, id));
      await this.call(STAGE_METHOD[id], next);
      if (this.state.stageCaps[id] !== true) this.set({ stageCaps: { ...this.state.stageCaps, [id]: true } });
      if (this.stageBusy(id)) return;
      await this.refreshConfig();
      if (this.stageBusy(id)) return;
      this.setStageDraft(id, undefined);
      this.setStageError(id, null);
    } catch (e) {
      if (isUnknownMethod(e)) {
        this.set({ stageCaps: { ...this.state.stageCaps, [id]: false } });
        this.setStageError(id, `This engine version has no ${STAGE_NAME[id].toLowerCase()}. Update the engine to use it.`);
      } else {
        this.setStageError(id, id === "harmonics" ? modelNotice(errorText(e)) : errorText(e));
      }
      if (this.stageBusy(id)) return;
      this.setStageDraft(id, undefined);
      await this.refreshConfig().catch(() => undefined);
    }
  },

  /**
   * One edit of a stage, sent with its targeted call (`set_pitch`, …). The
   * draft shows it at once; the daemon gets it when its turn comes, applied
   * to the stage the daemon holds then. `drag` sends at most ~25 times a
   * second and keeps the draft up; `commit` sends now and ends the drag.
   */
  editStage<K extends StageId>(id: K, fn: StageEdit<K>, mode: "commit" | "drag" = "commit") {
    if (!this.state.config) return;
    const shown = this.stage(id);
    this.setStageDraft(id, fn(shown as StageValues[K]));
    const prev = this.stagePending.get(id) as StageEdit<K> | undefined;
    this.stagePending.set(id, (prev ? (v: StageValues[K]) => fn(prev(v)) : fn) as unknown as StageEdit<StageId>);
    let t = this.stageThrottles.get(id);
    if (!t) {
      t = throttleLatest(() => this.flushStage(id), EQ_INTERVAL_MS);
      this.stageThrottles.set(id, t);
    }
    if (mode === "drag") this.stageDragging.add(id);
    else this.stageDragging.delete(id);
    t.push(true);
    if (mode === "commit") t.flush();
  },

  /**
   * End a stage drag or wheel burst: flush any throttled edit that is still
   * pending and settle the draft once the daemon answers, without replaying
   * the edit. If another command already committed on this stage, do nothing.
   */
  endStageDrag(id: StageId) {
    if (!this.stageDragging.delete(id)) return;
    const t = this.stageThrottles.get(id);
    if (t?.pending) {
      t.flush();
      return;
    }
    // Everything was sent while dragging (so no echo cleared the draft): settle now.
    void this.queue.run(async () => {
      if (this.stageBusy(id) || !(id in this.state.stageDrafts)) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.stageBusy(id)) this.setStageDraft(id, undefined);
    });
  },

  /** Set a stage's settings outright (a preset button, a reset). */
  setStage<K extends StageId>(id: K, value: StageValues[K]) {
    this.editStage(id, () => value);
  },

  /** Turn a stage on or off, keeping its settings for the next time it is on. */
  setStageEnabled(id: StageId, on: boolean) {
    switch (id) {
      case "opus":
        this.editStage("opus", (c) => ({ kbps: CODECS.opus.def, ...c, enabled: on }));
        break;
      case "pitch":
        this.setPitchPageEnabled(on);
        break;
      case "crossfeed":
        this.editStage("crossfeed", (c) => ({ ...(c ?? defaultCrossfeed()), enabled: on }));
        break;
      case "harmonics":
        this.editStage("harmonics", (c) => ({ ...(c ?? defaultHarmonics()), enabled: on }));
        break;
      case "limiter": {
        const mode = this.stage("limiter")?.mode;
        if (!mode || this.state.stageCaps.limiter === false || on === (mode !== "off")) return;
        if (!on) stash("limiter-mode", mode);
        this.setLimiterMode(on ? (stash("limiter-mode") === "limit" ? "limit" : "auto_headroom") : "off");
        break;
      }
    }
  },

  /**
   * The Pitch page's one switch: pitch shift and varispeed on or off
   * together (two targeted calls, only for the ones that change). Their
   * settings are kept; at 0 cents and 1× both are no-ops.
   */
  setPitchPageEnabled(on: boolean) {
    if (!this.state.config) return;
    if (this.stage("pitch")?.enabled !== on) this.editStage("pitch", (c) => ({ ...(c ?? { cents: 0, quality: "high" as const, preserve_formants: false }), enabled: on }));
    if (this.varispeed().enabled !== on) this.editVarispeed({ enabled: on });
  },

  /** The Pitch page shows as on when either pitch shift or varispeed is on. */
  pitchPageOn(): boolean {
    return !!this.stage("pitch")?.enabled || this.varispeed().enabled;
  },

  /** The clip warning's one click: the limiter on in auto headroom. */
  turnOnLimiter() {
    this.set({ clipNoLimiter: false });
    this.editStage("limiter", (c) => ({ ...(c ?? defaultLimiter()), mode: "auto_headroom" }));
  },

  dismissClipWarning() {
    this.set({ clipNoLimiter: false });
  },

  setLimiterMode(mode: ChainConfig["limiter"]["mode"]) {
    this.editStage("limiter", (c) => (c ? { ...c, mode } : c));
  },

  /**
   * Start (or restart) a tuning scan of what plays. Its progress and result
   * arrive in `status.tuning`; nothing is applied. Resolves to the
   * engine's message when the call fails.
   */
  async detectTuning(): Promise<string | null> {
    try {
      await this.call<number>("detect_tuning");
    } catch (e) {
      return errorText(e);
    }
    await this.refreshStatusNow();
    return null;
  },

  /** Clear an inline error (the person dismissed it). */
  clearStageError(slot: ErrorSlot) {
    this.setStageError(slot, null);
  }
} satisfies ThisType<AppStore>;

export type StagesSlice = typeof stagesMethods;

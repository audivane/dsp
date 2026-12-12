// Bypass, the guarded volume write chains, volume settings, and the volume keys.

import type { AppStore } from "../store";
import type { KeyAction, OsdPayload } from "../../api/shell";
import { DaemonError, ErrorCode, isUnknownMethod } from "../../api/transport";
import type { Status, VolumeConfig, VolumeStatus } from "../../api/types";
import { type Throttle, throttleLatest } from "../../lib/throttle";
import { keyPatch, osdPayload } from "../../lib/volume/volumeKeys";
import { guardRiseLimit, volumeSettingsProblem } from "../../lib/volume/volumeSettings";
import { errorText, stash, VOLUME_INTERVAL_MS } from "../shared";
import type { VolumeDraft } from "../types";

/** What a volume control shows: the level and the level state it came
 *  from. A gesture begins from the view its control rendered, so a step
 *  is always conditional on the state it was computed from. */
export interface VolumeView {
  level: VolumeDraft;
  /** The status (instance, revision) shown, or the chain whose draft is. */
  readonly from: VolumeBase | VolumeChain;
  readonly epoch: number;
}

/** One volume gesture: a drag from pointer-down to release, a wheel burst,
 *  a key press, a mute or reset click. The handle a control passes back
 *  with each of its changes. */
export interface VolumeGesture {
  readonly id: number;
}

/** A line of volume writes, each conditional on the one before: the
 *  (instance, revision) captured when its first gesture began, then each
 *  accepted echo. A gesture from a draft continues that draft's chain (its
 *  value includes the draft), one from the status starts a new chain. A
 *  refusal kills the chain: its queued and later changes are dropped. */
export interface VolumeChain {
  readonly id: number;
  readonly epoch: number;
  base: VolumeBase;
  dead: boolean;
  /** Jobs handed to the queue and not yet run. */
  jobs: number;
  /** Gestures of this chain still held (a drag before its release). */
  held: Set<Gesture>;
}

export interface Gesture extends VolumeGesture {
  readonly chain: VolumeChain;
  /** The level shown when it began. */
  readonly start: VolumeDraft;
  /** The fields this gesture edits, at their latest values (a volume
   *  gesture edits the volume only, a mute click the mute only). */
  edits: Partial<VolumeDraft>;
  /** What of `edits` has been handed on to be written. */
  written: Partial<VolumeDraft>;
  /** Released (or a one-shot change made): later changes are ignored. */
  done: boolean;
}

/** A write of only the fields given; the daemon keeps the others at the
 *  chain's acknowledged state (the revision the write is guarded by). */
export interface VolumeJob {
  chain: VolumeChain;
  v: Partial<VolumeDraft>;
}

const VOLUME_FIELDS = ["volume_db", "balance_db", "muted"] as const;

export function isBase(x: VolumeBase | VolumeChain): x is VolumeBase {
  return "instance" in x;
}

/** The level state a volume write is conditional on (`if_instance`,
 *  `if_revision`). */
interface VolumeBase {
  instance: string;
  revision: number;
}

/** A status volume the app may write from: one with an instance and a
 *  revision. A daemon that predates them gets no volume writes. */
export function volumeWritable(v: VolumeStatus | null | undefined): v is VolumeStatus & VolumeBase {
  return !!v && typeof v.instance === "string" && v.instance.length > 0 && typeof v.revision === "number";
}

export class VolumeGestureState {
  readonly throttle: Throttle<VolumeJob>;
  /** The chain whose throttled value is pending, if any. */
  throttleChain: VolumeChain | null = null;
  /** The value in the throttle, if any. */
  pending: VolumeJob | null = null;
  /** The chain the shown draft belongs to. */
  draftChain: VolumeChain | null = null;
  /** The last gesture begun: what a change without a gesture continues. */
  last: Gesture | null = null;
  seq = 0;
  refreshing = false;

  constructor(store: AppStore) {
    this.throttle = throttleLatest((job) => {
      this.throttleChain = null;
      this.pending = null;
      store.sendVolume(job);
    }, VOLUME_INTERVAL_MS);
  }
}

export const volumeMethods = {
  /**
   * The guard's rise limit on or off. Off sends `max_rise_db_per_s` 0 (only
   * the caps apply); on restores the last non-zero rate (else 6 dB/s).
   */
  setGuardRiseLimit(limited: boolean) {
    return this.setVolumeSettings((v) => {
      // The rate it had, on the engine's fresh config, to come back to.
      if (!limited && v.guard.max_rise_db_per_s > 0) stash("vol-rise", v.guard.max_rise_db_per_s);
      return { ...v, guard: guardRiseLimit(v.guard, limited, stash<number>("vol-rise")) };
    });
  },

  /** The guard's max rise typed in: 0 is the same as "No rise limit" (the old rate is kept to come back to). */
  setGuardRiseRate(dbPerS: number) {
    if (dbPerS === 0) return this.setGuardRiseLimit(false);
    return this.setVolumeSettings((v) => ({ ...v, guard: { ...v.guard, max_rise_db_per_s: dbPerS } }));
  },

  /**
   * Volume settings (ceiling, sink policy, guard) have no targeted call: `get_config` + `set_config`, like `avdsp ctl volume`.
   * The level, balance and mute are never written here (they belong to
   * `set_volume_guarded`).
   */
  setVolumeSettings(fn: (v: VolumeConfig) => VolumeConfig) {
    if (!this.state.config?.volume || this.state.stageCaps.volumeSettings === false) return Promise.resolve(false);
    return this.queue.run(async () => {
      try {
        const cur = await this.freshConfig();
        const { volume_db, balance_db, muted, ...settings } = fn(cur.volume);
        void volume_db;
        void balance_db;
        void muted;
        const problem = volumeSettingsProblem(settings);
        if (problem) {
          this.setStageError("volume", problem.text);
          return false;
        }
        // No level keys at all: the level belongs to `set_volume_guarded`
        // (and the daemon keeps its live one for a config without them).
        const { volume: _old, ...rest } = cur;
        void _old;
        await this.call("set_config", { ...rest, volume: settings });
        await this.refreshConfig();
        const epoch = this.state.connEpoch;
        const status = await this.call<Status>("status").catch(() => null);
        if (status) this.applyStatus(status, epoch);
        this.setStageError("volume", null);
        return true;
      } catch (e) {
        this.setStageError("volume", errorText(e));
        await this.refreshConfig().catch(() => undefined);
        return false;
      }
    });
  },

  bypassed(): boolean {
    return this.state.config ? !this.state.config.dsp_enabled : false;
  },

  setBypass(on: boolean) {
    void this.mutate(() => this.call("set_dsp_enabled", { enabled: !on }), on ? "Bypass on: audio goes to the DAC untouched" : undefined);
  },

  volume(): VolumeDraft | null {
    return this.volumeView()?.level ?? null;
  },

  /** The level a volume control shows and the state it came from; null
   *  until a current status with an instance and a revision (never the
   *  last daemon's level, nor a stale one). */
  volumeView(): VolumeView | null {
    const v = this.state.status?.volume;
    if (!this.state.volumeFresh || !volumeWritable(v)) return null;
    const epoch = this.state.connEpoch;
    const chain = this.volumeGestures.draftChain;
    if (this.state.volumeDraft && chain && !chain.dead && chain.epoch === epoch) {
      return { level: this.state.volumeDraft, from: chain, epoch };
    }
    return {
      level: { volume_db: v.volume_db, balance_db: v.balance_db, muted: v.muted },
      from: { instance: v.instance, revision: v.revision },
      epoch,
    };
  },

  /** Begin a gesture from what a control rendered (`view`), captured when
   *  the gesture starts (pointer-down, the first wheel step, a key or a
   *  click), even if its value never changes. Null when there is nothing
   *  to write from. */
  beginVolumeGesture(this: AppStore, view: VolumeView | null = this.volumeView()): VolumeGesture | null {
    if (!view || view.epoch !== this.state.connEpoch) return null;
    const gestures = this.volumeGestures;
    let chain: VolumeChain;
    if (isBase(view.from)) {
      chain = { id: ++gestures.seq, epoch: view.epoch, base: { ...view.from }, dead: false, jobs: 0, held: new Set() };
    } else {
      if (view.from.dead) return null;
      chain = view.from;
    }
    const g: Gesture = { id: ++gestures.seq, chain, start: { ...view.level }, edits: {}, written: {}, done: false };
    gestures.last = g;
    return g;
  },

  /** A connection change ends every volume gesture; the sliders remount on
   *  the new epoch, so the old pointer is gone. */
  endVolumeGesture() {
    const gestures = this.volumeGestures;
    gestures.throttle.cancel();
    gestures.throttleChain = null;
    gestures.pending = null;
    gestures.draftChain = null;
    gestures.last = null;
    this.set({ volumeDraft: null, connEpoch: this.state.connEpoch + 1, volumeFresh: false });
  },

  flushVolumeThrottle() {
    const { throttle } = this.volumeGestures;
    if (throttle.pending) throttle.flush();
  },

  volumeThrottlePending(): boolean {
    return this.volumeGestures.throttle.pending;
  },

  /** True while `chain` has a change on its way or a gesture held. */
  chainBusy(chain: VolumeChain) {
    return chain.jobs > 0 || chain.held.size > 0 || this.volumeGestures.throttleChain === chain;
  },

  /** Once its chain is idle, the draft gives way to the reported level. */
  settleVolume(chain: VolumeChain) {
    if (this.volumeGestures.draftChain === chain && !this.chainBusy(chain)) {
      this.volumeGestures.draftChain = null;
      this.set({ volumeDraft: null });
    }
  },

  /** A refusal: drop this chain (its pending and queued changes, its
   *  draft), and read the level again before anything is sent. Other
   *  chains, and gestures begun later, are not touched. */
  refuseChain(chain: VolumeChain) {
    if (chain.dead) return;
    chain.dead = true;
    const gestures = this.volumeGestures;
    if (gestures.throttleChain === chain) {
      gestures.throttle.cancel();
      gestures.throttleChain = null;
      gestures.pending = null;
    }
    if (gestures.draftChain === chain) {
      gestures.draftChain = null;
      this.set({ volumeDraft: null });
    }
    this.set({ volumeFresh: false });
    void this.refreshVolume();
  },

  /** Hand a chain's value to the queue (one waiting job per chain at most;
   *  it carries the newest value). */
  sendVolume(job: VolumeJob) {
    const { chain } = job;
    chain.jobs++;
    void this.controlsQueue
      .latest(
        `volume:${chain.id}`,
        job,
        (x) => this.runVolume(x),
        (older, newer) => ({ chain, v: { ...older.v, ...newer.v } }),
      )
      .then(() => {
        chain.jobs--;
        this.settleVolume(chain);
      });
  },

  async runVolume({ chain, v }: VolumeJob) {
    const stale = () => chain.epoch !== this.state.connEpoch;
    if (stale() || chain.dead) return;
    const base = chain.base;
    try {
      // Compare-and-set on the chain's own base: the daemon applies it
      // only at this instance and revision, so no old level can land.
      const echo = await this.call<VolumeStatus>("set_volume_guarded", { ...v, if_instance: base.instance, if_revision: base.revision });
      if (stale()) return;
      if (volumeWritable(echo)) chain.base = { instance: echo.instance, revision: echo.revision };
      const status = this.state.status;
      if (status) this.applyStatus({ ...status, volume: echo }, chain.epoch);
    } catch (e) {
      if (stale()) return;
      // The level changed under the chain (another daemon, another
      // writer), or the daemon predates guarded writes (it would not
      // check the condition): never fall back to an unconditional write.
      if (e instanceof DaemonError && (e.code === ErrorCode.STALE_INSTANCE || e.code === ErrorCode.STALE_REVISION || isUnknownMethod(e))) {
        this.refuseChain(chain);
        return;
      }
      this.toast(errorText(e), "error");
    }
  },

  /** While connected and the held volume is not current, read the status
   *  again with a bounded backoff, so the controls never stay disabled
   *  while the daemon answers. Stops for a daemon without revisions. */
  async refreshVolume() {
    const gestures = this.volumeGestures;
    if (gestures.refreshing) return;
    gestures.refreshing = true;
    try {
      let delay = 50;
      while (this.state.conn === "up" && !this.state.volumeFresh) {
        const epoch = this.state.connEpoch;
        try {
          const status = await this.call<Status>("status");
          this.applyStatus(status, epoch);
          if (epoch === this.state.connEpoch && !volumeWritable(status.volume)) break;
        } catch {
          /* retried below */
        }
        if (this.state.volumeFresh) break;
        await new Promise((r) => setTimeout(r, delay));
        delay = Math.min(delay * 2, 1000);
      }
    } finally {
      gestures.refreshing = false;
    }
  },

  /**
   * Volume/balance/mute. `drag` keeps a local draft and throttles; `commit`
   * sends now and ends the gesture. `gesture` is the one the control began
   * (`beginVolumeGesture`); without one the last gesture continues, or one
   * begins from the current view. False when the change was dropped (its chain
   * was refused, or there is nothing to write from).
   */
  setVolume(patch: Partial<VolumeDraft>, mode: "drag" | "commit" = "commit", gesture?: VolumeGesture | null): boolean {
    const gestures = this.volumeGestures;
    let g = gesture as Gesture | null | undefined;
    if (g === undefined) {
      const last = gestures.last;
      g = last && !last.done && last.chain.epoch === this.state.connEpoch ? last : (this.beginVolumeGesture() as Gesture | null);
    }
    if (!g) return false;
    const chain = g.chain;
    if (g.done || chain.dead || chain.epoch !== this.state.connEpoch) {
      // The rest of a dropped gesture is ignored; its release ends it,
      // and only it.
      if (mode === "commit") {
        g.done = true;
        chain.held.delete(g);
      }
      return false;
    }
    g.edits = { ...g.edits, ...patch };
    if (mode === "drag") chain.held.add(g);
    else {
      g.done = true;
      chain.held.delete(g);
    }
    // Only this gesture's fields that differ from what it already wrote
    // (or, before its first write, from where it began): a release whose
    // last step is already written, or one where the press began, writes
    // nothing.
    const done: Partial<VolumeDraft> = { ...g.start, ...g.written };
    const changed: Partial<VolumeDraft> = {};
    for (const k of VOLUME_FIELDS) {
      if (g.edits[k] !== undefined && g.edits[k] !== done[k]) (changed as Record<string, unknown>)[k] = g.edits[k];
    }
    if (Object.keys(changed).length === 0) {
      // A release whose final step is still in the throttle sends it now,
      // ahead of anything queued after the release (once: the throttle
      // holds it only once).
      if (mode === "commit" && gestures.throttleChain === chain) gestures.throttle.flush();
      this.settleVolume(chain);
      return true;
    }
    g.written = { ...g.written, ...changed };
    // Another chain's pending value goes out first, on its own base.
    if (gestures.throttleChain && gestures.throttleChain !== chain) gestures.throttle.flush();
    // The draft is what is shown plus this change; other gestures' fields
    // stay as they are.
    const shown = this.volumeView()?.level ?? g.start;
    gestures.draftChain = chain;
    this.set({ volumeDraft: { ...shown, ...changed } });
    // A pending value of this chain is merged with, not replaced by, this
    // one: each carries only its own fields.
    const v = gestures.throttleChain === chain && gestures.pending ? { ...gestures.pending.v, ...changed } : changed;
    gestures.throttleChain = chain;
    gestures.pending = { chain, v };
    gestures.throttle.push(gestures.pending);
    if (mode === "commit") gestures.throttle.flush();
    return true;
  },

  /**
   * One volume key or tray-wheel step, as a gesture of its own through the
   * same guarded write as the sliders (it continues a draft still on its way,
   * so quick presses add up). Mute toggles only the mute; up and down only the
   * volume, within the engine's range and ceiling. Returns what the on-screen
   * display shows, or null while the level is not known (nothing is written).
   */
  volumeKey(action: KeyAction, stepDb: number): OsdPayload | null {
    const view = this.volumeView();
    const vs = this.state.status?.volume;
    if (!view || !volumeWritable(vs)) return null;
    const patch = keyPatch(view.level, vs, action, stepDb);
    if (patch) this.setVolume(patch, "commit", this.beginVolumeGesture(view));
    return osdPayload(this.volumeView()?.level ?? view.level, vs);
  }
} satisfies ThisType<AppStore>;

export type VolumeSlice = typeof volumeMethods;

// App state fed by daemon events. The daemon is the authority: everything
// shown comes from `config`/`status`/… as the daemon echoes them. The only
// local copies are short-lived drafts that keep a drag smooth (EQ handles,
// volume slider) until the daemon's echo replaces them.
//
// Every change goes through one queue (lib/queue.ts), one at a time. A change
// is an intent, evaluated when its turn comes against the config the daemon
// holds then (`get_config` inside the job), never against the snapshot the UI
// had when the user clicked. Targeted calls (`set_eq`, `set_volume`, …) are
// used wherever one exists, so a change never resends fields it is not about.

import { useSyncExternalStore } from "react";
import { hasRateRatio, normalizeStatus } from "../api/legacy";
import type { Transport } from "../api/transport";
import type { EngineConfig, EqProfile, FilterDesign, FilterPreset, RateTarget, SetVarispeedParams, Status, UpsamplerConfig } from "../api/types";
import { loadSaved } from "../lib/abCustom";
import type { FollowerPatch } from "../lib/followers";
import { loadEqRange, loadHarmGraph } from "../lib/graphPrefs";
import { History } from "../lib/history";
import { MutationQueue } from "../lib/queue";
import { loadSpectrumPrefs } from "../lib/spectrum";
import type { StreamLevelEdit } from "../lib/streamVolume";
import { type Throttle, throttleLatest } from "../lib/throttle";
import type { RateKind } from "../lib/upsamplerRate";
import { EQ_INTERVAL_MS, errorText, loadUi, stash, UI_KEY, VOLUME_INTERVAL_MS } from "./shared";
import { abMethods, type AbSlice } from "./slices/ab";
import { blindMethods, type BlindSlice } from "./slices/blind";
import { convolutionMethods, type ConvolutionSlice } from "./slices/convolution";
import { eqMethods, type EqSlice } from "./slices/eq";
import { followersMethods, type FollowersSlice } from "./slices/followers";
import { harmonicsMethods, type HarmonicsSlice } from "./slices/harmonics";
import { lifecycleMethods, type LifecycleSlice } from "./slices/lifecycle";
import { outputMethods, type OutputSlice } from "./slices/output";
import { overlaysMethods, type OverlaysSlice } from "./slices/overlays";
import { presetsMethods, type PresetsSlice } from "./slices/presets";
import { routingMethods, type RoutingSlice } from "./slices/routing";
import { stagesMethods, type StagesSlice } from "./slices/stages";
import { upsamplingMethods, type UpsamplingSlice } from "./slices/upsampling";
import { varispeedMethods, type VarispeedSlice } from "./slices/varispeed";
import { type Gesture, isBase, type VolumeChain, type VolumeGesture, type VolumeJob, volumeMethods, type VolumeSlice, type VolumeView, volumeWritable } from "./slices/volume";
import { spectrumStore } from "./spectrum";
import type { AppState, EqEdit, StageEdit, StageId, Toast } from "./types";

/**
 * The app's store. The methods live in ./slices (connection, EQ, upsampling,
 * …) and are installed on the prototype below; state and the plumbing every
 * slice uses stay here. Its members are public so the slices can share them:
 * treat them as internal to the store.
 */
export class AppStore {
  state: AppState;
  listeners = new Set<() => void>();
  history = new History<EqProfile | null>(100);
  queue = new MutationQueue();
  eqThrottle: Throttle<true>;
  /** EQ edits made since the throttle last let them through, composed. */
  eqPending: EqEdit | null = null;
  eqDragging = false;
  volThrottle: Throttle<VolumeJob>;
  /** The chain whose throttled value is pending, if any. */
  volThrottleChain: VolumeChain | null = null;
  /** The value in the throttle, if any. */
  volPending: VolumeJob | null = null;
  /** The chain the shown draft belongs to. */
  volDraftChain: VolumeChain | null = null;
  /** The last gesture begun: what a change without a gesture continues. */
  volLast: Gesture | null = null;
  volSeq = 0;
  toastSeq = 0;
  toastTimer: ReturnType<typeof setTimeout> | null = null;
  stop: (() => void) | null = null;
  spectrumSubscribed: boolean | null = null;
  overlayChains = new Map<string, Promise<void>>();

  /**
   * `secondary`: a store for the tray popup's own window. It reads and writes
   * the volume like the main window (its own guarded chains) but leaves what
   * belongs to the main window alone: the spectrum subscription, the
   * remembered view, presets, devices and overlays.
   */
  constructor(
    public transport: Transport,
    public opts: { secondary?: boolean } = {},
  ) {
    const ui = loadUi();
    this.state = {
      transport: transport.kind,
      conn: "connecting",
      connDetail: null,
      everConnected: false,
      config: null,
      status: null,
      streams: [],
      nowPlaying: null,
      presets: [],
      devices: [],
      caps: { presets: null, devices: null, volume: null, perChannel: null, convChain: null, rationalRates: null, streamVolume: null },
      irInfo: {},
      view: ui.view ?? "eq",
      spectrum: loadSpectrumPrefs(),
      harmGraph: loadHarmGraph(),
      eqRange: loadEqRange(),
      eqMode: "linked",
      selectedBand: 0,
      eqDraft: null,
      eqOff: stash<EqProfile>("eq") ?? null,
      autoPreamp: ui.autoPreamp ?? true,
      canUndo: false,
      canRedo: false,
      volumeDraft: null,
      connEpoch: 0,
      volumeFresh: false,
      overlays: [],
      overlayRef: Number.isFinite(ui.overlayRef) && (ui.overlayRef ?? 0) >= 10 ? (ui.overlayRef as number) : 1000,
      toast: null,
      clipNoLimiter: false,
      upsOffTarget: stash<RateTarget>("ups") ?? null,
      streamDrafts: {},
      streamMessages: {},
      stageDrafts: {},
      varispeedDraft: null,
      varispeedError: null,
      followerDrafts: {},
      followerErrors: {},
      deviceConflict: null,
      stageErrors: {},
      stageCaps: { dc_block: null, pitch: null, crossfeed: null, harmonics: null, limiter: null, tilt: null, volumeSettings: null, ditherKinds: null },
      selfTest: { state: "idle" },
      starting: false,
      startError: null,
      engineAtLogin: null,
      engineAtLoginError: null,
      appVersion: null,
      updatePending: null,
      appImage: null,
      installing: false,
      updateDismissed: null,
      restarting: false,
      upsamplerError: null,
      upsBuilding: null,
      upsBuilds: 0,
      lastUpsPreset: stash<FilterPreset>("ups-preset"),
      lastUpsTargets: stash<Partial<Record<RateKind, RateTarget>>>("ups-targets") ?? {},
      upsDraft: null,
      designBases: {},
      harmonicsPresets: null,
      harmonicsSystems: null,
      harmonicsCircuitPresets: null,
      blindRun: null,
      abCustomSel: null,
      abCustomSaved: loadSaved(),
    };
    this.eqThrottle = throttleLatest(() => this.flushEq(), EQ_INTERVAL_MS);
    this.volThrottle = throttleLatest((job) => {
      this.volThrottleChain = null;
      this.volPending = null;
      this.sendVolume(job);
    }, VOLUME_INTERVAL_MS);
  }

  getState = (): AppState => this.state;

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  set(patch: Partial<AppState>) {
    this.state = { ...this.state, ...patch };
    if (this.opts.secondary) {
      for (const l of this.listeners) l();
      return;
    }
    if ("view" in patch || "autoPreamp" in patch || "overlayRef" in patch) {
      try {
        localStorage.setItem(UI_KEY, JSON.stringify({ view: this.state.view, autoPreamp: this.state.autoPreamp, overlayRef: this.state.overlayRef }));
      } catch {
        /* ignore */
      }
    }
    if ("view" in patch || "spectrum" in patch || "conn" in patch) {
      this.syncSpectrumSubscription();
    }
    for (const l of this.listeners) l();
  }

  syncSpectrumSubscription() {
    const want = this.state.conn === "up" && this.state.view === "eq" && this.state.spectrum.enabled;
    if (this.spectrumSubscribed === want) return;
    this.spectrumSubscribed = want;
    this.transport.setSpectrumEnabled(want);
    if (!want) spectrumStore.clear();
  }

  toast(text: string, tone: Toast["tone"] = "info") {
    const id = ++this.toastSeq;
    this.set({ toast: { id, text, tone } });
    if (this.toastTimer) clearTimeout(this.toastTimer);
    this.toastTimer = setTimeout(() => {
      if (this.state.toast?.id === id) this.set({ toast: null });
    }, tone === "error" ? 5000 : 2200);
  }

  dismissToast() {
    this.set({ toast: null });
  }

  call<T>(method: string, params?: unknown): Promise<T> {
    return this.transport.call<T>(method, params);
  }

  /**
   * Queue a mutation; when it runs, re-read config (the daemon's echo is what
   * we show) and then call `onOk`. Resolves once it has run.
   */
  mutate(fn: () => Promise<unknown>, okText?: string, onOk?: () => void, onError?: (e: unknown) => boolean): Promise<boolean> {
    return this.queue.run(async () => {
      try {
        await fn();
        await this.refreshConfig();
        onOk?.();
        if (okText) this.toast(okText);
        return true;
      } catch (e) {
        if (!onError?.(e)) this.toast(errorText(e), "error");
        await this.refreshConfig().catch(() => undefined);
        return false;
      }
    });
  }

  /** The daemon's config now. Read inside a queued job, right before an edit. */
  async freshConfig(): Promise<EngineConfig> {
    const config = await this.call<EngineConfig>("get_config");
    this.applyConfig(config);
    return structuredClone(config);
  }

  /** Resolves once no change is queued, running or held by a throttle. */
  async whenIdle(): Promise<void> {
    for (;;) {
      if (this.eqThrottle.pending) this.eqThrottle.flush();
      if (this.volThrottle.pending) this.volThrottle.flush();
      for (const t of this.stageThrottles.values()) if (t.pending) t.flush();
      if (this.varispeedThrottle.pending) this.varispeedThrottle.flush();
      for (const t of this.followerThrottles.values()) if (t.pending) t.flush();
      await this.queue.drained();
      if (this.overlayChains.size > 0) await Promise.all([...this.overlayChains.values()]);
      const stagePending = [...this.stageThrottles.values(), ...this.followerThrottles.values()].some((t) => t.pending);
      if (this.queue.idle && !this.eqThrottle.pending && !this.volThrottle.pending && !this.varispeedThrottle.pending && !stagePending && this.overlayChains.size === 0) return;
    }
  }

  /**
   * Apply a status read or pushed under connection `epoch`. One rule keeps
   * an old level out: only the live connection's status counts, and its
   * volume replaces the held one unless it is older (the same daemon
   * instance with a lower revision: a late reply or snapshot).
   */
  applyStatus(raw: Status, epoch = this.state.connEpoch) {
    if (epoch !== this.state.connEpoch) return;
    const rationalRates = hasRateRatio(raw);
    let status = normalizeStatus(raw);
    const held = this.state.status?.volume ?? null;
    const incoming = status.volume ?? null;
    const older =
      volumeWritable(incoming) && volumeWritable(held) && incoming.instance === held.instance && incoming.revision < held.revision;
    const volume = older ? held : incoming;
    const volumeFresh = older ? this.state.volumeFresh : volumeWritable(incoming);
    status = { ...status, volume };
    const prev = this.state.status;
    if (
      status.state === "idle" ||
      status.state === "switching" ||
      status.state === "error" ||
      (prev && prev.graph_rate !== status.graph_rate)
    ) {
      spectrumStore.clear();
    }
    const caps = this.state.caps;
    const hasVolume = volume !== null;
    const capsNow = caps.volume === hasVolume && caps.rationalRates === rationalRates ? caps : { ...caps, volume: hasVolume, rationalRates };
    const patch: Partial<AppState> = { status, volumeFresh, caps: capsNow };
    // `eq_tilt` came with the tilt: a status without the key is from an engine without it.
    const tilt = "eq_tilt" in status;
    if (this.state.stageCaps.tilt !== tilt) patch.stageCaps = { ...this.state.stageCaps, tilt };
    this.set(patch);
    this.blindWatchStatus(status);
  }

  /** Close the update banner: for this engine version, or ("pending")
   *  the restart notice shown without a version difference. */
  dismissUpdate(key: string | null = this.state.status?.version ?? null) {
    this.set({ updateDismissed: key });
  }

  /** Begin a gesture from what a control rendered (`view`), captured when
   *  the gesture starts (pointer-down, the first wheel step, a key or a
   *  click), even if its value never changes. Null when there is nothing
   *  to write from. */
  beginVolumeGesture(view: VolumeView | null = this.volumeView()): VolumeGesture | null {
    if (!view || view.epoch !== this.state.connEpoch) return null;
    let chain: VolumeChain;
    if (isBase(view.from)) {
      chain = { id: ++this.volSeq, epoch: view.epoch, base: { ...view.from }, dead: false, jobs: 0, held: new Set() };
    } else {
      if (view.from.dead) return null;
      chain = view.from;
    }
    const g: Gesture = { id: ++this.volSeq, chain, start: { ...view.level }, edits: {}, written: {}, done: false };
    this.volLast = g;
    return g;
  }

  // Fields the slices' methods share with this file.
  /** `config.device` the device list was last read for (its `active` flags). */
  devicesFor: string | null = null;
  lastCustomDesign: FilterDesign | null = null;
  /** The preset (Recommended included) that played before Custom: Preset returns to it. */
  presetBeforeCustom: string | null = null;

  eqPowering = false;

  /** A change whose outcome the app stopped waiting for: config updates settle it. */
  upsUnresolved: { next: UpsamplerConfig; before: UpsamplerConfig } | null = null;

  /** Upsampler applies under way (a custom design's check, then its build). */
  upsBusy = 0;

  /** Seq of the latest custom edit: an older one's check or send does not apply. */
  designSeq = 0;

  stageThrottles = new Map<StageId, Throttle<true>>();
  stagePending = new Map<StageId, StageEdit<StageId>>();
  stageDragging = new Set<StageId>();

  spectrumQueue: Promise<unknown> = Promise.resolve();

  convResponseQueue: Promise<unknown> = Promise.resolve();

  varispeedPending: SetVarispeedParams | null = null;
  varispeedDragging = false;
  varispeedThrottle: Throttle<true> = throttleLatest(() => this.flushVarispeed(), EQ_INTERVAL_MS);

  volumeRefreshing = false;

  /** The engine kept a blind mask from a run this app lost (a dropped connection). */
  blindMaskStale = false;

  /** Bumped with every stream list (event or read): a `set_stream_volume`
   *  answer older than the newest list must not overwrite it. */
  streamsSeq = 0;
  streamThrottles = new Map<number, Throttle<true>>();
  streamPending = new Map<number, StreamLevelEdit>();
  streamDragging = new Set<number>();

  followerPending = new Map<string, FollowerPatch & { remove?: boolean }>();
  followerThrottles = new Map<string, Throttle<true>>();
  followerDragging = new Set<string>();
}

export interface AppStore extends
  LifecycleSlice, EqSlice, ConvolutionSlice, UpsamplingSlice, OutputSlice, StagesSlice, HarmonicsSlice, VarispeedSlice, VolumeSlice, OverlaysSlice, PresetsSlice, AbSlice, BlindSlice, RoutingSlice, FollowersSlice {}

Object.assign(
  AppStore.prototype,
  lifecycleMethods,
  eqMethods,
  convolutionMethods,
  upsamplingMethods,
  outputMethods,
  stagesMethods,
  harmonicsMethods,
  varispeedMethods,
  volumeMethods,
  overlaysMethods,
  presetsMethods,
  abMethods,
  blindMethods,
  routingMethods,
  followersMethods,
);

let storeInstance: AppStore | null = null;

export function initStore(transport: Transport, opts: { secondary?: boolean } = {}): AppStore {
  storeInstance = new AppStore(transport, opts);
  return storeInstance;
}

export function store(): AppStore {
  if (!storeInstance) throw new Error("store not initialised");
  return storeInstance;
}

/** Subscribe a component to a slice of the state. */
export function useApp<T>(select: (s: AppState) => T): T {
  const s = store();
  return useSyncExternalStore(s.subscribe, () => select(s.getState()));
}

// The public surface, unchanged for callers of ./store.
export type * from "./types";
export { STAGE_NAME, clearStash, errorText } from "./shared";
export { volumeWritable, type VolumeGesture, type VolumeView } from "./slices/volume";

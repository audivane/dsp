// App state fed by daemon events. The daemon is the authority: everything
// shown comes from `config`/`status`/… as the daemon echoes them. The only
// local copies are short-lived drafts that keep a drag smooth (EQ handles,
// volume slider) until the daemon's echo replaces them.
//
// Chain and config edits run in order against the daemon's current config
// (`get_config` inside the job). Volume and A/B selection have their own
// queue so they can act on the playing chain during construction. Volume
// writes carry the daemon's revision, which also orders their status echoes.

import { useSyncExternalStore } from "react";
import type { Transport } from "../api/transport";
import type { EngineConfig, EqProfile, FilterDesign, FilterPreset, RateTarget, SetStemsParams, SetVarispeedParams, Status, TunableStage, UpsamplerConfig } from "../api/types";
import { loadSaved } from "../lib/ab/abCustom";
import type { FollowerJob } from "../lib/device/followers";
import { loadEqRange, loadHarmGraph } from "../lib/plot/graphPrefs";
import { MutationQueue } from "../lib/queue";
import { loadSpectrumPrefs } from "../lib/plot/spectrum";
import { loadBrowserLead } from "../lib/browserLead";
import type { StreamLevelEdit } from "../lib/volume/streamVolume";
import { type Throttle, throttleLatest } from "../lib/throttle";
import type { RateKind } from "../lib/upsampling/upsamplerRate";
import { layoutClassNow } from "../lib/layoutClass";
import { setBrowserPlatform } from "../lib/platform";
import { isEngineUi } from "../lib/engineUi";
import { editorAfter, knownView, offersStems, SESSION_VIEW_KEY, startView, visibleView } from "./mainView";
import { EQ_INTERVAL_MS, errorText, loadUi, stash, UI_KEY } from "./shared";
import { abMethods, type AbSlice } from "./slices/ab";
import { blindMethods, type BlindSlice } from "./slices/blind";
import { convolutionMethods, type ConvolutionSlice } from "./slices/convolution";
import { EqGestureState, eqMethods, type EqSlice } from "./slices/eq";
import { followersMethods, type FollowersSlice } from "./slices/followers";
import { harmonicsMethods, type HarmonicsSlice } from "./slices/harmonics";
import { type OutputEqGesture, outputEqMethods, type OutputEqSlice } from "./slices/outputEq";
import { lifecycleMethods, type LifecycleSlice } from "./slices/lifecycle";
import { outputMethods, type OutputSlice } from "./slices/output";
import { overlaysMethods, type OverlaysSlice } from "./slices/overlays";
import { presetsMethods, type PresetsSlice } from "./slices/presets";
import { routingMethods, type RoutingSlice } from "./slices/routing";
import { stagesMethods, type StagesSlice } from "./slices/stages";
import { upsamplingMethods, type UpsamplingSlice } from "./slices/upsampling";
import { varispeedMethods, type VarispeedSlice } from "./slices/varispeed";
import { stemsMethods, type StemsSlice } from "./slices/stems";
import { musicMethods, type MusicStoreSlice } from "./slices/music";
import type { MusicEngineHandle } from "../api/musicMode";
import { VolumeGestureState, volumeMethods, type VolumeSlice, volumeWritable } from "./slices/volume";
import { spectrumStore } from "./spectrum";
import type { AppState, EditorView, StageEdit, StageId, Toast, ViewId } from "./types";

/** The page this browser tab showed before a reload, if any. */
function sessionView(stems: boolean): ViewId | null {
  try {
    return knownView(sessionStorage.getItem(SESSION_VIEW_KEY), stems);
  } catch {
    return null;
  }
}

/**
 * The app's store. The methods live in ./slices (connection, EQ, upsampling,
 * …) and are installed on the prototype below; state and the plumbing every
 * slice uses stay here. Its members are public so the slices can share them:
 * treat them as internal to the store.
 */
export class AppStore {
  state: AppState;
  listeners = new Set<() => void>();
  queue = new MutationQueue();
  controlsQueue = new MutationQueue();
  readonly eqGestures: EqGestureState;
  readonly volumeGestures: VolumeGestureState;
  toastSeq = 0;
  toastTimer: ReturnType<typeof setTimeout> | null = null;
  stop: (() => void) | null = null;
  spectrumSubscribed: boolean | null = null;
  // A pushed status supersedes reads already in flight, including an
  // initial snapshot waiting for slower playlist or device calls.
  private statusOrder = 0;
  private lastStatusOrder = 0;
  beginStatusRead() { return ++this.statusOrder; }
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
    const stems = offersStems(transport.kind);
    const stored = knownView(ui.view, stems);
    setBrowserPlatform(isEngineUi(transport.kind));
    const editor = stored && stored !== "remote" ? visibleView(stored, undefined, transport.kind) as EditorView : "eq";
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
      caps: { presets: null, devices: null, volume: null, perChannel: null, convChain: null, streamVolume: null },
      irInfo: {},
      view: opts.secondary ? editor : startView({ transport: transport.kind, layout: layoutClassNow(), editor, session: sessionView(stems) }),
      editorView: editor,
      spectrum: loadSpectrumPrefs(),
      harmGraph: loadHarmGraph(),
      eqRange: loadEqRange(),
      eqMode: "linked",
      selectedBand: 0,
      eqTarget: null,
      outputEq: null,
      outputEqCap: null,
      outputEqDrafts: {},
      outputEqErrors: {},
      eqDraft: null,
      eqOff: stash<EqProfile>("eq") ?? null,
      autoPreamp: ui.autoPreamp ?? true,
      canUndo: false,
      canRedo: false,
      volumeDraft: null,
      connEpoch: 0,
      volumeFresh: false,
      configEpoch: -1,
      statusEpoch: -1,
      overlays: [],
      overlayRef: Number.isFinite(ui.overlayRef) && (ui.overlayRef ?? 0) >= 10 ? (ui.overlayRef as number) : 1000,
      toast: null,
      clipNoLimiter: false,
      upsOffTarget: stash<RateTarget>("ups") ?? null,
      streamDrafts: {},
      streamMessages: {},
      streamRoutes: {},
      stageDrafts: {},
      varispeedDraft: null,
      varispeedError: null,
      stemsDraft: null,
      stemsError: null,
      stemsModels: null,
      stemsSolo: null,
      followerDrafts: {},
      followerErrors: {},
      followerFresh: {},
      followerConfirm: {},
      deviceConflict: null,
      stageErrors: {},
      crashLoop: false,
      browserLead: loadBrowserLead(),
      stageCaps: { opus: null, pitch: null, crossfeed: null, harmonics: null, limiter: null, tilt: null, volumeSettings: null, ditherKinds: null },
      selfTest: { state: "idle" },
      starting: false,
      startError: null,
      engineRequested: false,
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
      music: null,
    };
    this.eqGestures = new EqGestureState(this);
    this.volumeGestures = new VolumeGestureState(this);
  }

  getState = (): AppState => this.state;

  subscribe = (fn: () => void): (() => void) => {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  };

  set(patch: Partial<AppState>) {
    // Remote never replaces the remembered editor.
    if (patch.view !== undefined) {
      const editorView = editorAfter(patch.view, patch.editorView ?? this.state.editorView, offersStems(this.state.transport));
      patch = { ...patch, editorView };
    }
    this.state = { ...this.state, ...patch };
    if (this.opts.secondary) {
      for (const l of this.listeners) l();
      return;
    }
    if ("view" in patch || "autoPreamp" in patch || "overlayRef" in patch) {
      try {
        localStorage.setItem(UI_KEY, JSON.stringify({ view: this.state.editorView, autoPreamp: this.state.autoPreamp, overlayRef: this.state.overlayRef }));
      } catch {
        /* ignore */
      }
    }
    if ("view" in patch) {
      try {
        sessionStorage.setItem(SESSION_VIEW_KEY, this.state.view);
      } catch {
        /* ignore */
      }
    }
    if ("view" in patch || "spectrum" in patch || "conn" in patch || "status" in patch || "blindRun" in patch) {
      this.syncSpectrumSubscription();
    }
    for (const l of this.listeners) l();
  }

  syncSpectrumSubscription() {
    const { conn, view, spectrum, status, blindRun } = this.state;
    const want = conn === "up" && !status?.ab?.blind && blindRun?.phase !== "running"
      && (view === "visualizer" || (view === "eq" && spectrum.enabled));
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
      this.flushEqThrottle();
      this.flushVolumeThrottle();
      for (const t of this.stageThrottles.values()) if (t.pending) t.flush();
      if (this.varispeedThrottle.pending) this.varispeedThrottle.flush();
      if (this.stemsThrottle.pending) this.stemsThrottle.flush();
      for (const t of this.followerThrottles.values()) if (t.pending) t.flush();
      for (const g of this.outputEqGestures.values()) if (g.throttle.pending) g.throttle.flush();
      await Promise.all([this.queue.drained(), this.controlsQueue.drained()]);
      if (this.overlayChains.size > 0) await Promise.all([...this.overlayChains.values()]);
      const outputEqThrottles = [...this.outputEqGestures.values()].map((g) => g.throttle);
      const stagePending = [...this.stageThrottles.values(), ...this.followerThrottles.values(), ...outputEqThrottles].some((t) => t.pending);
      if (this.queue.idle && this.controlsQueue.idle && !this.eqThrottlePending() && !this.volumeThrottlePending() && !this.varispeedThrottle.pending && !this.stemsThrottle.pending && !stagePending && this.overlayChains.size === 0) return;
    }
  }

  /**
   * Apply a status read or pushed under connection `epoch`. One rule keeps
   * an old level out: only the live connection's status counts, and its
   * volume replaces the held one unless it is older (the same daemon
   * instance with a lower revision: a late reply or snapshot).
   */
  applyStatus(status: Status, epoch = this.state.connEpoch, order = this.beginStatusRead()) {
    if (epoch !== this.state.connEpoch || order < this.lastStatusOrder) return;
    this.lastStatusOrder = order;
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
      (prev && (prev.graph_rate !== status.graph_rate || prev.output_rate !== status.output_rate))
    ) {
      spectrumStore.clear();
    }
    const caps = this.state.caps;
    const hasVolume = volume !== null;
    const capsNow = caps.volume === hasVolume ? caps : { ...caps, volume: hasVolume };
    const patch: Partial<AppState> = { status, volumeFresh, caps: capsNow, statusEpoch: epoch };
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

  // Fields the slices' methods share with this file.
  /** `config.device` the device list was last read for (its `active` flags). */
  devicesFor: string | null = null;
  lastCustomDesign: FilterDesign | null = null;
  /** Tunable cascade rows a smaller ratio dropped at the output end, nearest it first: a larger one restores them. */
  tunableSpare: TunableStage[] = [];
  /** The preset (Recommended included) that played before Custom: Preset returns to it. */
  presetBeforeCustom: string | null = null;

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

  stemsPending: SetStemsParams | null = null;
  stemsDragging = false;
  stemsThrottle: Throttle<true> = throttleLatest(() => this.flushStems(), EQ_INTERVAL_MS);

  /** Your music: the demo engine while the mode is on. */
  musicEngine: MusicEngineHandle | null = null;
  musicUnsub: (() => void) | null = null;
  /** Bumped by every enter and leave: an older load disposes its engine and does nothing. */
  musicEnterToken = 0;
  musicAutoDone = false;
  /** The page shown before Your music opened, to return to. */
  musicPrevView: ViewId | null = null;

  /** The engine kept a blind mask from a run this app lost (a dropped connection). */
  blindMaskStale = false;

  /** Bumped with every stream list (event or read): a `set_stream_volume`
   *  answer older than the newest list must not overwrite it. */
  streamsSeq = 0;
  streamThrottles = new Map<number, Throttle<true>>();
  streamPending = new Map<number, StreamLevelEdit>();
  streamDragging = new Set<number>();
  /** Per-stream request number for Windows route edits. */
  streamRouteSeq = 0;

  followerPending = new Map<string, FollowerJob>();
  followerThrottles = new Map<string, Throttle<true>>();
  followerDragging = new Set<string>();
  /** Follower IDs the engine refused an edit for (removed or replaced): later queued edits for them are dropped. IDs are never reused. */
  staleFollowerIds = new Set<string>();
  /** A new edit token after parking, even if the same output ID returns. */
  followerEdits = new Map<string, { outputId?: string }>();

  /** Per follower `output_id`: its EQ gesture (undo, throttle, pending edits). */
  outputEqGestures = new Map<string, OutputEqGesture>();
  /** The EQ target a drag began on (undefined: no drag). A drag never moves to another target. */
  eqDragTarget: string | null | undefined = undefined;
  /** `get_output_eq` reads and `set_output_eq` writes are numbered as sent; an answer older than the last applied is dropped. */
  outputEqSeq = 0;
  outputEqApplied = 0;
  outputEqRefresh: Promise<void> | null = null;
  outputEqRefreshAgain = false;
}

export interface AppStore extends
  LifecycleSlice, EqSlice, ConvolutionSlice, UpsamplingSlice, OutputSlice, StagesSlice, HarmonicsSlice, VarispeedSlice, StemsSlice, VolumeSlice, OverlaysSlice, PresetsSlice, AbSlice, BlindSlice, RoutingSlice, FollowersSlice, OutputEqSlice, MusicStoreSlice {}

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
  stemsMethods,
  volumeMethods,
  overlaysMethods,
  presetsMethods,
  abMethods,
  blindMethods,
  routingMethods,
  followersMethods,
  outputEqMethods,
  musicMethods,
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

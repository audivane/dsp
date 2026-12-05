// The store's state and the types its methods take and return (split from store.ts).

import type { AppImageSetup, AppUpdateState, ConnState, IrInfo, Transport } from "../api/transport";
import type { ChainConfig, CircuitPreset, DeviceInfo, EngineConfig, EqProfile, FilterDesign, FilterPreset, HarmonicsConfig, HarmonicsPreset, HarmonicsSystem, LevelMatch, NowPlaying, PresetInfo, RateTarget, SelfTestResult, Status, StreamInfo, UpsamplerConfig, VarispeedConfig } from "../api/types";
import type { BlindButton, BlindPlan, TrialRecord } from "../lib/abBlind";
import type { CustomSel, SavedCustomB } from "../lib/abCustom";
import type { EqSection } from "../lib/chain";
import type { FollowerPatch } from "../lib/followers";
import type { EqRange, HarmGraphPrefs } from "../lib/graphPrefs";
import type { Overlay } from "../lib/overlays";
import type { SpectrumPrefs } from "../lib/spectrum";
import type { StreamLevelEdit, StreamMessage } from "../lib/streamVolume";
import type { RateKind } from "../lib/upsamplerRate";

/** An upsampler edit: the fields to change (a preset clears the design, a design the preset). */
export type UpsamplerPatch = Partial<UpsamplerConfig>;

/** An EQ edit as a function of the EQ it applies to. */
export type EqEdit = (eq: EqProfile | null) => EqProfile | null;

export type ViewId = "eq" | "conv" | "ups" | "out" | "routing" | "ab" | "device" | StageId;

/**
 * The effect stages with a targeted setter each. A stage's view id is its
 * id, so the sidebar item and the view share one name.
 */
export type StageId = "dc_block" | "pitch" | "crossfeed" | "harmonics" | "limiter";

/** What each stage's setter takes, as the chain holds it. */
export interface StageValues {
  dc_block: ChainConfig["dc_block"] | null;
  pitch: ChainConfig["pitch"];
  crossfeed: ChainConfig["crossfeed"] | null;
  harmonics: ChainConfig["harmonics"] | null;
  limiter: ChainConfig["limiter"];
}

export type StageEdit<K extends StageId> = (cur: StageValues[K]) => StageValues[K];

/** Where an inline error is shown: a stage, or a settings group. */
export type ErrorSlot = StageId | "volume" | "eq";

export interface Caps {
  /** null = not known yet. */
  presets: boolean | null;
  devices: boolean | null;
  volume: boolean | null;
  perChannel: boolean | null;
  convChain: boolean | null;
  /** The engine runs fractional and decimating rates (`{rate}` and
   *  `max_rate_any` targets): its status reports `rate_ratio`. */
  rationalRates: boolean | null;
  /** `set_stream_volume`: its streams report `volume_db`, or the call
   *  was refused as unknown (false). */
  streamVolume: boolean | null;
  /** `resolve_design` and `check_design` (filter design v2): false once
   *  the engine refused them as unknown. */
  designs?: boolean | null;
}

export interface Toast {
  id: number;
  text: string;
  tone: "info" | "error";
}

export interface SelfTestState {
  state: "idle" | "running" | "done" | "error";
  result?: SelfTestResult;
  error?: string;
}

export interface VolumeDraft {
  volume_db: number;
  balance_db: number;
  muted: boolean;
}

export interface AppState {
  transport: Transport["kind"];
  conn: ConnState;
  connDetail: string | null;
  everConnected: boolean;
  config: EngineConfig | null;
  status: Status | null;
  streams: StreamInfo[];
  nowPlaying: NowPlaying | null;
  presets: PresetInfo[];
  devices: DeviceInfo[];
  caps: Caps;
  irInfo: Record<string, IrInfo | null>;
  view: ViewId;
  spectrum: SpectrumPrefs;
  /** The Harmonics page's plot settings (tone, level, ranges, zoom, sweeps). */
  harmGraph: HarmGraphPrefs;
  /** The EQ graph's frequency range. */
  eqRange: EqRange;
  eqMode: EqSection;
  selectedBand: number;
  eqDraft: EqProfile | null;
  /** The EQ shown and edited while it is off (kept here; power on sends it). */
  eqOff: EqProfile | null;
  autoPreamp: boolean;
  canUndo: boolean;
  canRedo: boolean;
  volumeDraft: VolumeDraft | null;
  /** Bumped at every connection change. Status read or pushed under an
   *  older one is dropped, and the sliders are keyed by it, so a drag or
   *  wheel from before a reconnect cannot commit afterwards. */
  connEpoch: number;
  /** The held status volume is current enough to write from: read on this
   *  connection, and not refused as stale since. Until then volume, balance
   *  and mute show no level and send nothing. */
  volumeFresh: boolean;
  /** Curves drawn behind the EQ: targets, preference bounds, measurements. */
  overlays: Overlay[];
  /** Overlays are normalised at this frequency (Hz) before their own offset. */
  overlayRef: number;
  toast: Toast | null;
  /** The quantizer clipped while the limiter was off (cleared when the
   *  limiter comes on or the warning is dismissed). */
  clipNoLimiter: boolean;
  /** The limiter mode picked or last used while it is off (power on restores it). */
  /** The rate target shown and kept while upsampling is off (power on uses it). */
  upsOffTarget: RateTarget | null;
  /** Per stream node: a level or mute on its way, shown until the answer. */
  streamDrafts: Record<number, StreamLevelEdit>;
  /** Per stream node: the engine's refusal, or a note on the level it
   *  played at, shown beside that stream's volume. */
  streamMessages: Record<number, StreamMessage>;
  /** Drafts of stage edits on their way (a slider drag), shown until the echo. */
  stageDrafts: Partial<{ [K in StageId]: StageValues[K] }>;
  /** A varispeed edit on its way (a slider drag), shown until the echo. */
  varispeedDraft: VarispeedConfig | null;
  /** The daemon's refusal of the last `set_varispeed`. */
  varispeedError: string | null;
  /** Per follower device: an edit on its way (a slider drag), shown until the echo. */
  followerDrafts: Record<string, FollowerPatch>;
  /** Per follower device: the daemon's refusal of its last `set_follower`
   *  ("" for an add that did not go through). */
  followerErrors: Record<string, string>;
  /** The main device was asked to move to this follower's device: refused
   *  until the follower is removed (the Device page offers to do that). */
  deviceConflict: string | null;
  /** The daemon's refusal of the last edit, shown next to its controls. */
  stageErrors: Partial<Record<ErrorSlot, string>>;
  /** Per stage: the engine has it (true), lacks it (false), or not known yet (null). */
  stageCaps: Record<StageId | "tilt" | "volumeSettings" | "ditherKinds", boolean | null>;
  selfTest: SelfTestState;
  starting: boolean;
  startError: string | null;
  /** The engine starts at login (null: not known). */
  engineAtLogin: boolean | null;
  engineAtLoginError: string | null;
  /** This app's version (null until known, or in an app that cannot tell). */
  appVersion: string | null;
  /** An upgrade of the app: "ready" relaunches once the user leaves the
   *  window, "failed" could not relaunch (restart by hand). */
  updatePending: AppUpdateState | null;
  /** Running from the AppImage: its per-user setup offer (null otherwise). */
  appImage: AppImageSetup | null;
  /** The AppImage's setup is running. */
  installing: boolean;
  /** The update banner was closed for this engine version ("pending": the
   *  restart notice without a version difference). */
  updateDismissed: string | null;
  /** "Restart" in the update banner is in progress. */
  restarting: boolean;
  /** The daemon's refusal of the last upsampler edit, shown next to the
   *  controls; cleared by the next edit that goes through. */
  upsamplerError: string | null;
  /** An upsampler change the engine is still working on: a custom
   *  design's check, then the `set_upsampler` the engine answers once the
   *  filter is designed (up to tens of seconds for the longest kernels).
   *  `since`: when it started (ms, `Date.now()`); `waiting`: the call
   *  timed out, so the app is asking again for the outcome. */
  upsBuilding: { since: number; waiting: boolean } | null;
  /** Counts finished upsampler builds: a design check that failed while
   *  one ran is made again once it is done. */
  upsBuilds: number;
  /** The last filter preset used, so Custom → Preset returns to it (the
   *  manual design stays in the config while a preset runs). */
  lastUpsPreset: FilterPreset | null;
  /** The last rate target of each kind, so switching kinds and back
   *  returns to it. */
  lastUpsTargets: Partial<Record<RateKind, RateTarget>>;
  /** A custom design that does not play: it failed the check or the
   *  engine refused it. What played before keeps playing until the design
   *  is fixed (each edit is checked and sent) or discarded. */
  upsDraft: UpsamplerConfig | null;
  /** Catalogue expansions read with `resolve_design`, by name: what a
   *  custom design's `based_on` is compared against ("Modified from"). */
  designBases: Record<string, FilterDesign>;
  /** The built-in harmonics presets, once fetched (`[]`: the engine has none). */
  harmonicsPresets: HarmonicsPreset[] | null;
  /** The built-in harmonics system presets (whole stages), once fetched (`[]`: the engine has none). */
  harmonicsSystems: HarmonicsSystem[] | null;
  /** The loaded Harmonics settings and the current IDs of their devices. */
  harmonicsEditorOrigin?: { config: HarmonicsConfig; system?: HarmonicsSystem; deviceIds: Record<string, string | null> } | null;
  /** The built-in runtime circuit presets, once fetched (`[]`: the engine has none). */
  harmonicsCircuitPresets: CircuitPreset[] | null;
  /** The blind test in the A/B view: running, or its result until closed. */
  blindRun: BlindRun | null;
  /**
   * The A/B view's side-B editor: changes not applied yet, or null when
   * the rows show side B as it plays.
   */
  abCustomSel: CustomSel | null;
  /** Named custom Bs this viewer saved (browser storage, not the engine config). */
  abCustomSaved: SavedCustomB[];
}

/** A blind test (ABX or blind A/B) and, once over, its outcome. */
export interface BlindRun {
  phase: "running" | "done" | "abandoned";
  plan: BlindPlan;
  /** What sides A and B are, as the view names them. */
  sideA: string;
  sideB: string;
  level: LevelMatch;
  secretHex: string;
  commitment: string;
  /** The hidden side of each trial; never shown before the run ends. */
  truths: readonly ("A" | "B")[];
  /** 0-based index of the trial being answered. */
  trial: number;
  /** The button playing in this trial (null: none pressed yet). */
  playing: BlindButton | null;
  trialStart: number;
  switches: number;
  records: TrialRecord[];
  startedAt: string;
  endedAt: string | null;
  /** Why the run ended early (abandoned runs are never scored). */
  reason: string | null;
  /** Chains and A/B config at the start: any change voids the run. */
  fingerprint: string;
  /** Status has shown the mask set; later losing it ends the run. */
  maskSeen: boolean;
}

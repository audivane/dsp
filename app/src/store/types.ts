import type { MusicOrigin, MusicSnapshot, MusicSystemInfo } from "../api/musicMode";
import type { AppImageSetup, AppUpdateState, ConnState, IrInfo, Transport } from "../api/transport";
import type { ChainConfig, CircuitPreset, DeviceInfo, EngineConfig, EqProfile, FilterDesign, FilterPreset, HarmonicsConfig, HarmonicsPreset, HarmonicsSystem, LevelMatch, NowPlaying, OutputEqState, PresetInfo, RateTarget, SelfTestResult, Status, StreamInfo, UpsamplerConfig, VarispeedConfig, StemsConfig, StemsModelInfo } from "../api/types";
import type { BlindButton, BlindPlan, TrialRecord } from "../lib/ab/abBlind";
import type { CustomSel, SavedCustomB } from "../lib/ab/abCustom";
import type { EqSection } from "../lib/chain";
import type { FollowerPatch } from "../lib/device/followers";
import type { StemsSolo } from "../lib/stems";
import type { EqRange, HarmGraphPrefs } from "../lib/plot/graphPrefs";
import type { Overlay } from "../lib/plot/overlays";
import type { SpectrumPrefs } from "../lib/plot/spectrum";
import type { StreamLevelEdit, StreamMessage } from "../lib/volume/streamVolume";
import type { StreamRoute } from "../lib/device/windowsRouting";
import type { RateKind } from "../lib/upsampling/upsamplerRate";
import type { BrowserLeadSetting } from "../lib/browserLead";

/** A preset clears the design; a design clears the preset. */
export type UpsamplerPatch = Partial<UpsamplerConfig>;

export type EqEdit = (eq: EqProfile | null) => EqProfile | null;

export type EditorView = "eq" | "files" | "codec" | "speaker" | "conv" | "ups" | "out" | "visualizer" | "routing" | "ab" | "device" | "stems" | "music" | "player" | StageId;

/**
 * Remote is a page like the others, so view-bound work (such as the EQ spectrum)
 * stops while it shows.
 */
export type ViewId = EditorView | "remote";

/** A stage's view id matches its id so sidebar items and views share one name. */
export type StageId = "opus" | "pitch" | "crossfeed" | "harmonics" | "limiter";

export interface StageValues {
  opus: ChainConfig["codec"] | null;
  pitch: ChainConfig["pitch"];
  crossfeed: ChainConfig["crossfeed"] | null;
  harmonics: ChainConfig["harmonics"] | null;
  limiter: ChainConfig["limiter"];
}

export type StageEdit<K extends StageId> = (cur: StageValues[K]) => StageValues[K];

export type ErrorSlot = StageId | "volume" | "eq";

export interface Caps {
  /** null = not known yet. */
  presets: boolean | null;
  devices: boolean | null;
  volume: boolean | null;
  perChannel: boolean | null;
  convChain: boolean | null;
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

/** What an older engine's follower and the main output were when its card asked how loud to turn it on. */
export interface FollowerConfirm {
  volume_db: number;
  /** Whether it follows the main volume (null: the engine cannot). */
  follows: boolean | null;
  main_db: number;
  muted: boolean;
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
  /** Open the measured crossfeed editor without applying a mode change. */
  viewSection?: "binaural";
  /**
   * The editor the app returns to: the last one shown, kept while Remote
   * shows, and the one stored for the next start.
   */
  editorView: EditorView;
  spectrum: SpectrumPrefs;
  harmGraph: HarmGraphPrefs;
  eqRange: EqRange;
  eqMode: EqSection;
  selectedBand: number;
  /** Whose EQ the EQ page shows and edits: null for the main output, else
   *  a follower's `output_id`. Edits, drafts, drags and undo stay bound to
   *  it; it never falls back to the main output on its own. */
  eqTarget: string | null;
  /** The followers' EQ ownership from `get_output_eq` (null: not read yet). */
  outputEq: OutputEqState | null;
  /** `get_output_eq`: supported (true), refused as unknown (false), unknown (null). */
  outputEqCap: boolean | null;
  outputEqDrafts: Record<string, EqProfile | null>;
  outputEqErrors: Record<string, string>;
  eqDraft: EqProfile | null;
  /** EQ edited while off; power on sends it. */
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
  /** The `connEpoch` the held config and status were read under (-1: none
   *  yet). Behind `connEpoch`, they are from before a reconnect: shown, but
   *  never claimed as what plays now. */
  configEpoch: number;
  statusEpoch: number;
  /** Curves drawn behind the EQ: targets, preference bounds, measurements. */
  overlays: Overlay[];
  /** Overlays are normalised at this frequency (Hz) before their own offset. */
  overlayRef: number;
  toast: Toast | null;
  /** The quantizer clipped while the limiter was off (cleared when the
   *  limiter comes on or the warning is dismissed). */
  clipNoLimiter: boolean;
  /** Rate target kept while upsampling is off; power on uses it. */
  upsOffTarget: RateTarget | null;
  streamDrafts: Record<number, StreamLevelEdit>;
  streamMessages: Record<number, StreamMessage>;
  /** Per stream node: pending or last requested Windows route, to show live versus switch/restart. */
  streamRoutes: Record<number, StreamRoute>;
  stageDrafts: Partial<{ [K in StageId]: StageValues[K] }>;
  varispeedDraft: VarispeedConfig | null;
  varispeedError: string | null;
  stemsDraft: StemsConfig | null;
  stemsError: string | null;
  /** Soloed stems and mutes to restore (window-local, not persisted). */
  stemsSolo: StemsSolo | null;
  stemsModels: StemsModelInfo[] | null;
  followerDrafts: Record<string, FollowerPatch>;
  /** Followers this window added that are still muted, by device: their
   *  card offers a clear first "Turn on". */
  followerFresh: Record<string, true>;
  /** Followers on an engine without output IDs whose card asks how loud to turn them on, by device: what was true when asked. */
  followerConfirm: Record<string, FollowerConfirm>;
  /** Per follower device ("" for an add that did not go through). */
  followerErrors: Record<string, string>;
  /** The main device was asked to move to this follower's device: refused
   *  until the follower is removed (the Device page offers to do that). */
  deviceConflict: string | null;
  stageErrors: Partial<Record<ErrorSlot, string>>;
  /** The in-page engine stopped auto-restarting after repeated crashes. */
  crashLoop: boolean;
  browserLead: BrowserLeadSetting;
  /** Per stage: supported (true), unsupported (false), unknown (null). */
  stageCaps: Record<StageId | "tilt" | "volumeSettings" | "ditherKinds", boolean | null>;
  selfTest: SelfTestState;
  starting: boolean;
  startError: string | null;
  engineRequested?: boolean;
  engineAtLogin: boolean | null;
  engineAtLoginError: string | null;
  appVersion: string | null;
  /** "ready" relaunches once the user leaves the window; "failed" requires manual restart. */
  updatePending: AppUpdateState | null;
  appImage: AppImageSetup | null;
  installing: boolean;
  /** Engine version dismissed from the update banner ("pending" for restart notice without version diff). */
  updateDismissed: string | null;
  restarting: boolean;
  upsamplerError: string | null;
  /** Active upsampler build (`since`: ms via `Date.now()`; `waiting`: call timed out, polling outcome). */
  upsBuilding: { since: number; waiting: boolean } | null;
  /** Counts finished upsampler builds so a design check that failed mid-build retries once done. */
  upsBuilds: number;
  /** Last filter preset used, so Custom -> Preset returns to it while manual design stays in config. */
  lastUpsPreset: FilterPreset | null;
  lastUpsTargets: Partial<Record<RateKind, RateTarget>>;
  /** Custom design that failed check or was refused; previous design keeps playing until fixed or discarded. */
  upsDraft: UpsamplerConfig | null;
  /** Catalogue expansions from `resolve_design`, by name, for "Modified from" comparison. */
  designBases: Record<string, FilterDesign>;
  harmonicsPresets: HarmonicsPreset[] | null;
  harmonicsSystems: HarmonicsSystem[] | null;
  harmonicsEditorOrigin?: { config: HarmonicsConfig; system?: HarmonicsSystem; deviceIds: Record<string, string | null> } | null;
  harmonicsCircuitPresets: CircuitPreset[] | null;
  blindRun: BlindRun | null;
  /** Unapplied side-B edits in the A/B view; null when rows match playing side B. */
  abCustomSel: CustomSel | null;
  /** Saved custom Bs in browser storage (not engine config). */
  abCustomSaved: SavedCustomB[];
  /** Null while the browser demo is simulated. */
  music: MusicUiState | null;
}

export interface BlindRun {
  phase: "running" | "done" | "abandoned";
  plan: BlindPlan;
  sideA: string;
  sideB: string;
  level: LevelMatch;
  secretHex: string;
  commitment: string;
  /** Hidden side of each trial; never shown before the run ends. */
  truths: readonly ("A" | "B")[];
  /** 0-based index of the active trial. */
  trial: number;
  playing: BlindButton | null;
  trialStart: number;
  switches: number;
  records: TrialRecord[];
  startedAt: string;
  endedAt: string | null;
  /** Abandoned runs are never scored. */
  reason: string | null;
  /** Chains and A/B config at the start: any change voids the run. */
  fingerprint: string;
  /** Status has shown the mask set; later losing it ends the run. */
  maskSeen: boolean;
  /** Export `origin` block for "Your music". */
  origin?: MusicOrigin | null;
}

export interface MusicUiState {
  /** Why this device or browser cannot run it; null when supported. */
  refused: string | null;
  loading: boolean;
  snap: MusicSnapshot | null;
  systems: MusicSystemInfo[];
  error: string | null;
}

import { DEFAULT_ALSA_PERIODS, DEFAULT_QUANTUM } from "../../lib/device/bufferSize";
// The in-memory daemon's state, constructor and plumbing. Its methods live in
// the modules beside this one and are installed on the prototype below.

import { B, DEVICES, MOCK_APP_VERSION, ROOM, clone, mockMeasurement, newInstance } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { DEFAULT_MAX_FOLLOWERS, liveFollowers } from "../../lib/device/followers";
import { FLAT_PATCH } from "../../lib/ab/abPatch";
import { abMethods, type AbSlice } from "./ab";
import { eventsMethods, type EventsSlice } from "./events";
import { handleMethods, type HandleSlice } from "./handle";
import { abHandleMethods, type AbHandleSlice } from "./handleAb";
import { bundleHandleMethods, type BundleHandleSlice } from "./handleBundle";
import { chainHandleMethods, type ChainHandleSlice } from "./handleChain";
import { configHandleMethods, type ConfigHandleSlice } from "./handleConfig";
import { designHandleMethods, type DesignHandleSlice } from "./handleDesign";
import { devicesHandleMethods, type DevicesHandleSlice } from "./handleDevices";
import { harmonicsHandleMethods, type HarmonicsHandleSlice } from "./handleHarmonics";
import { miscHandleMethods, type MiscHandleSlice } from "./handleMisc";
import { presetsHandleMethods, type PresetsHandleSlice } from "./handlePresets";
import { streamsHandleMethods, type StreamsHandleSlice } from "./handleStreams";
import { volumeHandleMethods, type VolumeHandleSlice } from "./handleVolume";
import { MockHarmonicsFits } from "./harmonicsFit";
import { metersMethods, type MetersSlice } from "./meters";
import { outputEqMethods, type OutputEqMockSlice } from "./outputEq";
import { presetsMethods, type PresetsSlice } from "./presets";
import { profileAutoPreampDb } from "../../lib/eq/eqmath";
import { ratesMethods, type RatesSlice } from "./rates";
import { statusMethods, type StatusSlice } from "./status";
import { streamsMethods, type StreamsSlice } from "./streams";
import { type AbSide, type ChainConfig, type DaemonEvent, type EngineConfig, type FollowerConfig, type NowPlaying, type OverloadReport, type SinkChoice, type StreamInfo, type VolumeStatus, VOLUME_MIN_DB } from "../types";
import { type MockPreset, baseChain, chainB, eqProfile, flatChain, presetKey, sameDevice } from "./model";
import { type OverlayData, BUILTIN_TARGETS, OVERLAY_COLOURS } from "../../lib/plot/overlays";
import { upsamplerMethods, type UpsamplerSlice } from "./upsampler";
import { validationMethods, type ValidationSlice } from "./validation";
import { volumeMethods, type VolumeSlice } from "./volume";
import { musicMethods, type MusicSaved, type MusicSlice } from "./music";
import type { MusicDelegate } from "../musicMode";
import { demoStems } from "./stems";

export type Listener = (e: DaemonEvent) => void;

export class MockDaemon {
  config: EngineConfig;
  /** Keyed by `presetKey(part, name)`. */
  presets = new Map<string, MockPreset>();
  /** When each stream started playing (a counter), for the arbiter's
   * first-started rule. Kept while it plays, across sink moves. */
  startedAt = new Map<number, number>();
  /** `harmonics_live`: frames counted, and the clock the mock's music follows. */
  liveSeq = 0;
  harmonicsFits = new MockHarmonicsFits();
  liveStart = Date.now();
  startSeq = 0;
  streamList: StreamInfo[] = [];
  nowPlaying: NowPlaying | null;
  volume: VolumeStatus = {
    volume_db: -12, balance_db: 0, muted: false, min_db: VOLUME_MIN_DB, max_db: 0,
    software_db: -12, ceiling_db: null,
    sink_volume: "ignore", guard: "off", blocked: 0, last_blocked: null,
  };
  abSide: AbSide = "a";
  /** The blind mask (`ab_blind`): status hides the side. */
  abBlind = false;
  released = false;
  running: boolean;
  /** `Status.overload`: the fallback in effect after a simulated overload. */
  overload: OverloadReport | null = null;
  /** Source rates where the request overloaded (the per-rate fallback's `cause: overload`). */
  trippedRates: number[] = [];
  overloadEpisodes = 0;
  /** `VolumeStatus.instance`: new on every (re)start. */
  instance = newInstance();
  /** `VolumeStatus.revision`: bumped on every change of the level state. */
  revision = 1;
  /** Leave out `instance`/`revision`, like a daemon that predates them. */
  legacyVolume = false;
  /** No `set_stream_volume` and no `StreamInfo.volume_db`, like a daemon
   *  that predates them. */
  legacyStreamVolume = false;
  /** `status.version`; the mock app is MOCK_APP_VERSION (`?engine_version=` to differ). */
  engineVersion: string;
  /** Overlay files, as the app process would keep them on disk. */
  overlays = new Map<string, OverlayData>();
  listeners = new Set<Listener>();
  connListeners = new Set<(up: boolean) => void>();
  meterTimer: ReturnType<typeof setInterval> | null = null;
  phase = 0;
  tickCount = 0;
  spectrumEnabled = false;
  clipped = 0;
  clippedCh = [0, 0];
  lastStatusJson = "";
  latency = 40;
  /** Limiter telemetry: running event total, held automatic headroom, in reduction. */
  limEvents = 0;
  limHeadroom = 0;
  /** `Status.limiter_held_db`: the held headroom while the limiter is in the path. */
  limHeld = 0;
  limReducing = false;
  /** Followers: when each one (re)started, for its opening → locking → locked walk. */
  followerSince = new Map<string, number>();
  /** Follower devices reported `lost` (tests, `?follower_lost=`). */
  lostFollowers = new Set<string>();
  /** The clock the follower walk reads (tests replace it). */
  followerClock: () => number = () => Date.now();
  /** No follower IDs, no `get_output_eq`/`set_output_eq`, and a follower
   *  added unmuted at 0 dB on its own volume, like a daemon that predates them. */
  legacyFollowers = false;
  /** The last follower ID issued (IDs are never reused). */
  outputSeq = 0;
  /** Counts config changes: the output EQ revision. */
  configRev = 0;
  /** `Status.error`: a recoverable engine error while the streams keep playing. */
  engineError: string | null = null;
  /** `Status.xruns`: dropouts since the engine started. */
  xruns = 0;
  /** "Your music" (browser demo): the attached engine, null when the demo is simulated. */
  music: MusicDelegate | null = null;
  /** What entering "Your music" set aside. */
  musicSaved: MusicSaved | null = null;

  constructor(opts: { running?: boolean; apps?: boolean; split?: boolean; overlays?: boolean | "none"; device?: string; engineVersion?: string; playRate?: number; legacyStreamVolume?: boolean; followers?: string[]; legacyFollowers?: boolean; stemsDemo?: boolean } = {}) {
    this.legacyStreamVolume = opts.legacyStreamVolume ?? false;
    this.legacyFollowers = opts.legacyFollowers ?? false;
    this.running = opts.running ?? true;
    this.engineVersion = opts.engineVersion ?? MOCK_APP_VERSION;
    if (opts.overlays !== "none") {
      const measured = mockMeasurement();
      this.overlays.set(measured.name, measured);
    }
    if (opts.overlays === true && BUILTIN_TARGETS[0]) {
      const target = BUILTIN_TARGETS[0];
      this.overlays.set(target.name, { ...target, view: { colour: OVERLAY_COLOURS[0], visible: true, offset_db: 0, predicted: false } });
    }
    const chain = baseChain();
    if (opts.split && chain.eq) {
      chain.eq.right = { enabled: true, preamp_db: 0, bands: [B("peaking", 138, -4.0, 3.0)] };
      chain.eq.preamp_db = Math.floor(profileAutoPreampDb(chain.eq, 48000) * 10) / 10 || 0;
    }
    this.config = {
      device: (opts.device && DEVICES.find((d) => d.card === opts.device || sameDevice(d, opts.device!))?.id) || DEVICES[0].id,
      formats: ["s32", "s24", "s24_3", "s16"],
      dsp_enabled: true,
      chain,
      ab: { b: { patch: FLAT_PATCH }, label: "Flat", chain_b: flatChain(), level: { mode: "analytic", weighting: "k" }, headroom: { mode: "auto" } },
      rate: { follow_source: true, allowed_rates: [44100, 48000, 88200, 96000, 176400, 192000], default_rate: 48000, conflict: "keep_current", bypass_resampler: "engine" },
      quantum: DEFAULT_QUANTUM,
      alsa_periods: DEFAULT_ALSA_PERIODS,
      routing: opts.apps ? { mode: "apps", rules: [{ app: "Strawberry", sink: "dsp" }] } : { mode: "system" },
      volume: {
        volume_db: -12, balance_db: 0, muted: false, max_volume_db: null,
        sink_volume: "ignore", guard: { mode: "off", max_rise_db_per_s: 6, stream_max_db: null },
      },
      varispeed: { enabled: false, speed: 1, ramp_ms: 200, keep_pitch: false },
      device_lost: "pause",
      outputs: { followers: [], keep_dac_awake: false, max_followers: DEFAULT_MAX_FOLLOWERS },
      channel_workers: true,
      custom_circuit_expert: false,
      active_preset: "HD650 AutoEQ",
      active_part_presets: { eq: "HD650 AutoEQ" },
    };
    if (opts.stemsDemo) this.config.stems = demoStems();
    if (this.legacyFollowers) Reflect.deleteProperty(this.config.outputs, "max_followers");
    // Preloaded followers (`?followers=USB,SPK`): cards other than the main one.
    const { followers } = this.config.outputs;
    for (const card of opts.followers ?? []) {
      const enabled = followers.length < DEFAULT_MAX_FOLLOWERS;
      if (!enabled && this.legacyFollowers) break;
      const d = DEVICES.find((x) => x.card === card || x.id === card);
      if (d && d.id !== this.config.device && !followers.some((f) => f.device === d.id)) {
        followers.push({ device: d.id, enabled, trim_ms: 0, volume_db: 0, follow_volume: false } as FollowerConfig);
      }
    }
    this.assignOutputIds(this.config.outputs.followers);
    // Already playing (and locked) when the preview opens.
    for (const f of liveFollowers(this.config.outputs)) this.followerSince.set(f.device, Date.now() - 60_000);
    const now = Math.floor(Date.now() / 1000);
    this.presets.set(presetKey(undefined, "HD650 AutoEQ"), { version: 1, name: "HD650 AutoEQ", chain: clone(chain), modified_unix: now - 86400 * 3 });
    const room = baseChain();
    room.eq = eqProfile("Room + bass shelf", ROOM);
    this.presets.set(presetKey(undefined, "Room + bass shelf"), { version: 1, name: "Room + bass shelf", chain: room, modified_unix: now - 86400 * 12 });
    this.presets.set(presetKey(undefined, "Flat"), { version: 1, name: "Flat", chain: flatChain(), modified_unix: now - 86400 * 40 });
    // Each page's own: two EQs to switch between, an upsampling setting.
    this.presets.set(presetKey("eq", "HD650 AutoEQ"), { version: 1, name: "HD650 AutoEQ", part: "eq", chain: clone(chain), modified_unix: now - 86400 * 3 });
    this.presets.set(presetKey("eq", "Room + bass shelf"), { version: 1, name: "Room + bass shelf", part: "eq", chain: clone(room), modified_unix: now - 86400 * 12 });
    const desk = clone(chain);
    desk.upsampler = { ...desk.upsampler, target: { ratio: 4 } } as typeof desk.upsampler;
    this.presets.set(presetKey("upsampling", "Desk ×4"), { version: 1, name: "Desk ×4", part: "upsampling", chain: desk, modified_unix: now - 86400 * 5 });
    this.streams = [
      { node: 81, app_name: "Strawberry", binary: "strawberry", media_name: "Example track", rate: opts.playRate ?? 44100, channels: 2, format: "S24LE", sink: "dsp", volume: 1, muted: false, volume_db: 0 },
      { node: 94, app_name: "Firefox", binary: "firefox", media_name: "YouTube", rate: 48000, channels: 2, format: "F32LE", sink: null, volume: 1, muted: false, volume_db: 0 },
      { node: 102, app_name: "Discord", binary: "Discord", media_name: "Voice", rate: 48000, channels: 2, format: "F32LE", sink: null, volume: 0.8, muted: false, volume_db: -1.94 },
    ];
    this.nowPlaying = { player: "org.mpris.MediaPlayer2.strawberry", title: "Example track", artist: null, album: null, status: "Playing", native_rate: 44100, native_bits: 24 };
    this.applyGain();
  }

  /** The active sink's clients, oldest first (as the arbiter sorts them:
   * the first started wins a conflict it cannot keep). */
  feeding(): StreamInfo[] {
    const sink = this.activeSink();
    const since = (s: StreamInfo) => this.startedAt.get(s.node) ?? 0;
    return this.streams.filter((s) => s.sink !== null && s.sink === sink).sort((a, b) => since(a) - since(b) || a.node - b.node);
  }

  get streams(): StreamInfo[] {
    return this.streamList;
  }

  /** Replace the streams. A stream new to the list starts playing (its age
   * counts from now); one gone from it stopped. Moving sinks, or any other
   * change, keeps a stream's age, as the arbiter keeps a running client's. */
  set streams(next: StreamInfo[]) {
    const playing = new Set(next.map((s) => s.node));
    for (const node of [...this.startedAt.keys()]) if (!playing.has(node)) this.startedAt.delete(node);
    for (const s of next) if (!this.startedAt.has(s.node)) this.startedAt.set(s.node, ++this.startSeq);
    this.streamList = next;
  }

  activeSink(): SinkChoice | null {
    if (this.released) return null;
    const hasDirect = this.streams.some((s) => s.sink === "direct");
    const hasDsp = this.streams.some((s) => s.sink === "dsp");
    return hasDirect && !hasDsp ? "direct" : hasDsp ? "dsp" : null;
  }

  chainOn(): ChainConfig {
    const ab = this.config.ab;
    return this.abSide === "b" && ab ? chainB(ab, this.config.chain) : this.config.chain;
  }

  /** Rate the graph last ran at while something played (for `keep_current`). */
  lastRate = 0;

  abOvers = { a: 0, b: 0 };

  /**
   * A running `ab_measure`. No audio in the mock: it hears about 8 s of
   * music per real second, its running offset wobbling into the estimate,
   * and follows the engine's lock rule (20 s, then within 0.1 dB over the
   * last 10 s, or `max_seconds`).
   */
  abMeasure: { seconds: number; max: number; target: number; offset: number | null; stable: boolean; history: [number, number][]; pair: string; timer: ReturnType<typeof setInterval> } | null = null;
  abMeasureError: string | null = null;
  /** Each card's hardware level, dB (`get_hardware_volume`): a -100..0 dB mixer in 0.5 dB steps. */
  hwLevels = new Map<string, number>();
  /** Mock only: the next measurement hears side B as silent (its no-match path; also `?measure=silent`). */
  measureSilentB = false;

  bad(msg: string): never {
    throw new DaemonError(ErrorCode.INVALID_PARAMS, msg);
  }

  conflict(msg: string): never {
    throw new DaemonError(ErrorCode.BAD_STATE, msg);
  }
}

export interface MockDaemon {
  setEngineError: EventsSlice["setEngineError"];
  setXruns: EventsSlice["setXruns"];
  subscribe: EventsSlice["subscribe"];
  setSpectrumEnabled: EventsSlice["setSpectrumEnabled"];
  onConnection: EventsSlice["onConnection"];
  emit: EventsSlice["emit"];
  emitStatus: EventsSlice["emitStatus"];
  emitConfig: EventsSlice["emitConfig"];
  emitPresets: EventsSlice["emitPresets"];
  snapshot: EventsSlice["snapshot"];
  startEngine: EventsSlice["startEngine"];
  restartEngine: EventsSlice["restartEngine"];
  ensureMeters: EventsSlice["ensureMeters"];
  stop: EventsSlice["stop"];

  volumeStatus: VolumeSlice["volumeStatus"];
  levelChange: VolumeSlice["levelChange"];
  applyGain: VolumeSlice["applyGain"];
  snapshotConfig: VolumeSlice["snapshotConfig"];
  setLevel: VolumeSlice["setLevel"];
  applyVolumeSettings: VolumeSlice["applyVolumeSettings"];

  effectivePolicy: RatesSlice["effectivePolicy"];
  playableRates: RatesSlice["playableRates"];
  openFormats: RatesSlice["openFormats"];
  bypassLanding: RatesSlice["bypassLanding"];
  bypassLadder: RatesSlice["bypassLadder"];
  directPolicy: RatesSlice["directPolicy"];
  directRates: RatesSlice["directRates"];
  sinkRate: RatesSlice["sinkRate"];
  graphRate: RatesSlice["graphRate"];

  perRateEnd: StatusSlice["perRateEnd"];
  status: StatusSlice["status"];
  currentStatus: StatusSlice["currentStatus"];
  outputsStatus: StatusSlice["outputsStatus"];
  validateOutputs: StatusSlice["validateOutputs"];
  syncFollowers: StatusSlice["syncFollowers"];
  checkKeepPitch: StatusSlice["checkKeepPitch"];
  varispeedStatus: StatusSlice["varispeedStatus"];
  admitCpu: StatusSlice["admitCpu"];
  bypassStatus: StatusSlice["bypassStatus"];
  tiltStatus: StatusSlice["tiltStatus"];
  listDevices: StatusSlice["listDevices"];

  autoBudgetDb: UpsamplerSlice["autoBudgetDb"];
  design: UpsamplerSlice["design"];
  mockMagnitude: UpsamplerSlice["mockMagnitude"];
  mockCrossings: UpsamplerSlice["mockCrossings"];
  buildUpsamplerResponse: UpsamplerSlice["buildUpsamplerResponse"];
  responseDesign: UpsamplerSlice["responseDesign"];
  upsamplerRates: UpsamplerSlice["upsamplerRates"];
  checkContext: UpsamplerSlice["checkContext"];

  simulateOverload: AbSlice["simulateOverload"];
  simulateAbOverload: AbSlice["simulateAbOverload"];
  simulateAbOvers: AbSlice["simulateAbOvers"];
  abPair: AbSlice["abPair"];
  abMeasureStart: AbSlice["abMeasureStart"];
  abMeasureEnd: AbSlice["abMeasureEnd"];
  abMeasureLock: AbSlice["abMeasureLock"];
  abMeasureTick: AbSlice["abMeasureTick"];
  simulateTrackChange: AbSlice["simulateTrackChange"];
  abStatus: AbSlice["abStatus"];
  abOffset: AbSlice["abOffset"];

  meters: MetersSlice["meters"];
  spectrum: MetersSlice["spectrum"];

  listPresets: PresetsSlice["listPresets"];
  getPreset: PresetsSlice["getPreset"];
  savePreset: PresetsSlice["savePreset"];
  loadPreset: PresetsSlice["loadPreset"];
  blankPreset: PresetsSlice["blankPreset"];
  deletePreset: PresetsSlice["deletePreset"];
  renamePreset: PresetsSlice["renamePreset"];
  importApo: PresetsSlice["importApo"];
  info: PresetsSlice["info"];
  presetPart: PresetsSlice["presetPart"];
  activeName: PresetsSlice["activeName"];
  setActiveName: PresetsSlice["setActiveName"];
  presetState: PresetsSlice["presetState"];
  calibrationStatus: PresetsSlice["calibrationStatus"];
  presetName: PresetsSlice["presetName"];

  visibleStreams: StreamsSlice["visibleStreams"];
  setStreamVolume: StreamsSlice["setStreamVolume"];

  crossfeedAsStored: ValidationSlice["crossfeedAsStored"];
  validateLiveStages: ValidationSlice["validateLiveStages"];
  validateRate: ValidationSlice["validateRate"];
  validateOutputChannels: ValidationSlice["validateOutputChannels"];
  validateConvolutionSafety: ValidationSlice["validateConvolutionSafety"];
  validateRouting: ValidationSlice["validateRouting"];
  validateVarispeed: ValidationSlice["validateVarispeed"];
  validateConvolution: ValidationSlice["validateConvolution"];
  validateChain: ValidationSlice["validateChain"];
  validateAb: ValidationSlice["validateAb"];
  validateUpsampler: ValidationSlice["validateUpsampler"];
  validateVolume: ValidationSlice["validateVolume"];
  normalizeB: ValidationSlice["normalizeB"];

  handle: HandleSlice["handle"];
  handleConfig: ConfigHandleSlice["handleConfig"];
  handleBundle: BundleHandleSlice["handleBundle"];
  handleChain: ChainHandleSlice["handleChain"];
  handleHarmonics: HarmonicsHandleSlice["handleHarmonics"];
  handleDevices: DevicesHandleSlice["handleDevices"];
  handleAb: AbHandleSlice["handleAb"];
  handleStreams: StreamsHandleSlice["handleStreams"];
  handleVolume: VolumeHandleSlice["handleVolume"];
  handlePresets: PresetsHandleSlice["handlePresets"];
  handleDesign: DesignHandleSlice["handleDesign"];
  handleMisc: MiscHandleSlice["handleMisc"];

  newOutputId: OutputEqMockSlice["newOutputId"];
  newFollower: OutputEqMockSlice["newFollower"];
  assignOutputIds: OutputEqMockSlice["assignOutputIds"];
  outputEqRevision: OutputEqMockSlice["outputEqRevision"];
  outputEqState: OutputEqMockSlice["outputEqState"];
  setOutputEq: OutputEqMockSlice["setOutputEq"];

  musicEnter: MusicSlice["musicEnter"];
  musicLeave: MusicSlice["musicLeave"];
  musicPairChanged: MusicSlice["musicPairChanged"];
  musicGuard: MusicSlice["musicGuard"];
  musicSetAb: MusicSlice["musicSetAb"];
  musicMeasure: MusicSlice["musicMeasure"];
  musicBlind: MusicSlice["musicBlind"];
  musicAbStatus: MusicSlice["musicAbStatus"];
  musicStatus: MusicSlice["musicStatus"];
}

Object.assign(
  MockDaemon.prototype,
  eventsMethods,
  volumeMethods,
  ratesMethods,
  statusMethods,
  upsamplerMethods,
  abMethods,
  metersMethods,
  presetsMethods,
  streamsMethods,
  validationMethods,
  handleMethods,
  configHandleMethods,
  bundleHandleMethods,
  chainHandleMethods,
  harmonicsHandleMethods,
  devicesHandleMethods,
  abHandleMethods,
  streamsHandleMethods,
  volumeHandleMethods,
  presetsHandleMethods,
  designHandleMethods,
  miscHandleMethods,
  outputEqMethods,
  musicMethods,
);

// Transport backed by the real daemon compiled to wasm and running in Web
// Workers on this page. Wire format is the desktop control socket's newline
// JSON, carried over the shared-memory IPC table; events arrive after
// `subscribe` on a dedicated connection. The page main thread owns worker
// lifecycle, OPFS storage and browser devices.

import { NoopShell, type MainViewMemory, type OsdPayload, type ShellEvent, type ShellView, type UiSettings, type WindowLabel } from "../shell";
import { DaemonError, ErrorCode, type AppImageSetup, type AppUpdateState, type IrInfo, type ParsedImpedance, type Transport, type TransportHandlers } from "../transport";
import type { DaemonEvent, EngineConfig, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse } from "../types";
import { copyTextWeb, pickFile, pickModelFiles, pickRoomBundleFiles } from "../webHttp";
import { setSinkHandler } from "./devices";
import { parseImpedanceText, readWavIrInfo, uploadRoomBundle, uploadSingleFile, uploadStemModelFolder } from "./files";
import { EngineHost, LOADING_STEMS_TEXT, type EngineModuleKind } from "./host";
import { AudioHost } from "./imports/audio";
import { EngineIpc } from "./ipc-client";
import { STEMS_ENABLED } from "../../lib/features";
import { APP_VERSION } from "./manifest";
import { PlayerClient } from "./player-client";

const ALL_TOPICS = ["meters", "status", "streams", "now_playing", "config", "presets", "devices"];
const BASE_TOPICS = ["meters", "status", "streams", "now_playing"];

const CHAIN_LANE_METHODS = new Set([
  "set_config",
  "set_ab",
  "set_output_eq",
  "set_upsampler",
  "set_codec",
  "set_crossfeed",
  "set_eq",
  "set_convolution",
  "set_convolution_safety",
  "set_pitch",
  "set_harmonics",
  "set_limiter",
  "set_output",
  "load_preset",
  "blank_preset",
  "check_design",
]);

type Lane = "main" | "analysis" | "build";

interface Lanes {
  sub: EngineIpc | null;
  main: EngineIpc | null;
  analysis: EngineIpc | null;
  build: EngineIpc | null;
}

const STEMS_MODULE_CALLS = new Set(["list_stems_models", "import_stems_model", "remove_stems_model"]);

function stemsNeedsFullModule(method: string, params: unknown, stemsEnabled: boolean = STEMS_ENABLED): boolean {
  if (!stemsEnabled) return false;
  if (STEMS_MODULE_CALLS.has(method)) return true;
  if (method === "set_stems") {
    const edit = params as { enabled?: unknown } | null | undefined;
    return !!edit && edit.enabled === true;
  }
  return false;
}

function configUsesStems(config: unknown, stemsEnabled: boolean = STEMS_ENABLED): boolean {
  if (!stemsEnabled) return false;
  const stems = (config as { stems?: { enabled?: unknown } | null } | null | undefined)?.stems;
  return !!stems && stems.enabled === true;
}

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function disconnected(message = "The engine is not running."): DaemonError {
  return new DaemonError(ErrorCode.DISCONNECTED, message);
}

export class EngineTransport implements Transport {
  readonly kind = "engine" as const;
  readonly host: EngineHost;
  readonly player: PlayerClient;
  readonly audioHost: AudioHost;

  private handlers: TransportHandlers | null = null;
  private lanes: Lanes = { sub: null, main: null, analysis: null, build: null };
  private up = false;
  private connecting: Promise<void> | null = null;
  private switching: Promise<void> | null = null;
  private spectrum = false;
  private pendingEvents: unknown[] = [];
  private analysisSeq = 0;
  private readonly shell = new NoopShell();

  constructor(options: { host?: EngineHost } = {}) {
    this.host = options.host ?? new EngineHost();
    this.player = new PlayerClient(this.host);
    this.audioHost = new AudioHost();
    const audio = this.audioHost;
    for (const name of ["audio_open", "audio_close", "audio_latency_frames"]) {
      this.host.registerHostCall(name, (args, memory) => {
        const isAbandoned =
          typeof this.host.hostCallAbandonment === "function" ? this.host.hostCallAbandonment() : undefined;
        return audio.hostCall(name, args, memory, isAbandoned);
      });
    }
    setSinkHandler((id) => audio.setSinkId(id));
    this.host.onIpcReady = () => {
      if (!this.handlers) return;
      void this.ensureConnected().catch((e) => {
        this.handlers?.onConnection("down", errorText(e));
      });
    };
    this.host.onPlayerReady = (table) => {
      const memory = this.host.memory;
      if (!memory) return;
      void this.player.attach(memory, table.ptr, table.count).catch(() => undefined);
    };
    this.host.onDown = (detail, info) => {
      this.player.detach(info?.restarting ? "The engine crashed and is restarting." : "The engine stopped.");
      this.closeLanes();
      this.up = false;
      if (info?.restarting) {
        this.handlers?.onConnection(
          "connecting",
          detail ? `The engine crashed (${detail}). Restarting…` : "Restarting the engine after a crash…",
          { restarting: true },
        );
      } else {
        this.handlers?.onConnection("down", detail, info?.crashLoop ? { crashLoop: true } : undefined);
      }
    };
  }

  start(handlers: TransportHandlers): () => void {
    this.handlers = handlers;
    handlers.onConnection("connecting");
    if (this.up) {
      queueMicrotask(() => {
        if (this.handlers === handlers) handlers.onConnection("up");
      });
    } else {
      void this.host
        .ensureStarted()
        .then(() => this.ensureConnected())
        .catch((e) => {
          if (this.handlers === handlers) handlers.onConnection("down", errorText(e));
        });
    }
    return () => {
      if (this.handlers === handlers) this.handlers = null;
    };
  }

  async startEngine(): Promise<void> {
    this.handlers?.onConnection("connecting");
    await this.host.ensureStarted();
    if (this.handlers) await this.ensureConnected();
  }

  async restartEngine(): Promise<void> {
    this.handlers?.onConnection("connecting");
    this.player.detach("The engine is restarting.");
    this.closeLanes();
    this.up = false;
    try {
      await this.host.restart();
      if (this.handlers) await this.ensureConnected();
    } catch (e) {
      this.handlers?.onConnection("down", errorText(e));
      throw e;
    }
  }

  async engineLastError(): Promise<string | null> {
    return this.host.lastError;
  }

  async appVersion(): Promise<string | null> {
    return APP_VERSION;
  }

  async engineAtLogin(): Promise<boolean | null> {
    return null;
  }

  async setEngineAtLogin(_on: boolean): Promise<void> {
    /* no login service in the browser */
  }

  async appUpdatePending(): Promise<AppUpdateState | null> {
    return null;
  }

  async restartApp(): Promise<void> {
    if (typeof location !== "undefined") location.reload();
  }

  async appImageSetup(): Promise<AppImageSetup | null> {
    return null;
  }

  async installAppImage(_loginStart: boolean): Promise<void> {
    throw new DaemonError(ErrorCode.BAD_STATE, "Only the AppImage has a setup.");
  }

  private closeLanes(): void {
    const lanes = this.lanes;
    this.lanes = { sub: null, main: null, analysis: null, build: null };
    for (const ipc of [lanes.sub, lanes.main, lanes.analysis, lanes.build]) {
      try {
        ipc?.close();
      } catch {
        /* memory gone */
      }
    }
    this.pendingEvents = [];
  }

  private ensureConnected(): Promise<void> {
    if (this.up && this.lanes.sub && this.lanes.main && this.lanes.analysis && this.lanes.build) return Promise.resolve();
    if (this.connecting) return this.connecting;
    const table = this.host.ipcTable;
    const memory = this.host.memory;
    if (!table || !memory) return Promise.reject(new Error("The engine is not running."));
    const p = this.doConnect(memory, table.ptr, table.count);
    this.connecting = p;
    const clear = () => {
      if (this.connecting === p) this.connecting = null;
    };
    p.then(clear, clear);
    return p;
  }

  private async doConnect(memory: WebAssembly.Memory, tablePtr: number, count: number): Promise<void> {
    this.closeLanes();
    const make = (onEvent?: (event: unknown) => void): EngineIpc => {
      const ipc = new EngineIpc({ onEvent });
      ipc.onClose = (reason) => this.handleLaneClosed(ipc, reason);
      return ipc;
    };
    const sub = make((ev) => this.handleEvent(ev));
    const main = make();
    const analysis = make();
    const build = make();
    this.lanes = { sub, main, analysis, build };
    try {
      await Promise.all([
        sub.attach(memory, tablePtr, count),
        main.attach(memory, tablePtr, count),
        analysis.attach(memory, tablePtr, count),
        build.attach(memory, tablePtr, count),
      ]);
      await this.subscribe(sub);
      this.up = true;
      const handlers = this.handlers;
      handlers?.onConnection("up");
      const queued = this.pendingEvents;
      this.pendingEvents = [];
      if (handlers) {
        for (const ev of queued) {
          if (this.handlers !== handlers) break;
          handlers.onEvent(ev as DaemonEvent);
        }
      }
    } catch (e) {
      this.closeLanes();
      throw e;
    }
  }

  private async subscribe(sub: EngineIpc): Promise<void> {
    const topics = this.spectrum ? [...ALL_TOPICS, "spectrum"] : [...ALL_TOPICS];
    try {
      await sub.request("subscribe", { topics });
    } catch (e) {
      if (!(e instanceof DaemonError)) throw e;
      const base = this.spectrum ? [...BASE_TOPICS, "spectrum"] : [...BASE_TOPICS];
      await sub.request("subscribe", { topics: base });
    }
  }

  private handleLaneClosed(ipc: EngineIpc, reason: string): void {
    const known = this.lanes.sub === ipc || this.lanes.main === ipc || this.lanes.analysis === ipc || this.lanes.build === ipc;
    if (!known) return;
    this.closeLanes();
    this.up = false;
    if (this.connecting) return;
    this.handlers?.onConnection("down", reason);
  }

  private handleEvent(event: unknown): void {
    if (!this.up) {
      if (this.pendingEvents.length < 256) this.pendingEvents.push(event);
      return;
    }
    const handlers = this.handlers;
    if (!handlers) return;
    try {
      handlers.onEvent(event as DaemonEvent);
    } catch {
      /* viewer failure */
    }
  }

  setSpectrumEnabled(enabled: boolean): void {
    if (this.spectrum === enabled) return;
    this.spectrum = enabled;
    if (!this.up || !this.lanes.sub) return;
    if (enabled) {
      void this.lanes.sub.request("subscribe", { topics: ["spectrum"] }).catch(() => undefined);
      return;
    }
    // The protocol has no unsubscribe: reconnect cleanly without spectrum.
    const handlers = this.handlers;
    this.closeLanes();
    this.up = false;
    void this.ensureConnected().catch((e) => {
      if (this.handlers === handlers) handlers?.onConnection("down", errorText(e));
    });
  }

  private laneFor(method: string): Lane {
    if (method === "upsampler_response") return "analysis";
    if (CHAIN_LANE_METHODS.has(method)) return "build";
    return "main";
  }

  private rawCall<T>(lane: Lane, method: string, params?: unknown): Promise<T> {
    const ipc = this.lanes[lane];
    if (!ipc || !ipc.isActive) return Promise.reject(disconnected());
    return ipc.request(method, params) as Promise<T>;
  }

  private async ensureFullModule(): Promise<void> {
    // 0.15.0 builds hide Stems: never switch to the full (stems) module.
    if (!STEMS_ENABLED) return;
    if (this.host.moduleKind === "full") return;
    if (this.switching) {
      await this.switching;
      return;
    }
    const p = this.switchModule("full");
    this.switching = p;
    try {
      await p;
    } finally {
      if (this.switching === p) this.switching = null;
    }
  }

  private async switchModule(kind: EngineModuleKind): Promise<void> {
    const handlers = this.handlers;
    this.player.detach(kind === "full" ? LOADING_STEMS_TEXT : "The engine is restarting.");
    this.closeLanes();
    this.up = false;
    handlers?.onConnection("connecting", kind === "full" ? LOADING_STEMS_TEXT : undefined);
    try {
      await this.host.ensureModule(kind);
      await this.ensureConnected();
    } catch (e) {
      this.handlers?.onConnection("down", errorText(e));
      throw e;
    }
  }

  private inspectStemsConfig(): void {
    if (this.host.moduleKind !== "core" || !this.handlers) return;
    void this.rawCall<EngineConfig>("main", "get_config")
      .then((config) => {
        if (this.host.moduleKind === "core" && configUsesStems(config)) {
          return this.ensureFullModule();
        }
        return undefined;
      })
      .catch(() => undefined);
  }

  async call<T>(method: string, params?: unknown): Promise<T> {
    if (method === "shutdown") {
      this.player.detach("The engine stopped.");
      this.closeLanes();
      this.up = false;
      await this.host.stop();
      this.handlers?.onConnection("down", "The engine stopped.");
      return null as T;
    }
    if (this.host.moduleKind === "core" && stemsNeedsFullModule(method, params)) {
      await this.ensureFullModule();
    }
    const result = await this.rawCall<T>(this.laneFor(method), method, params);
    if (this.host.moduleKind === "core") {
      if (method === "get_config" && configUsesStems(result)) {
        void this.ensureFullModule().catch(() => undefined);
      } else if (method === "load_preset") {
        this.inspectStemsConfig();
      }
    }
    return result;
  }

  afterUpsamplerBuild(): Promise<EngineConfig> {
    return this.rawCall<EngineConfig>("build", "get_config");
  }

  async upsamplerResponse(
    config: UpsamplerConfig | null,
    sourceRate: number | null,
    window?: ResponseWindowRequest,
    stage?: number | null,
  ): Promise<UpsamplerResponse> {
    const seq = ++this.analysisSeq;
    const superseded = () => new DaemonError(ErrorCode.SUPERSEDED, "Superseded by a newer measurement.");
    try {
      const params = {
        config,
        source_rate: sourceRate,
        ...(window ? { window } : {}),
        ...(stage != null ? { stage } : {}),
      };
      const res = await this.rawCall<UpsamplerResponse>("analysis", "upsampler_response", params);
      if (seq !== this.analysisSeq) throw superseded();
      return res;
    } catch (e) {
      if (seq !== this.analysisSeq) throw superseded();
      throw e;
    }
  }

  /** Mount picked files read-only at `/music/0..n-1`; returns those paths. */
  mountMusic(files: File[]): Promise<string[]> {
    return this.host.mountMusic(files);
  }

  async pickImpulseResponse(): Promise<string | null> {
    const file = await pickFile(".wav,.WAV,audio/wav,audio/x-wav");
    if (!file) return null;
    return uploadSingleFile(this.host, "ir", file);
  }

  async pickBinauralResponse(): Promise<string | null> {
    const file = await pickFile(".sofa,.SOFA,.wav,.WAV,audio/wav,audio/x-wav");
    if (!file) return null;
    return uploadSingleFile(this.host, "binaural", file);
  }

  async pickCalibrationBundle(): Promise<string | null> {
    const files = await pickRoomBundleFiles();
    if (!files || files.length === 0) return null;
    return uploadRoomBundle(this.host, files);
  }

  async pickStemsModel(): Promise<string | null> {
    if (!STEMS_ENABLED) return null;
    const files = await pickModelFiles();
    if (!files || files.length === 0) return null;
    return uploadStemModelFolder(this.host, files);
  }

  async irInfo(path: string): Promise<IrInfo | null> {
    try {
      return await readWavIrInfo(this.host, path);
    } catch {
      return null;
    }
  }

  async importImpedance(): Promise<ParsedImpedance | null> {
    const file = await pickFile(".txt,.zma,.csv,.frd,.dat");
    if (!file) return null;
    if (file.size > 512 * 1024) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "That file is larger than 512 KB, too large for an impedance curve.");
    }
    const text = await file.text();
    const name = file.name.replace(/\.[^.]+$/, "") || file.name;
    try {
      return parseImpedanceText(text, name);
    } catch (e) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, errorText(e));
    }
  }

  copyText(text: string): Promise<void> {
    return copyTextWeb(text);
  }

  private overlayPath(name: string): string {
    if (!name || name.startsWith(".") || /[\\/]/.test(name) || name.length > 120) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "an overlay needs a plain name");
    }
    return `/config/overlays/${name}.json`;
  }

  async listOverlays(): Promise<unknown[]> {
    let entries: Array<{ name: string; kind: string }>;
    try {
      entries = await this.host.listHostDir("/config/overlays");
    } catch {
      return [];
    }
    const out: unknown[] = [];
    for (const entry of entries) {
      if (entry.kind !== "file" || !entry.name.endsWith(".json")) continue;
      try {
        const bytes = await this.host.readHostFile(`/config/overlays/${entry.name}`);
        if (!bytes) continue;
        out.push(JSON.parse(new TextDecoder().decode(bytes)));
      } catch {
        /* skip broken overlay */
      }
    }
    return out;
  }

  async saveOverlay(name: string, data: unknown): Promise<void> {
    if (!data || typeof data !== "object" || (data as { name?: unknown }).name !== name) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "the overlay's name and its file name must match");
    }
    const path = this.overlayPath(name);
    const bytes = new TextEncoder().encode(JSON.stringify(data));
    await this.host.writeHostFile(path, bytes);
  }

  async deleteOverlay(name: string): Promise<void> {
    await this.host.removeHostPath(this.overlayPath(name), false);
  }

  windowLabel(): WindowLabel {
    return this.shell.windowLabel();
  }

  shellView(): Promise<ShellView> {
    return this.shell.shellView();
  }

  setUiSettings(s: UiSettings): Promise<ShellView> {
    return this.shell.setUiSettings(s);
  }

  setAutostart(_on: boolean): Promise<ShellView> {
    return this.shell.setAutostart();
  }

  onShell(handler: (e: ShellEvent) => void): () => void {
    return this.shell.onShell(handler);
  }

  showMainWindow(): void {
    this.shell.showMainWindow();
  }

  hidePopup(): void {
    this.shell.hidePopup();
  }

  osdShow(p: OsdPayload, source: "keys" | "scroll"): void {
    this.shell.osdShow(p, source);
  }

  osdReady(): Promise<OsdPayload | null> {
    return this.shell.osdReady();
  }

  saveMainView(m: MainViewMemory): void {
    this.shell.saveMainView(m);
  }

  mainCloseReady(m: MainViewMemory | null): void {
    this.shell.mainCloseReady(m);
  }

  loadMainView(): Promise<MainViewMemory | null> {
    return this.shell.loadMainView();
  }
}

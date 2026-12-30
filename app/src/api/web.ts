// Transport for a plain browser served by the web gateway (crates/web,
// docs/web-gateway.md): one WebSocket per tab carries the engine calls, the
// gateway's own commands and the events. The shell (tray, windows, on-screen
// display) does not exist here; its settings live in the browser.

import { BrowserShell, type MainViewMemory, type OsdPayload, type ShellEvent, type ShellView, type UiSettings, type WindowLabel } from "./shell";
import { type AppImageSetup, type AppUpdateState, DaemonError, ErrorCode, type IrInfo, type ParsedImpedance, type Transport, type TransportHandlers, toError } from "./transport";
import type { DaemonEvent, EngineConfig, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse, UploadUse } from "./types";
import { setPlatformOverride, type Platform } from "../lib/platform";
import {
  copyTextWeb,
  fetchSession,
  hasGatewayMarker,
  MODEL_FOLDER_MESSAGE,
  type ModelSetReply,
  pickFile,
  pickModelFiles,
  pickRoomBundleFiles,
  supportsModelFolder,
  type UploadKind,
  UploadError,
  uploadFile,
  uploadSet,
  type UploadSetReply,
  type WebDevice,
} from "./webHttp";
import { isTauri } from "./tauri";

export function isWebGateway(): boolean {
  return !isTauri() && hasGatewayMarker();
}

const CloseCode = {
  TOO_SLOW: 4000,
  UNPAIRED: 4001,
  STOPPING: 4002,
} as const;

/** The gateway's limit on outstanding calls per socket; more wait here. */
const MAX_IN_FLIGHT = 16;
const BACKOFF_MIN_MS = 250;
const BACKOFF_MAX_MS = 3000;
/** sessionStorage: the build this tab already reloaded for. */
const RELOAD_KEY = "avdsp-web-reloaded-for";
/** The largest impedance text sent to the box, so its message fits the frame limit. */
const IMPEDANCE_MAX_BYTES = 512 * 1024;
/** The gateway's limit on one inbound frame. */
const FRAME_MAX_BYTES = 1024 * 1024;

/** `devices_list` entry. Times in Unix seconds. */
export interface WebDeviceEntry {
  id: string;
  name: string;
  created: number;
  last_seen: number;
  current: boolean;
  online: boolean;
}

export interface PairInvite {
  code: string;
  expires_in_s: number;
  url: string;
  qr_svg: string;
}

export interface WebFileEntry {
  kind: UploadKind | "room";
  name: string;
  path: string;
  bytes: number;
  /** Room bundle file count (1 for a single file). */
  files?: number;
  label?: string | null;
  uses?: UploadUse[];
  in_use: boolean;
}

export interface WebFiles {
  folder: string;
  files: WebFileEntry[];
  /** False for an older engine or an engine with another uploads folder. */
  can_remove?: boolean;
}

type GatewayMessage =
  | { kind: "hello"; api: number; version: string; build: string; platform?: Platform; device?: WebDevice }
  | { kind: "connection"; state: "connecting" | "up" | "down"; detail?: string | null }
  | ({ kind: "event" } & DaemonEvent)
  | { kind: "devices" }
  | { id: number; ok?: unknown; err?: { code: number; message: string } };

interface Pending {
  id: number;
  cmd: string;
  args: unknown;
  resolve: (v: unknown) => void;
  reject: (e: unknown) => void;
}

/** The browser pieces the transport touches (tests pass fakes). */
interface WebEnv {
  WebSocket: { new (url: string): WebSocket };
  url: string;
  /** Scheduling of acknowledgements: the next animation frame. */
  frame: (fn: () => void) => void;
  setTimeout: (fn: () => void, ms: number) => unknown;
  clearTimeout: (t: unknown) => void;
  reload: () => void;
  session: Pick<Storage, "getItem" | "setItem" | "removeItem"> | null;
  local: Pick<Storage, "getItem" | "setItem"> | null;
  visible: () => boolean;
  /** Listen for visibilitychange and pageshow. Returns a stop function. */
  onWake: (fn: () => void) => () => void;
  /** `GET /api/session`: whether this browser is still paired. Rejects when the box gives no clear answer. */
  paired: () => Promise<boolean>;
}

export interface WebOptions {
  /** The build of this page (its `avdsp-gateway` meta tag): a different `hello.build` reloads. */
  build: string | null;
  /** The socket was closed as unpaired (4001): show the pairing page. */
  onUnpaired?: () => void;
  /** A short message for the user (a failed upload). */
  onNotice?: (text: string, tone: "info" | "error") => void;
  env?: Partial<WebEnv>;
}

function storage(kind: "sessionStorage" | "localStorage"): Storage | null {
  try {
    return typeof window !== "undefined" ? window[kind] : null;
  } catch {
    return null;
  }
}

function defaultEnv(): WebEnv {
  const loc = typeof location !== "undefined" ? location : null;
  return {
    WebSocket: globalThis.WebSocket,
    url: loc ? `${loc.protocol === "https:" ? "wss" : "ws"}://${loc.host}/ws` : "ws://localhost/ws",
    frame: (fn) => (typeof requestAnimationFrame === "function" ? requestAnimationFrame(fn) : setTimeout(fn, 0)),
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
    reload: () => loc?.reload(),
    session: storage("sessionStorage"),
    local: storage("localStorage"),
    visible: () => typeof document === "undefined" || document.visibilityState !== "hidden",
    onWake: (fn) => {
      if (typeof document === "undefined") return () => undefined;
      document.addEventListener("visibilitychange", fn);
      window.addEventListener("pageshow", fn);
      return () => {
        document.removeEventListener("visibilitychange", fn);
        window.removeEventListener("pageshow", fn);
      };
    },
    paired: () => fetchSession().then((s) => s.paired),
  };
}

function utf8Bytes(s: string): number {
  return new TextEncoder().encode(s).length;
}

const disconnected = () => new DaemonError(ErrorCode.DISCONNECTED, "The connection to the box was lost.");

export class WebTransport implements Transport {
  readonly kind = "web" as const;
  private env: WebEnv;
  private ws: WebSocket | null = null;
  /** Bumped per socket: an acknowledgement for an old socket's frame is dropped. */
  private gen = 0;
  private open = false;
  private nextId = 1;
  private inFlight = new Map<number, Pending>();
  private queued: Pending[] = [];
  private handlers: TransportHandlers | null = null;
  private spectrum = false;
  private retryTimer: unknown = null;
  /** The last socket closed before it opened: check session before retrying. */
  private handshakeFailed = false;
  private checking = false;
  private backoff = BACKOFF_MIN_MS;
  private stopped = false;
  private offWake: (() => void) | null = null;
  private analysisSeq = 0;
  private mismatch = false;
  private readonly browserShell: BrowserShell;
  private deviceHandlers = new Set<() => void>();
  hello: Extract<GatewayMessage, { kind: "hello" }> | null = null;

  constructor(private opts: WebOptions) {
    this.env = { ...defaultEnv(), ...opts.env };
    this.browserShell = new BrowserShell(this.env);
  }

  private ensure(): void {
    if (this.ws || this.stopped || this.retryTimer !== null || this.checking) return;
    if (!this.offWake) this.offWake = this.env.onWake(() => this.wake());
    this.connect();
  }

  private cancelRetry(): void {
    if (this.retryTimer === null) return;
    this.env.clearTimeout(this.retryTimer);
    this.retryTimer = null;
  }

  /** Open a socket. There is never more than one: a live one stays, a pending retry is cancelled. */
  private connect(): void {
    this.cancelRetry();
    if (this.ws || this.stopped) return;
    const gen = ++this.gen;
    let opened = false;
    let ws: WebSocket;
    try {
      ws = new this.env.WebSocket(this.env.url);
    } catch {
      this.ws = null;
      this.scheduleRetry();
      return;
    }
    this.ws = ws;
    ws.onopen = () => {
      if (gen !== this.gen) return;
      opened = true;
      this.handshakeFailed = false;
      this.open = true;
      this.notify("visible", { visible: this.env.visible() });
      if (this.spectrum) this.notify("spectrum_enable", { enabled: true });
      this.pump();
    };
    ws.onmessage = (e: MessageEvent) => {
      if (gen !== this.gen || typeof e.data !== "string") return;
      let m: GatewayMessage;
      try {
        m = JSON.parse(e.data) as GatewayMessage;
      } catch {
        return;
      }
      this.onMessage(m, gen);
    };
    ws.onclose = (e: CloseEvent) => {
      if (gen !== this.gen) return;
      this.dropped(e.code, opened);
    };
    ws.onerror = () => undefined;
  }

  private dropped(code: number, opened: boolean): void {
    this.ws = null;
    this.open = false;
    this.gen++;
    this.rejectAll();
    if (code === CloseCode.UNPAIRED) return this.unpaired();
    // A refused upgrade (HTTP 401 for a revoked device) reaches the page only
    // as a socket that never opened.
    if (!opened) this.handshakeFailed = true;
    this.handlers?.onConnection("connecting", "Reconnecting to the box…");
    this.scheduleRetry();
  }

  private rejectAll(): void {
    const lost = [...this.inFlight.values(), ...this.queued];
    this.inFlight.clear();
    this.queued = [];
    for (const p of lost) p.reject(disconnected());
  }

  private unpaired(): void {
    if (this.stopped) return;
    this.stopped = true;
    this.cancelRetry();
    this.rejectAll();
    this.handlers?.onConnection("connecting", "This device is no longer paired.");
    this.opts.onUnpaired?.();
  }

  private scheduleRetry(): void {
    if (this.stopped || this.retryTimer !== null || this.checking) return;
    const wait = this.backoff;
    this.backoff = Math.min(BACKOFF_MAX_MS, this.backoff * 2);
    const timer = this.env.setTimeout(() => {
      if (this.retryTimer !== timer) return;
      this.retryTimer = null;
      this.reconnect();
    }, wait);
    this.retryTimer = timer;
  }

  /** The next try: after a failed handshake, ask whether this browser is still paired first. */
  private reconnect(): void {
    if (this.stopped || this.ws || this.checking) return;
    if (!this.handshakeFailed) return this.connect();
    this.checking = true;
    this.env.paired().then(
      (paired) => {
        this.checking = false;
        if (!paired) return this.unpaired();
        this.connect();
      },
      // No clear answer (the box is away): keep trying.
      () => {
        this.checking = false;
        this.connect();
      },
    );
  }

  /** The page became visible or was restored: reconnect at once, and tell the gateway. */
  private wake(): void {
    if (this.stopped) return;
    if (this.open) {
      this.notify("visible", { visible: this.env.visible() });
      return;
    }
    if (this.retryTimer !== null && this.env.visible()) {
      this.cancelRetry();
      this.reconnect();
    }
  }

  private onMessage(m: GatewayMessage, gen: number): void {
    if ("id" in m && typeof m.id === "number") {
      const p = this.inFlight.get(m.id);
      if (!p) return;
      this.inFlight.delete(m.id);
      if (m.err) p.reject(toError(m.err, "Unexpected answer from the box"));
      else p.resolve(m.ok ?? null);
      this.pump();
      return;
    }
    if (!("kind" in m)) return;
    switch (m.kind) {
      case "hello":
        this.hello = m;
        this.backoff = BACKOFF_MIN_MS;
        if (m.platform === "linux" || m.platform === "windows") setPlatformOverride(m.platform);
        this.checkBuild(m.build);
        return;
      case "connection":
        this.handlers?.onConnection(m.state, m.detail ?? undefined);
        return;
      case "devices":
        for (const h of this.deviceHandlers) h();
        return;
      case "event": {
        if (m.event === "meters") this.ackFrame("meters_ack", gen);
        if (m.event === "spectrum") this.ackFrame("spectrum_ack", gen);
        const { kind: _kind, ...event } = m;
        this.handlers?.onEvent(event as DaemonEvent);
        return;
      }
    }
  }

  /** A different build: reload once, then leave it to the update banner. */
  private checkBuild(build: string): void {
    const mine = this.opts.build;
    const ss = this.env.session;
    if (!mine || !build || build === mine) {
      try {
        ss?.removeItem(RELOAD_KEY);
      } catch {
        /* no storage */
      }
      return;
    }
    let reloadedFor: string | null = null;
    try {
      reloadedFor = ss?.getItem(RELOAD_KEY) ?? null;
    } catch {
      /* no storage: never reload, it could loop */
      reloadedFor = build;
    }
    if (reloadedFor !== build && ss) {
      try {
        ss.setItem(RELOAD_KEY, build);
        this.env.reload();
        return;
      } catch {
        /* cannot guard the reload: show the notice instead */
      }
    }
    if (this.mismatch) return;
    this.mismatch = true;
    this.browserShell.emitShell({ kind: "update-pending", state: "failed" });
  }

  /** Acknowledge a meter or spectrum frame once the page could draw it (as `TauriTransport` does). */
  private ackFrame(cmd: "meters_ack" | "spectrum_ack", gen: number): void {
    this.env.frame(() => {
      if (gen === this.gen) this.notify(cmd);
    });
  }

  private send(o: unknown): boolean {
    if (!this.ws || !this.open) return false;
    try {
      this.ws.send(typeof o === "string" ? o : JSON.stringify(o));
      return true;
    } catch {
      return false;
    }
  }

  /** A notice: no id, no reply. Dropped while the socket is down. */
  private notify(cmd: string, args?: unknown): void {
    this.send(args === undefined ? { cmd } : { cmd, args });
  }

  private pump(): void {
    while (this.open && this.queued.length && this.inFlight.size < MAX_IN_FLIGHT) {
      const p = this.queued.shift()!;
      this.inFlight.set(p.id, p);
      const msg = JSON.stringify(p.args === undefined ? { id: p.id, cmd: p.cmd } : { id: p.id, cmd: p.cmd, args: p.args });
      // The gateway closes the socket on a larger frame: refuse it here instead.
      if (utf8Bytes(msg) > FRAME_MAX_BYTES) {
        this.inFlight.delete(p.id);
        p.reject(new DaemonError(ErrorCode.INVALID_PARAMS, "That request is too large to send to the box."));
        continue;
      }
      if (!this.send(msg)) {
        // Never sent, so it cannot have run: reject (the close follows).
        this.inFlight.delete(p.id);
        p.reject(disconnected());
      }
    }
  }

  /** One gateway command (`docs/web-gateway.md`). Waits for the socket when it is reconnecting. */
  rpc<T>(cmd: string, args?: unknown): Promise<T> {
    if (this.stopped) return Promise.reject(disconnected());
    this.ensure();
    return new Promise<T>((resolve, reject) => {
      const id = this.nextId++;
      this.queued.push({ id, cmd, args, resolve: resolve as (v: unknown) => void, reject });
      this.pump();
    });
  }

  onDevicesChanged(fn: () => void): () => void {
    this.deviceHandlers.add(fn);
    return () => this.deviceHandlers.delete(fn);
  }

  async call<T>(method: string, params?: unknown): Promise<T> {
    const request: Record<string, unknown> = { method };
    if (params !== undefined) request.params = params;
    return this.rpc<T>("daemon_call", { request });
  }

  afterUpsamplerBuild(): Promise<EngineConfig> {
    return this.rpc<EngineConfig>("daemon_call", { request: { method: "get_config", lane: "upsampler" } });
  }

  start(h: TransportHandlers): () => void {
    this.handlers = h;
    h.onConnection("connecting");
    this.ensure();
    return () => {
      if (this.handlers === h) this.handlers = null;
    };
  }

  setSpectrumEnabled(enabled: boolean): void {
    this.spectrum = enabled;
    this.notify("spectrum_enable", { enabled });
  }

  async upsamplerResponse(config: UpsamplerConfig | null, sourceRate: number | null, window?: ResponseWindowRequest, stage?: number | null): Promise<UpsamplerResponse> {
    const seq = ++this.analysisSeq;
    const superseded = () => new DaemonError(ErrorCode.SUPERSEDED, "Superseded by a newer measurement.");
    try {
      const params = { config, source_rate: sourceRate, ...(window ? { window } : {}), ...(stage != null ? { stage } : {}) };
      const res = await this.call<UpsamplerResponse>("upsampler_response", params);
      if (seq !== this.analysisSeq) throw superseded();
      return res;
    } catch (e) {
      if (seq !== this.analysisSeq) throw superseded();
      throw e;
    }
  }

  async startEngine(): Promise<void> {
    await this.rpc("start_engine");
  }

  async engineAtLogin(): Promise<boolean | null> {
    return this.rpc<boolean | null>("engine_at_login").catch(() => null);
  }

  async setEngineAtLogin(on: boolean): Promise<void> {
    await this.rpc("set_engine_at_login", { enabled: on });
  }

  async engineLastError(): Promise<string | null> {
    return this.rpc<string | null>("engine_last_error").catch(() => null);
  }

  async restartEngine(): Promise<void> {
    await this.rpc("restart_engine");
  }

  async appVersion(): Promise<string | null> {
    return this.rpc<string>("app_version").catch(() => null);
  }

  // A page has no app process to restart: a reload loads the box's current build.
  async restartApp(): Promise<void> {
    try {
      this.env.session?.removeItem(RELOAD_KEY);
    } catch {
      /* no storage */
    }
    this.env.reload();
  }

  async appUpdatePending(): Promise<AppUpdateState | null> {
    return this.mismatch ? "failed" : null;
  }

  async appImageSetup(): Promise<AppImageSetup | null> {
    return null;
  }

  async installAppImage(): Promise<void> {
    throw new DaemonError(ErrorCode.BAD_STATE, "Only the AppImage has a setup.");
  }

  private notice(text: string, tone: "info" | "error"): void {
    this.opts.onNotice?.(text, tone);
  }

  /** Choose a file, send it to the box and resolve to its path there. A refusal is
   *  shown as a notice and resolves to null, like a cancel. The chooser opens
   *  before the first `await`, so this works from a tap on iOS. */
  private async pickAndUpload(kind: UploadKind, accept: string): Promise<string | null> {
    const file = await pickFile(accept);
    if (!file) return null;
    try {
      const reply = await uploadFile(kind, file);
      return reply?.path ?? null;
    } catch (e) {
      if (e instanceof UploadError && e.status === 401) this.opts.onUnpaired?.();
      this.notice(e instanceof Error ? e.message : "The upload failed.", "error");
      return null;
    }
  }

  pickImpulseResponse(): Promise<string | null> {
    return this.pickAndUpload("ir", ".wav,.WAV,audio/wav,audio/x-wav");
  }

  pickBinauralResponse(): Promise<string | null> {
    return this.pickAndUpload("binaural", ".sofa,.SOFA,.wav,.WAV,audio/wav,audio/x-wav");
  }

  /** Choose a room bundle folder (or files) and upload the set; throws UploadError on a refusal. */
  async chooseAndUploadRoomBundle(): Promise<UploadSetReply | null> {
    const files = await pickRoomBundleFiles();
    if (!files) return null;
    return uploadSet("room", files);
  }

  /**
   * Choose a stem model folder and upload the set; resolves to the engine's
   * import number or null when cancelled. Offered only where the browser can
   * choose a folder; throws UploadError on a refusal (or an Error with the
   * message to show when it cannot).
   */
  async chooseAndUploadStemsModel(): Promise<ModelSetReply | null> {
    if (!supportsModelFolder()) throw new Error(MODEL_FOLDER_MESSAGE);
    const files = await pickModelFiles();
    if (!files) return null;
    return uploadSet("model", files);
  }

  /** [`chooseAndUploadStemsModel`](WebTransport.chooseAndUploadStemsModel) with the
   *  notice/unpaired handling the other browser uploads use. */
  async uploadStemsModel(): Promise<ModelSetReply | null> {
    try {
      return await this.chooseAndUploadStemsModel();
    } catch (e) {
      if (e instanceof UploadError && e.status === 401) this.opts.onUnpaired?.();
      throw e;
    }
  }

  // A room bundle is a folder set: choose it, upload the set, then the
  // caller's `bundle_load` loads it at once (files stay if the load fails).
  async pickCalibrationBundle(): Promise<string | null> {
    try {
      const reply = await this.chooseAndUploadRoomBundle();
      return reply?.path ?? null;
    } catch (e) {
      if (e instanceof UploadError && e.status === 401) this.opts.onUnpaired?.();
      this.notice(e instanceof Error ? e.message : "The upload failed.", "error");
      return null;
    }
  }

  async pickStemsModel(): Promise<string | null> {
    return null;
  }

  async irInfo(path: string): Promise<IrInfo | null> {
    return this.rpc<IrInfo | null>("ir_info", { path }).catch(() => null);
  }

  async importImpedance(): Promise<ParsedImpedance | null> {
    const file = await pickFile(".txt,.zma,.csv,.frd,.dat");
    if (!file) return null;
    const tooLarge = () => new DaemonError(ErrorCode.INVALID_PARAMS, "That file is larger than 512 KB, too large for an impedance curve.");
    if (file.size > IMPEDANCE_MAX_BYTES) throw tooLarge();
    const text = await file.text();
    if (utf8Bytes(text) > IMPEDANCE_MAX_BYTES) throw tooLarge();
    return this.rpc<ParsedImpedance>("impedance_parse", { text, name: file.name });
  }

  copyText(text: string): Promise<void> {
    return copyTextWeb(text);
  }

  listOverlays(): Promise<unknown[]> {
    return this.rpc<unknown[]>("overlays_list");
  }

  async saveOverlay(name: string, data: unknown): Promise<void> {
    await this.rpc("overlay_save", { name, data });
  }

  async deleteOverlay(name: string): Promise<void> {
    await this.rpc("overlay_delete", { name });
  }

  devicesList(): Promise<WebDeviceEntry[]> {
    return this.rpc<WebDeviceEntry[]>("devices_list");
  }

  async deviceRename(id: string, name: string): Promise<void> {
    await this.rpc("device_rename", { id, name });
  }

  async deviceRevoke(id: string): Promise<void> {
    await this.rpc("device_revoke", { id });
  }

  pairNew(): Promise<PairInvite> {
    return this.rpc<PairInvite>("pair_new");
  }

  async pairCancel(code: string): Promise<void> {
    await this.rpc("pair_cancel", { code });
  }

  filesList(): Promise<WebFiles> {
    return this.rpc<WebFiles>("files_list");
  }

  async filesRemove(path: string, ignorePresets = false): Promise<void> {
    await this.rpc("files_remove", ignorePresets ? { path, ignore_presets: true } : { path });
  }

  windowLabel(): WindowLabel {
    return this.browserShell.windowLabel();
  }

  shellView(): Promise<ShellView> {
    return this.browserShell.shellView();
  }

  setUiSettings(s: UiSettings): Promise<ShellView> {
    return this.browserShell.setUiSettings(s);
  }

  setAutostart(): Promise<ShellView> {
    return this.browserShell.setAutostart();
  }

  onShell(handler: (e: ShellEvent) => void): () => void {
    const off = this.browserShell.onShell(handler);
    if (this.mismatch) handler({ kind: "update-pending", state: "failed" });
    return off;
  }

  showMainWindow(): void {
    this.browserShell.showMainWindow();
  }

  hidePopup(): void {
    this.browserShell.hidePopup();
  }

  osdShow(p: OsdPayload, source: "keys" | "scroll"): void {
    this.browserShell.osdShow(p, source);
  }

  osdReady(): Promise<OsdPayload | null> {
    return this.browserShell.osdReady();
  }

  saveMainView(m: MainViewMemory): void {
    this.browserShell.saveMainView(m);
  }

  mainCloseReady(m: MainViewMemory | null): void {
    this.browserShell.mainCloseReady(m);
  }

  loadMainView(): Promise<MainViewMemory | null> {
    return this.browserShell.loadMainView();
  }
}

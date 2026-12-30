// The mock transport: a MockDaemon behind a socket's latency, plus the desktop
// shell it stands in for (settings, autostart, volume keys, windows).

import { IR_DIR, IR_FACTS, MOCK_APP_VERSION, clone } from "./fixtures";
import { MockDaemon } from "./daemon";
import type { Call } from "../generated/Call";
import { convList } from "../../lib/chain";
import { type IrInfo, type ParsedImpedance, type Transport, type TransportHandlers, DaemonError, ErrorCode } from "../transport";
import { type KeysState, type MainViewMemory, type OsdPayload, type ShellEvent, type ShellView, type UiSettings, type WindowLabel, DEFAULT_UI_SETTINGS, snapVolumeStep } from "../shell";
import { snapZoom } from "../../lib/appZoom";
import type { DaemonEvent, EngineConfig, ResponseWindowRequest, Topic, UpsamplerConfig, UpsamplerResponse } from "../types";
import type { OverlayData } from "../../lib/plot/overlays";
import type { PhoneControl } from "../phone";

/** Delays of the mock socket, in ms. */
interface MockLatency {
  /** Until the daemon handles a request (requests are handled in the order sent). */
  request?: number;
  /** From handling a request to its reply arriving. */
  reply?: number;
  /** From the daemon emitting an event to it arriving (events have their own connection). */
  event?: number;
  /** Separate delay for heavy analysis calls (`upsampler_response`). */
  analysis?: number;
  /** When true, analysis calls reject with `ErrorCode.TIMEOUT`. */
  analysisTimeout?: boolean;
  /** How long `set_upsampler` takes to design the filter (ms) before the
   *  daemon applies it and answers, one build at a time (`?slow_build=<s>`). */
  build?: number;
  /** The client's timeout on `set_upsampler` (ms): a longer build rejects
   *  with `ErrorCode.TIMEOUT` while the daemon goes on and applies it
   *  (`?build_timeout=<s>`). */
  buildTimeout?: number;
}

/** Transport backed by a MockDaemon (with a little latency, like a socket). */
export class MockTransport implements Transport {
  readonly kind = "mock" as const;
  /** The fake phone control, when `?phone=` asks for it. */
  phoneControl?: PhoneControl;
  private latency: { request: number; reply: number; event: number; analysis?: number; analysisTimeout?: boolean; build?: number; buildTimeout?: number };
  /** The build the mock daemon is busy with: the next one starts after it. */
  private building: Promise<unknown> = Promise.resolve();
  private analysisSeq = 0;
  private cancelPendingAnalysis: (() => void) | null = null;
  constructor(
    public daemon: MockDaemon = new MockDaemon(),
    latency: MockLatency = {},
  ) {
    this.latency = { request: 4, reply: 0, event: 0, ...latency };
  }

  async call<T>(method: string, params?: unknown): Promise<T> {
    // Transport also speaks to older daemons. Keep its loose wire interface
    // at this boundary and check the mock's dispatch against today's protocol.
    const call = { method, params } as Call;
    if (call.method === "set_upsampler" && this.latency.build) return this.slowBuild<T>(call);
    await new Promise((r) => setTimeout(r, this.latency.request));
    const result = await this.daemon.handle(clone(call));
    if (this.latency.reply > 0) await new Promise((r) => setTimeout(r, this.latency.reply));
    return result as T;
  }

  afterUpsamplerBuild(): Promise<EngineConfig> {
    const read = this.building.then(() => clone(this.daemon.config));
    const limit = this.latency.buildTimeout;
    if (limit === undefined) return read;
    return Promise.race([
      read,
      new Promise<EngineConfig>((_, reject) => setTimeout(() => reject(new DaemonError(ErrorCode.TIMEOUT, "The engine did not answer in time.")), limit)),
    ]);
  }

  /** `set_upsampler` with [`MockLatency.build`]: designed, then applied, in turn. */
  private slowBuild<T>(call: Extract<Call, { method: "set_upsampler" }>): Promise<T> {
    const build = this.latency.build ?? 0;
    const run = this.building.then(async () => {
      // Sent again unchanged (the app asking for the outcome): nothing to design.
      const same = JSON.stringify(call.params) === JSON.stringify(this.daemon.config.chain.upsampler);
      if (!same) await new Promise((r) => setTimeout(r, build));
      return (await this.daemon.handle(clone(call))) as T;
    });
    this.building = run.catch(() => undefined);
    const limit = this.latency.buildTimeout;
    if (limit === undefined) return run;
    return Promise.race([
      run,
      new Promise<T>((_, reject) => setTimeout(() => reject(new DaemonError(ErrorCode.TIMEOUT, "The engine did not answer in time.")), limit)),
    ]);
  }

  start(h: TransportHandlers): () => void {
    let unsub: (() => void) | null = null;
    let live = true;
    const topics: Topic[] = ["meters", "status", "streams", "now_playing", "config", "presets", "devices"];
    const delay = this.latency.event;
    const onEvent =
      delay > 0
        ? (e: DaemonEvent) =>
            setTimeout(() => {
              if (live) h.onEvent(e);
            }, delay)
        : h.onEvent;
    const up = () => {
      h.onConnection("up");
      unsub = this.daemon.subscribe(onEvent);
      this.daemon.snapshot(topics);
    };
    const offConn = this.daemon.onConnection((isUp) => {
      if (isUp) up();
      else {
        unsub?.();
        h.onConnection("down", "The engine stopped.");
      }
    });
    h.onConnection("connecting");
    const t = setTimeout(() => {
      if (this.daemon.running) up();
      else h.onConnection("down", "No engine is listening on the control socket.");
    }, 60);
    return () => {
      live = false;
      clearTimeout(t);
      offConn();
      unsub?.();
      this.cancelPendingAnalysis?.();
      this.daemon.setSpectrumEnabled(false);
    };
  }

  setSpectrumEnabled(enabled: boolean): void {
    this.daemon.setSpectrumEnabled(enabled);
  }

  upsamplerResponse(config: UpsamplerConfig | null, sourceRate: number | null, window?: ResponseWindowRequest, stage?: number | null): Promise<UpsamplerResponse> {
    const seq = ++this.analysisSeq;
    this.cancelPendingAnalysis?.();
    const delay = this.latency.analysis ?? this.latency.request;
    return new Promise<UpsamplerResponse>((resolve, reject) => {
      let settled = false;
      let timer: ReturnType<typeof setTimeout> | null = null;
      const cancel = () => {
        if (settled) return;
        settled = true;
        if (timer) clearTimeout(timer);
        if (this.cancelPendingAnalysis === cancel) this.cancelPendingAnalysis = null;
        reject(new DaemonError(ErrorCode.SUPERSEDED, "Superseded by a newer measurement."));
      };
      this.cancelPendingAnalysis = cancel;
      timer = setTimeout(async () => {
        if (settled || seq !== this.analysisSeq) return;
        try {
          if (this.latency.analysisTimeout) {
            throw new DaemonError(ErrorCode.TIMEOUT, "The engine did not answer in time.");
          }
          const result = await this.daemon.handle(clone({ method: "upsampler_response", params: { config, source_rate: sourceRate, window, ...(stage != null ? { stage } : {}) } }));
          if (this.latency.analysis === undefined && this.latency.reply > 0) {
            await new Promise((r) => setTimeout(r, this.latency.reply));
          }
          if (settled || seq !== this.analysisSeq) {
            cancel();
            return;
          }
          settled = true;
          if (this.cancelPendingAnalysis === cancel) this.cancelPendingAnalysis = null;
          resolve(result as UpsamplerResponse);
        } catch (e) {
          if (settled) return;
          settled = true;
          if (this.cancelPendingAnalysis === cancel) this.cancelPendingAnalysis = null;
          reject(e);
        }
      }, delay);
    });
  }

  async startEngine(): Promise<void> {
    await new Promise((r) => setTimeout(r, 700));
    this.daemon.startEngine();
  }

  atLogin = false;

  async engineAtLogin(): Promise<boolean | null> {
    return this.atLogin;
  }

  async setEngineAtLogin(on: boolean): Promise<void> {
    this.atLogin = on;
  }

  async engineLastError(): Promise<string | null> {
    return null;
  }

  async restartEngine(): Promise<void> {
    await new Promise((r) => setTimeout(r, 300));
    this.daemon.restartEngine();
  }

  async appVersion(): Promise<string | null> {
    return MOCK_APP_VERSION;
  }

  async appUpdatePending(): Promise<null> {
    return null;
  }

  async restartApp(): Promise<void> {
    if (typeof location !== "undefined") location.reload();
  }

  async appImageSetup(): Promise<null> {
    return null;
  }

  async installAppImage(): Promise<void> {
    throw new Error("Only the AppImage has a setup.");
  }

  async pickStemsModel(): Promise<string | null> {
    return "/examples/stems/four-split";
  }

  async pickSpeaker(): Promise<string | null> {
    return this.daemon.config.chain.speaker?.compensated ? "/examples/speaker/studio.json" : "/examples/speaker/neutral.json";
  }

  async pickCalibrationBundle(): Promise<string | null> {
    return "/examples/room-correction/bundle.json";
  }

  async pickImpulseResponse(): Promise<string | null> {
    const names = Object.keys(IR_FACTS);
    const used = new Set(convList(this.daemon.config.chain).map((c) => c.ir_path));
    const name = names.find((n) => !used.has(IR_DIR + n)) ?? names[2];
    return IR_DIR + name;
  }

  async pickBinauralResponse(): Promise<string | null> {
    return IR_DIR + "example.sofa";
  }

  async importImpedance(): Promise<ParsedImpedance | null> {
    throw new DaemonError(ErrorCode.BAD_STATE, "Open the desktop app to import an impedance curve.");
  }

  async irInfo(path: string): Promise<IrInfo | null> {
    const name = path.split("/").pop() ?? "";
    return IR_FACTS[name] ?? { channels: 2, frames: 32768, rate: 48000 };
  }

  async copyText(text: string): Promise<void> {
    await navigator.clipboard.writeText(text);
  }

  // Overlays live in the process, like the real app's config directory.
  async listOverlays(): Promise<unknown[]> {
    await new Promise((r) => setTimeout(r, this.latency.request));
    return clone([...this.daemon.overlays.values()]);
  }

  async saveOverlay(name: string, data: unknown): Promise<void> {
    await new Promise((r) => setTimeout(r, this.latency.request));
    if (!data || typeof data !== "object" || (data as OverlayData).name !== name) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "the overlay's name and its file name must match");
    }
    this.daemon.overlays.set(name, clone(data as OverlayData));
  }

  async deleteOverlay(name: string): Promise<void> {
    await new Promise((r) => setTimeout(r, this.latency.request));
    this.daemon.overlays.delete(name);
  }

  // The desktop shell in memory: settings, start at login, the volume keys'
  // state. URL switches: `?window=popup|osd` picks the window,
  // `?keys=none|declined|x11` what turning the keys on leads to, `?notray`
  // a desktop without a tray host, `?kde` a KDE Plasma session.

  shell: ShellView = { settings: { ...DEFAULT_UI_SETTINGS }, autostart: false, keys: { state: "off" }, tray: true, kde: false };
  /** Calls a test can look at: "show-main", "hide-popup", "osd:<source>". */
  shellCalls: string[] = [];
  lastOsd: OsdPayload | null = null;
  private shellHandlers = new Set<(e: ShellEvent) => void>();

  private query(): URLSearchParams {
    return new URLSearchParams(typeof location !== "undefined" ? location.search : "");
  }

  windowLabel(): WindowLabel {
    const w = this.query().get("window");
    return w === "popup" || w === "osd" ? w : "main";
  }

  /** Send a shell message to this page (a volume key, an OSD payload). */
  emitShell(e: ShellEvent): void {
    for (const h of this.shellHandlers) h(clone(e));
  }

  async shellView(): Promise<ShellView> {
    if (this.query().has("notray")) this.shell.tray = false;
    if (this.query().has("kde")) this.shell.kde = true;
    return clone(this.shell);
  }

  async setUiSettings(s: UiSettings): Promise<ShellView> {
    await new Promise((r) => setTimeout(r, this.latency.request));
    const step = snapVolumeStep(s.volume_step_db);
    const was = this.shell.settings.volume_keys;
    this.shell.settings = { ...s, volume_step_db: step, zoom: snapZoom(s.zoom) };
    if (s.volume_keys !== was) this.setKeys(s.volume_keys);
    const view = clone(this.shell);
    this.emitShell({ kind: "ui-settings", view });
    return view;
  }

  private setKeys(on: boolean) {
    const send = (keys: KeysState) => {
      this.shell.keys = keys;
      this.emitShell({ kind: "keys-state", keys: clone(keys) });
    };
    if (!on) return send({ state: "off" });
    send({ state: "starting" });
    const mode = this.query().get("keys");
    setTimeout(() => {
      if (!this.shell.settings.volume_keys) return;
      if (mode === "none") send({ state: "unavailable", reason: "No desktop portal is running: on Wayland the volume keys need the desktop's global shortcuts portal (KDE Plasma has it)." });
      else if (mode === "declined") send({ state: "declined" });
      else
        send({
          state: "active",
          via: mode === "x11" ? "x11" : "portal",
          bound: [
            { action: "up", trigger: "Volume Up" },
            { action: "down", trigger: "Volume Down" },
            { action: "mute", trigger: "Volume Mute" },
          ],
        });
    }, 300);
  }

  async setAutostart(on: boolean): Promise<ShellView> {
    await new Promise((r) => setTimeout(r, this.latency.request));
    this.shell.autostart = on;
    const view = clone(this.shell);
    this.emitShell({ kind: "ui-settings", view });
    return view;
  }

  onShell(handler: (e: ShellEvent) => void): () => void {
    this.shellHandlers.add(handler);
    return () => this.shellHandlers.delete(handler);
  }

  showMainWindow(): void {
    this.shellCalls.push("show-main");
  }

  hidePopup(): void {
    this.shellCalls.push("hide-popup");
  }

  osdShow(p: OsdPayload, source: "keys" | "scroll"): void {
    this.shellCalls.push(`osd:${source}`);
    this.lastOsd = clone(p);
  }

  async osdReady(): Promise<OsdPayload | null> {
    // A standalone OSD page in the browser shows a sample level, or the
    // one in the URL (`?window=osd&db=-12.5&muted`).
    const q = this.query();
    const db = q.get("db");
    return this.lastOsd ?? { volume_db: db === null ? -23.5 : Number(db), muted: q.has("muted"), min_db: -80, max_db: q.has("ceiling") ? Number(q.get("ceiling")) : 0, note: q.get("note") };
  }

  // The app process keeps the main view's place while its window is closed
  // to the tray; here the tab's session storage stands in for it, so a
  // reload plays the part of the window being made again.
  saveMainView(m: MainViewMemory): void {
    try {
      sessionStorage.setItem(MAIN_VIEW_KEY, JSON.stringify(m));
    } catch {
      /* no storage: nothing is kept */
    }
  }

  mainCloseReady(m: MainViewMemory | null): void {
    if (m) this.saveMainView(m);
    this.shellCalls.push("main-close-ready");
  }

  async loadMainView(): Promise<MainViewMemory | null> {
    try {
      const raw = sessionStorage.getItem(MAIN_VIEW_KEY);
      return raw ? (JSON.parse(raw) as MainViewMemory) : null;
    } catch {
      return null;
    }
  }
}

const MAIN_VIEW_KEY = "avdsp-mock-main-view";

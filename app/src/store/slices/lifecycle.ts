// The store's connection, daemon events, config and status, engine start and updates, view state.

import type { AppStore } from "../store";
import { type AppUpdateState, type ConnState, type ConnectionInfo, isUnknownMethod } from "../../api/transport";
import type { DaemonEvent, DeviceInfo, EngineConfig, FilterPreset, NowPlaying, PresetInfo, Status, StreamInfo } from "../../api/types";
import { convList, hasSection, irPaths } from "../../lib/chain";
import { designKey, RECOMMENDED_PRESET } from "../../lib/upsampling/filterDesign";
import { type EqRange, type HarmGraphPrefs, saveEqRange, saveHarmGraph } from "../../lib/plot/graphPrefs";
import { saveSpectrumPrefs, type SpectrumPrefs } from "../../lib/plot/spectrum";
import { normalizeBrowserLead, saveBrowserLead, toLeadMode, type BrowserLeadSetting } from "../../lib/browserLead";
import { onWindows } from "../../lib/platform";
import { rateKind } from "../../lib/upsampling/upsamplerRate";
import { meterStore } from "../meters";
import { STEMS_ENABLED } from "../../lib/features";
import { visibleView } from "../mainView";
import { MUSIC_VIEWS } from "./music";
import { blindFingerprint, errorText, stash } from "../shared";
import { spectrumStore } from "../spectrum";
import type { AppState, ViewId } from "../types";

export const lifecycleMethods = {
  connect() {
    if (this.stop) return;
    void this.transport
      .appVersion()
      .then((appVersion) => this.set({ appVersion }))
      .catch(() => undefined);
    void this.transport
      .appImageSetup()
      .then((appImage) => this.set({ appImage }))
      .catch(() => undefined);
    void this.transport
      .appUpdatePending()
      .then((pending) => {
        if (pending) this.markUpdatePending(pending);
      })
      .catch(() => undefined);
    this.stop = this.transport.start({
      onEvent: (e) => this.onEvent(e),
      onConnection: (state, detail) => this.onConnection(state, detail),
    });
  },

  disconnect() {
    this.stop?.();
    this.stop = null;
    this.spectrumSubscribed = null;
    meterStore.clear();
    spectrumStore.clear();
  },

  onConnection(state: ConnState, detail?: string, info?: ConnectionInfo) {
    if (state !== this.state.conn) this.endVolumeGesture();
    if (state !== "up" && this.state.blindRun?.phase === "running") {
      // The engine may still hold the mask: clear it once connected again.
      this.blindMaskStale = true;
      this.blindAbandon("The connection to the engine was lost (engine restarted or stopped).", false);
    }
    if (state === "up") {
      meterStore.clear();
      spectrumStore.clear();
      this.set({ conn: "up", connDetail: null, everConnected: true, starting: false, startError: null, crashLoop: false });
      // Output EQ revisions belong to the daemon instance: read them again.
      this.resetOutputEq();
      void this.loadAll();
      this.syncBrowserLead();
    } else {
      if (state === "down") {
        meterStore.clear();
        spectrumStore.clear();
      }
      this.set({
        conn: state,
        connDetail: detail ?? null,
        crashLoop: state === "down" && info?.crashLoop === true,
        ...(state === "down" ? { starting: false } : {}),
      });
    }
  },

  /** The in-page engine's start button: the click is the user gesture audio needs. */
  startBrowserEngine() {
    this.set({ engineRequested: true, startError: null, starting: true });
    if (!this.stop) {
      this.connect();
      return;
    }
    void this.startEngine();
  },

  async loadAll() {
    const epoch = this.state.connEpoch;
    const statusOrder = this.beginStatusRead();
    const [config, status, streams, nowPlaying] = await Promise.all([
      this.call<EngineConfig>("get_config").catch(() => null),
      this.call<Status>("status").catch(() => null),
      this.call<StreamInfo[]>("list_streams").catch(() => []),
      this.call<NowPlaying | null>("now_playing").catch(() => null),
    ]);
    // Answers from a connection that has since gone are not this daemon's.
    if (epoch !== this.state.connEpoch) return;
    if (config) this.applyConfig(config);
    if (status) this.applyStatus(status, epoch, statusOrder);
    this.setStreams(streams ?? []);
    this.set({ nowPlaying });
    void this.refreshVolume();
    if (this.opts.secondary) return;
    void this.refreshPresets();
    void this.refreshDevices();
    void this.refreshOverlays();
  },

  async refreshConfig() {
    const config = await this.call<EngineConfig>("get_config");
    this.applyConfig(config);
  },

  async refreshPresets() {
    try {
      const presets = await this.call<PresetInfo[]>("list_presets");
      this.set({ presets, caps: { ...this.state.caps, presets: true } });
    } catch (e) {
      if (isUnknownMethod(e)) this.set({ caps: { ...this.state.caps, presets: false } });
    }
  },

  async refreshDevices() {
    try {
      this.devicesFor = this.state.config?.device ?? null;
      const devices = await this.call<DeviceInfo[]>("list_devices");
      this.set({ devices, caps: { ...this.state.caps, devices: true } });
    } catch (e) {
      if (isUnknownMethod(e)) this.set({ caps: { ...this.state.caps, devices: false } });
    }
  },

  onEvent(e: DaemonEvent) {
    switch (e.event) {
      case "meters": {
        const before = meterStore.prevClipped;
        meterStore.push(e.data, typeof performance !== "undefined" ? performance.now() : Date.now());
        // The quantizer's own count rising (not a daemon restart) with the
        // limiter off: offer to turn it on.
        if (!this.state.clipNoLimiter && before !== null && e.data.clipped > before && this.state.config?.chain.limiter?.mode === "off") {
          this.set({ clipNoLimiter: true });
        }
        break;
      }
      case "spectrum":
        // A frame can still be in flight when the page closes or a blind test begins.
        if (this.spectrumSubscribed) spectrumStore.push(e.data, typeof performance !== "undefined" ? performance.now() : Date.now());
        break;
      case "status":
        // Only the live connection's: nothing from before a reconnect.
        if (this.state.conn === "up") this.applyStatus(e.data);
        break;
      case "streams":
        this.setStreams(e.data);
        break;
      case "now_playing":
        this.set({ nowPlaying: e.data });
        break;
      case "config":
        this.applyConfig(e.data);
        break;
      case "presets":
        this.set({ presets: e.data, caps: { ...this.state.caps, presets: true } });
        break;
      case "devices":
        // A sound card came or went (a DAC plugged in or out).
        this.devicesFor = this.state.config?.device ?? null;
        this.set({ devices: e.data });
        break;
    }
  },

  applyConfig(config: EngineConfig) {
    const caps = { ...this.state.caps };
    // `volume` arrived with split EQ and the IR chain: a config
    // that has it comes from a daemon with all three.
    const phase4a = config.volume !== undefined && config.volume !== null;
    if (phase4a || Array.isArray(config.chain.convolution)) caps.convChain = true;
    if (phase4a || config.chain.eq?.right || config.chain.eq?.left) caps.perChannel = true;
    const patch: Partial<AppState> = { config, caps, configEpoch: this.state.connEpoch };
    const run = this.state.blindRun;
    if (run?.phase === "running") {
      if (!config.ab) queueMicrotask(() => this.blindAbandon("A/B was turned off."));
      else if (blindFingerprint(config) !== run.fingerprint) queueMicrotask(() => this.blindAbandon("Side A or side B changed during the run."));
    }
    if (this.state.clipNoLimiter && config.chain.limiter && config.chain.limiter.mode !== "off") patch.clipNoLimiter = false;
    const ups = config.chain.upsampler;
    // Cleared only by the draft itself arriving: a build of an older
    // design that lands while a newer draft waits (failing its check,
    // say) leaves the draft and its errors.
    const draft = this.state.upsDraft?.design;
    if (ups && !ups.preset && draft && ups.design && designKey(ups.design) === designKey(draft)) patch.upsDraft = null;
    this.reconcileUps(ups, patch);
    if (ups && !ups.preset && ups.design) this.lastCustomDesign = ups.design;
    if (ups?.preset && ups.preset !== RECOMMENDED_PRESET && ups.preset !== this.state.lastUpsPreset) {
      patch.lastUpsPreset = ups.preset as FilterPreset;
      stash("ups-preset", ups.preset);
    }
    if (ups && ups.target !== "off") {
      const kind = rateKind(ups.target);
      if (JSON.stringify(this.state.lastUpsTargets[kind]) !== JSON.stringify(ups.target)) {
        patch.lastUpsTargets = { ...this.state.lastUpsTargets, [kind]: ups.target };
        stash("ups-targets", patch.lastUpsTargets);
      }
    }
    const sc = this.stageCapsFromConfig(config);
    if (sc) patch.stageCaps = sc;
    const eq = config.chain.eq;
    if (!this.state.eqDraft && this.state.eqTarget === null) {
      if (!eq && this.state.eqMode !== "linked") patch.eqMode = "linked";
      else if (this.state.eqMode !== "linked" && !hasSection(eq, this.state.eqMode)) patch.eqMode = "linked";
    }
    this.set(patch);
    this.followersAfterConfig();
    this.outputEqAfterConfig();
    // `active` in the device list follows the configured device; re-read it when that changes.
    if (this.state.caps.devices && config.device !== this.devicesFor) void this.refreshDevices();
    for (const c of convList(config.chain)) for (const p of irPaths(c)) void this.loadIrInfo(p);
  },

  /** Change the browser output lead mode (browser UI only). */
  async setBrowserLead(patch: Partial<BrowserLeadSetting>) {
    const prev = this.state.browserLead;
    const next = normalizeBrowserLead({ ...prev, ...patch });
    if (next.mode === prev.mode && next.ms === prev.ms) return;
    this.set({ browserLead: next });
    saveBrowserLead(next);
    if (this.state.transport !== "engine") return;
    try {
      await this.call("set_lead_mode", toLeadMode(next));
    } catch (e) {
      this.set({ browserLead: prev });
      saveBrowserLead(prev);
      this.toast(errorText(e), "error");
    }
  },

  /** Reapply a persisted non-default browser lead after a (re)connect. */
  async syncBrowserLead() {
    if (this.state.transport !== "engine") return;
    const setting = this.state.browserLead;
    if (setting.mode === "live") return;
    try {
      await this.call("set_lead_mode", toLeadMode(setting));
    } catch {
      /* the next explicit change reports an error */
    }
  },

  /** Choose and parse an impedance export. */
  importImpedance() {
    return this.transport.importImpedance();
  },

  async loadIrInfo(path: string) {
    if (path in this.state.irInfo) return;
    this.set({ irInfo: { ...this.state.irInfo, [path]: null } });
    const info = await this.transport.irInfo(path);
    this.set({ irInfo: { ...this.state.irInfo, [path]: info } });
  },

  async loadEngineAtLogin() {
    this.set({ engineAtLogin: await this.transport.engineAtLogin() });
  },

  async setEngineAtLogin(on: boolean) {
    this.set({ engineAtLoginError: null });
    try {
      await this.transport.setEngineAtLogin(on);
    } catch (e) {
      this.set({ engineAtLoginError: e instanceof Error ? e.message : String(e) });
    }
    await this.loadEngineAtLogin();
  },

  /** Start the engine; `atLogin` also enables it for every login. */
  async startEngine(atLogin = false) {
    this.set({ starting: true, startError: null });
    if (atLogin) void this.setEngineAtLogin(true);
    try {
      await this.transport.startEngine();
      // The subscription reconnects on its own; give it time before giving up.
      setTimeout(() => {
        if (this.state.conn !== "up" && this.state.starting) {
          void this.transport.engineLastError().then((reason) => {
            if (this.state.conn === "up" || !this.state.starting) return;
            this.set({
              starting: false,
              startError: reason
                ? `The engine did not start: ${reason}`
                : onWindows()
                  ? "The engine was started but is not answering yet. Its log, %LOCALAPPDATA%\\Audivane\\DSP\\engine.log, shows why."
                  : "The engine was started but is not answering yet. `journalctl --user -u audivane-dsp` shows why.",
            });
          });
        }
      }, 8000);
    } catch (e) {
      this.set({ starting: false, startError: errorText(e) });
    }
  },

  /** The AppImage's per-user setup; on success the app relaunches into the
   *  installed copy (with the engine started), so this returns only on failure. */
  async installAppImage(loginStart: boolean) {
    this.set({ installing: true, startError: null });
    try {
      await this.transport.installAppImage(loginStart);
    } catch (e) {
      this.set({ startError: errorText(e) });
    }
    this.set({ installing: false });
  },

  /** Relaunch the app so it runs the newly installed code. */
  async restartApp() {
    this.set({ restarting: true });
    try {
      await this.whenIdle();
      await this.transport.restartApp();
    } catch (e) {
      this.set({ restarting: false });
      this.toast(errorText(e), "error");
    }
  },

  /** Restart the engine service, still on the old version after an upgrade. */
  async restartEngine() {
    this.set({ restarting: true });
    try {
      await this.whenIdle();
      await this.transport.restartEngine();
    } catch (e) {
      this.toast(errorText(e), "error");
    } finally {
      this.set({ restarting: false });
    }
  },

  markUpdatePending(state: AppUpdateState) {
    // A failure is final; "ready" never replaces it.
    if (this.state.updatePending === "failed") return;
    this.set({ updatePending: state });
  },

  setView(view: ViewId, viewSection?: "binaural") {
    view = visibleView(view, STEMS_ENABLED, this.state.transport);
    // Your music hides every other page.
    if (this.state.music && !MUSIC_VIEWS.includes(view)) view = "music";
    if (view !== "ab" && this.state.blindRun?.phase === "running") this.blindAbandon("You left the A/B view.");
    this.set({ view, viewSection });
    if ((view === "eq" || view === "device") && this.followers().some((f) => !!f.output_id)) void this.refreshOutputEq();
  },

  setSpectrumPrefs(patch: Partial<SpectrumPrefs>) {
    const spectrum = { ...this.state.spectrum, ...patch };
    saveSpectrumPrefs(spectrum);
    this.set({ spectrum });
  },

  setHarmGraph(patch: Partial<HarmGraphPrefs>) {
    const harmGraph = { ...this.state.harmGraph, ...patch };
    saveHarmGraph(harmGraph);
    this.set({ harmGraph });
  },

  setEqRange(eqRange: EqRange) {
    saveEqRange(eqRange);
    this.set({ eqRange });
  }
} satisfies ThisType<AppStore>;

export type LifecycleSlice = typeof lifecycleMethods;

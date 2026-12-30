// The desktop shell around the webviews: the app's own settings (tray click,
// volume keys, on-screen display, start at login), the volume keys' state,
// and the messages between the three windows (main, the tray's volume
// popup, the on-screen display). Served by src-tauri/src/app.rs; the mock
// keeps the same shapes in memory.

/** What a left click on the tray icon does. */
export type TrayClick = "popup" | "menu";
/** When the on-screen display shows: never, after a volume key (or the
 *  tray wheel), or after any level change. */
export type OsdMode = "off" | "keys" | "any";

/** Mirrors `UiSettings` in src-tauri/src/ui_settings.rs. */
export interface UiSettings {
  tray_click: TrayClick;
  volume_keys: boolean;
  /** 0.5 … 3 dB, half-dB steps. */
  volume_step_db: number;
  osd: OsdMode;
  /** Turn the wheel over the tray icon the other way round. */
  reverse_wheel: boolean;
  /** The main window's zoom, one of `ZOOM_LEVELS` (lib/appZoom.ts). */
  zoom: number;
}

/** The volume-key steps the setting offers (dB); the app snaps to them. */
export const VOLUME_STEPS_DB = [0.1, 0.5, 1, 1.5, 2, 2.5, 3];
export function snapVolumeStep(db: number): number {
  if (!Number.isFinite(db)) return 1;
  return VOLUME_STEPS_DB.reduce((best, s) => (Math.abs(s - db) < Math.abs(best - db) ? s : best));
}

export type KeyAction = "up" | "down" | "mute";

/** Mirrors `KeysState` in src-tauri/src/shortcuts.rs. */
export type KeysState =
  | { state: "off" }
  | { state: "system_endpoint" }
  | { state: "starting" }
  | { state: "active"; via: "portal" | "x11" | "windows"; bound: { action: KeyAction; trigger: string }[] }
  | { state: "declined" }
  | { state: "unavailable"; reason: string };

export interface ShellView {
  settings: UiSettings;
  /** The start-at-login entry exists. */
  autostart: boolean;
  keys: KeysState;
  /** A tray icon is up (a tray host is running). */
  tray: boolean;
  /** Running in a KDE Plasma session (`XDG_CURRENT_DESKTOP` lists KDE). */
  kde: boolean;
}

/** What the on-screen display shows. */
export interface OsdPayload {
  volume_db: number | null;
  muted: boolean;
  min_db?: number | null;
  max_db?: number | null;
  /** Instead of a level: why there is none ("Volume is on the DAC"). */
  note?: string | null;
}

export type WindowLabel = "main" | "popup" | "osd";

/** What the main page gets back when its window is made again: closing it
 *  to the tray destroys the webview, so the app process keeps this. */
export interface MainViewMemory {
  view: string;
  scroll_top: number;
}

export type ShellEvent =
  /** Browser mock only: in the app the app process handles the keys itself. */
  | { kind: "volume-key"; action: KeyAction; step_db: number; source: "keys" | "scroll" }
  | { kind: "ui-settings"; view: ShellView }
  | { kind: "keys-state"; keys: KeysState }
  | { kind: "popup-shown" }
  /** The main window is closing to the tray: hand over its place now
   *  (`mainCloseReady`); the page is destroyed right after. */
  | { kind: "main-closing" }
  /** The app was upgraded: it relaunches once the user leaves the window
   *  ("ready"), or it could not relaunch ("failed"). */
  | { kind: "update-pending"; state: "ready" | "failed" }
  | { kind: "osd"; payload: OsdPayload };

export interface ShellTransport {
  /** Which window this page is. */
  windowLabel(): WindowLabel;
  shellView(): Promise<ShellView>;
  setUiSettings(s: UiSettings): Promise<ShellView>;
  setAutostart(on: boolean): Promise<ShellView>;
  /** Shell messages for this page. Returns a stop function. */
  onShell(handler: (e: ShellEvent) => void): () => void;
  showMainWindow(): void;
  hidePopup(): void;
  osdShow(p: OsdPayload, source: "keys" | "scroll"): void;
  /** The OSD page is listening: the latest payload, if any. */
  osdReady(): Promise<OsdPayload | null>;
  /** Keep the main view's place for when the window is made again. */
  saveMainView(m: MainViewMemory): void;
  loadMainView(): Promise<MainViewMemory | null>;
  /** The answer to `main-closing`: the place to keep (null: none). */
  mainCloseReady(m: MainViewMemory | null): void;
}

export const DEFAULT_UI_SETTINGS: UiSettings = { tray_click: "popup", volume_keys: false, volume_step_db: 1, osd: "keys", reverse_wheel: false, zoom: 1 };

/** The slice of Web Storage `BrowserShell` needs. */
export interface ShellStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

/**
 * A shell with nothing behind it: one main window, no tray, volume keys,
 * on-screen display or autostart. Settings are the defaults with volume
 * keys forced off. Transports with no desktop shell (the in-page engine)
 * delegate to this; `BrowserShell` adds this browser's storage.
 */
export class NoopShell implements ShellTransport {
  protected shellHandlers = new Set<(e: ShellEvent) => void>();

  /** Send a shell message to every subscribed page. */
  emitShell(e: ShellEvent): void {
    for (const h of this.shellHandlers) h(e);
  }

  protected viewOf(settings: UiSettings): ShellView {
    return { settings: { ...settings, volume_keys: false }, autostart: false, keys: { state: "off" }, tray: false, kde: false };
  }

  windowLabel(): WindowLabel {
    return "main";
  }

  async shellView(): Promise<ShellView> {
    return this.viewOf({ ...DEFAULT_UI_SETTINGS });
  }

  async setUiSettings(s: UiSettings): Promise<ShellView> {
    const view = this.viewOf(s);
    this.emitShell({ kind: "ui-settings", view });
    return view;
  }

  async setAutostart(): Promise<ShellView> {
    return this.viewOf({ ...DEFAULT_UI_SETTINGS });
  }

  onShell(handler: (e: ShellEvent) => void): () => void {
    this.shellHandlers.add(handler);
    return () => this.shellHandlers.delete(handler);
  }

  showMainWindow(): void {}

  hidePopup(): void {}

  osdShow(_p: OsdPayload, _source: "keys" | "scroll"): void {}

  async osdReady(): Promise<OsdPayload | null> {
    return null;
  }

  saveMainView(_m: MainViewMemory): void {}

  mainCloseReady(_m: MainViewMemory | null): void {}

  async loadMainView(): Promise<MainViewMemory | null> {
    return null;
  }
}

const BROWSER_SETTINGS_KEY = "avdsp-web-ui-settings";
const BROWSER_MAIN_VIEW_KEY = "avdsp-web-main-view";

/**
 * The browser shell: no tray, no volume keys, no on-screen display, one
 * window. Zoom is the browser's own; the settings and the main view's
 * place are kept in this browser's storage.
 */
export class BrowserShell extends NoopShell {
  constructor(private storages: { local?: ShellStorage | null; session?: ShellStorage | null } = {}) {
    super();
  }

  settings(): UiSettings {
    try {
      const raw = this.storages.local?.getItem(BROWSER_SETTINGS_KEY);
      if (raw) return { ...DEFAULT_UI_SETTINGS, ...(JSON.parse(raw) as Partial<UiSettings>), volume_keys: false };
    } catch {
      /* unreadable: the defaults */
    }
    return { ...DEFAULT_UI_SETTINGS };
  }

  override async shellView(): Promise<ShellView> {
    return this.viewOf(this.settings());
  }

  override async setUiSettings(s: UiSettings): Promise<ShellView> {
    const settings = { ...s, volume_keys: false };
    try {
      this.storages.local?.setItem(BROWSER_SETTINGS_KEY, JSON.stringify(settings));
    } catch {
      /* not kept */
    }
    const view = this.viewOf(settings);
    this.emitShell({ kind: "ui-settings", view });
    return view;
  }

  override async setAutostart(): Promise<ShellView> {
    return this.viewOf(this.settings());
  }

  override saveMainView(m: MainViewMemory): void {
    try {
      this.storages.session?.setItem(BROWSER_MAIN_VIEW_KEY, JSON.stringify(m));
    } catch {
      /* not kept */
    }
  }

  override mainCloseReady(m: MainViewMemory | null): void {
    if (m) this.saveMainView(m);
  }

  override async loadMainView(): Promise<MainViewMemory | null> {
    try {
      const raw = this.storages.session?.getItem(BROWSER_MAIN_VIEW_KEY);
      return raw ? (JSON.parse(raw) as MainViewMemory) : null;
    } catch {
      return null;
    }
  }
}

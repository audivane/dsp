// Which platform the app runs on, for wording only (paths, the engine's
// service, the tray). In the app, Windows' WebView2 says so in its user
// agent. In a browser served by the web gateway the box may differ from the
// browser's system, so the gateway's `hello.platform` decides there. In the
// browser mock `?platform=windows` shows the Windows wording. The in-page
// engine runs in the browser: there is no desktop, no service and no tray.

export type DesktopPlatform = "linux" | "windows";
export type Platform = DesktopPlatform | "browser";

let override: DesktopPlatform | null = null;
let browser = false;

/** The web gateway's platform (`hello.platform`, `/api/session`): wins over the user agent. */
export function setPlatformOverride(p: DesktopPlatform | null): void {
  override = p;
}

/** The page runs the in-page engine transport: browser wording and browser limits. */
export function setBrowserPlatform(on: boolean): void {
  browser = on;
}

export function isBrowserPlatform(): boolean {
  return browser;
}

export function platform(): Platform {
  if (browser) return "browser";
  if (override) return override;
  try {
    const q = typeof location !== "undefined" ? new URLSearchParams(location.search).get("platform") : null;
    if (q === "windows" || q === "linux") return q;
    return typeof navigator !== "undefined" && /Windows/i.test(navigator.userAgent) ? "windows" : "linux";
  } catch {
    return "linux";
  }
}

export function onWindows(): boolean {
  return platform() === "windows";
}

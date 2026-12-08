// Which desktop the app runs on, for wording only (paths, the engine's
// service, the tray). Windows' WebView2 says so in its user agent; in the
// browser mock `?platform=windows` shows the Windows wording.

export type Platform = "linux" | "windows";

export function platform(): Platform {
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

// What the "Phone and other computers" section shows, from the gateway's
// status, the last `avdsp web check --json` report and the device list.

import type { PairedDevice } from "../../api/pairing";
import type { CheckReport, CheckStep, PhoneStatus } from "../../api/phone";

export type PanelMain =
  /** Nothing read yet. */
  | "loading"
  /** No gateway in this install (the AppImage, a development build). */
  | "unavailable"
  /** The running gateway predates the app: restart it. */
  | "older"
  | "off"
  | "on";

export interface PanelView {
  main: PanelMain;
  /** Why it is unavailable. */
  why: "appimage" | "missing" | null;
  /** Devices paired (on): none opens the invite by itself. */
  paired: number;
  /** Steps left to do, in the CLI's words (on). */
  todo: CheckStep[];
  /** Steps that only matter for a computer without a screen (on), shown folded. */
  headless: CheckStep[];
  /** The gateway's port. */
  port: number;
  /** Turn on changes the firewall, which asks once: for a password on Linux, for administrator permission on Windows. */
  firewallWillRun: boolean;
  /** The report's platform ("linux", "windows"), or null before a report. */
  platform: string | null;
  /** The gateway did not answer, in its words. */
  error: string | null;
}

/** The gateway's default port. */
export const DEFAULT_PORT = 7380;

/** A step to show in the checklist: a failure, or a note with something to do. */
export function listed(s: CheckStep): boolean {
  return s.state === "fail" || (s.state === "note" && !!s.todo);
}

/** Older helpers embed terminal instructions in the report itself, even
 * when the separate list of manual commands is hidden. Keep the diagnosis. */
export function phoneStepText(s: CheckStep, checklist = false): string {
  const messages = checklist ? [s.todo, s.text] : [s.text, s.todo];
  for (const message of messages) {
    const text = message?.split(/(?<=[.!?])\s+|\n/).filter((part) =>
      !/[`]|\b(?:avdsp|sudo|systemctl|journalctl|loginctl|netsh|netplwiz)\b/i.test(part)
    ).join(" ").trim();
    if (text) return text;
  }
  return s.state === "fail" ? "Check the phone control settings and try again." : "Phone control settings checked.";
}

export function panelView(status: PhoneStatus | null, report: CheckReport | null, devices: PairedDevice[] | null, olderSeen = false): PanelView {
  const view: PanelView = { main: "loading", why: null, paired: 0, todo: [], headless: [], port: report?.port ?? DEFAULT_PORT, firewallWillRun: false, platform: report?.platform ?? null, error: null };
  if (!status) return view;
  if (!status.available) return { ...view, main: "unavailable", why: status.why };
  const gw = status.gateway;
  if (gw) view.port = gw.port;
  view.error = status.error;
  // A fixable firewall step that is not ok: closed, or (ufw) not readable without administrator rights.
  view.firewallWillRun = (report?.steps ?? []).some((s) => s.id === "firewall" && s.can_fix && s.state !== "ok" && s.state !== "skip");
  if (gw && (status.older || olderSeen)) return { ...view, main: "older" };
  if (!gw) return { ...view, main: "off" };
  view.main = "on";
  view.paired = devices ? devices.length : gw.devices;
  for (const s of report?.steps ?? []) {
    if (!listed(s) || s.id === "gateway") continue;
    (s.scope === "headless" ? view.headless : view.todo).push(s);
  }
  return view;
}

/**
 * The volume ceiling Turn on offers (unticked): the higher of -10 dB and the
 * current volume rounded up to a whole dB, so nothing gets quieter; never
 * above 0 dB.
 */
export function ceilingPrefill(volumeDb: number | null | undefined): number {
  const v = typeof volumeDb === "number" && Number.isFinite(volumeDb) ? Math.ceil(volumeDb) : -Infinity;
  const db = Math.min(0, Math.max(-10, v));
  return db === 0 ? 0 : db;
}

/** A ceiling the user typed: a number of dB in -120..0, or null. */
export function parseCeiling(text: string): number | null {
  const v = Number(text.trim().replace("−", "-"));
  return text.trim() !== "" && Number.isFinite(v) && v >= -120 && v <= 0 ? v : null;
}

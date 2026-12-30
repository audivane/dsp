// Browser output lead mode: the persisted choice (browser storage) and the
// wire parameters for `set_lead_mode`. Browser output only; hidden on desktop.

import type { LeadMode } from "../api/generated/LeadMode";

export type BrowserLeadMode = "live" | "safe" | "render_ahead";

export interface BrowserLeadSetting {
  mode: BrowserLeadMode;
  /** Render-ahead depth, milliseconds (kept while another mode is selected). */
  ms: number;
}

export const BROWSER_LEAD_KEY = "avdsp-browser-lead";
export const RENDER_AHEAD_MIN_MS = 2000;
export const RENDER_AHEAD_MAX_MS = 120_000;
export const DEFAULT_RENDER_AHEAD_MS = 10_000;
export const DEFAULT_BROWSER_LEAD: BrowserLeadSetting = { mode: "live", ms: DEFAULT_RENDER_AHEAD_MS };

export function clampRenderAheadMs(ms: number): number {
  if (!Number.isFinite(ms)) return DEFAULT_RENDER_AHEAD_MS;
  return Math.min(RENDER_AHEAD_MAX_MS, Math.max(RENDER_AHEAD_MIN_MS, Math.round(ms)));
}

export function normalizeBrowserLead(value: Partial<BrowserLeadSetting> | null | undefined): BrowserLeadSetting {
  const mode: BrowserLeadMode =
    value?.mode === "safe" || value?.mode === "render_ahead" || value?.mode === "live" ? value.mode : "live";
  const ms = typeof value?.ms === "number" ? clampRenderAheadMs(value.ms) : DEFAULT_RENDER_AHEAD_MS;
  return { mode, ms };
}

export function loadBrowserLead(): BrowserLeadSetting {
  try {
    const raw = localStorage.getItem(BROWSER_LEAD_KEY);
    if (!raw) return { ...DEFAULT_BROWSER_LEAD };
    return normalizeBrowserLead(JSON.parse(raw) as Partial<BrowserLeadSetting>);
  } catch {
    return { ...DEFAULT_BROWSER_LEAD };
  }
}

export function saveBrowserLead(setting: BrowserLeadSetting): void {
  try {
    localStorage.setItem(BROWSER_LEAD_KEY, JSON.stringify(setting));
  } catch {
    /* storage unavailable */
  }
}

export function toLeadMode(setting: BrowserLeadSetting): LeadMode {
  switch (setting.mode) {
    case "live":
      return { mode: "live" };
    case "safe":
      return { mode: "safe" };
    case "render_ahead":
      return { mode: "render_ahead", ms: clampRenderAheadMs(setting.ms) };
  }
}

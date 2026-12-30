// Which controls the in-page engine transport keeps, and the browser wording
// for the calls it replaces. The call table (`api/engine/calls.ts`) is the
// one authority: unsupported calls lose their controls, browser calls keep
// theirs with browser wording.

import { ENGINE_CALLS, engineCallClass, type EngineCallMethod } from "../api/engine/calls";
import type { Transport } from "../api/transport";

/** Dev preview of the player view with the fake player: `?player=fake`. */
export function fakePlayerPreview(): boolean {
  if (typeof location === "undefined") return false;
  const hooksOn = import.meta.env.DEV || import.meta.env.VITE_DSP_TEST_HOOKS === "1";
  return hooksOn && new URLSearchParams(location.search).get("player") === "fake";
}

/** True when the UI shows the browser engine wording: the engine transport, or the fake player preview. */
export function isEngineUi(kind: Transport["kind"] | undefined): boolean {
  return kind === "engine" || (kind === "mock" && fakePlayerPreview());
}

/** False when the engine transport cannot do `method`; the page or control is hidden. */
export function engineSupports(kind: Transport["kind"] | undefined, method: EngineCallMethod): boolean {
  return !isEngineUi(kind) || ENGINE_CALLS[method] !== "unsupported";
}

/** True for a call the browser replaces rather than refuses. */
export function engineBrowserCall(kind: Transport["kind"] | undefined, method: EngineCallMethod): boolean {
  return isEngineUi(kind) && engineCallClass(method) === "browser";
}

/** Whether this browser lets a page choose the audio output (`AudioContext.setSinkId`). */
export function supportsSinkSelection(): boolean {
  if (typeof AudioContext === "undefined") return false;
  return "setSinkId" in AudioContext.prototype;
}

export interface BrowserOutput {
  id: string;
  label: string;
  isDefault: boolean;
}

function plainBrowserOutputs(raw: readonly unknown[]): BrowserOutput[] {
  const out: BrowserOutput[] = [];
  const seen = new Set<string>();
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const d = item as { id?: unknown; label?: unknown; name?: unknown; default?: unknown; active?: unknown };
    const id = typeof d.id === "string" && d.id ? d.id : "default";
    if (seen.has(id)) continue;
    seen.add(id);
    const label = typeof d.label === "string" && d.label ? d.label : typeof d.name === "string" && d.name ? d.name : id === "default" ? "Browser default" : id;
    out.push({ id, label, isDefault: d.default === true || id === "default" });
  }
  if (!out.some((d) => d.id === "default")) {
    out.unshift({ id: "default", label: "Browser default", isDefault: true });
  }
  return out;
}

/**
 * The device picker's options in the in-page engine. With `setSinkId` the
 * browser's own outputs (default first); without it only "Browser default",
 * since the page cannot move the output anyway.
 */
export function browserOutputs(raw: readonly unknown[], canSelect = supportsSinkSelection()): BrowserOutput[] {
  const list = plainBrowserOutputs(raw);
  if (canSelect) return list;
  return [{ id: "default", label: "Browser default", isDefault: true }];
}

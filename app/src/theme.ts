// Skin choice (System / Dark / Light), persisted per viewer.

import { useSyncExternalStore } from "react";

export type Skin = "system" | "dark" | "light";
export const SKINS: { id: Skin; label: string }[] = [
  { id: "system", label: "System" },
  { id: "dark", label: "Dark" },
  { id: "light", label: "Light" },
];

const KEY = "avdsp-skin";
const listeners = new Set<() => void>();
// Painters read colors every frame; a computed-style lookup each time costs
// a style recalc. The cache empties when the skin changes.
const varCache = new Map<string, string>();

let current: Skin = read();

function read(): Skin {
  try {
    const v = localStorage.getItem(KEY);
    // Midnight was renamed Dark and Graphite was retired: both move to Dark
    // and the new name is saved.
    if (v === "midnight" || v === "graphite") {
      localStorage.setItem(KEY, "dark");
      return "dark";
    }
    if (v === "system" || v === "dark" || v === "light") return v;
  } catch {
    /* ignore */
  }
  return "dark";
}

function prefersDark(): boolean {
  try {
    return window.matchMedia("(prefers-color-scheme: dark)").matches;
  } catch {
    return true;
  }
}

export function resolvedSkin(s: Skin = current): Exclude<Skin, "system"> {
  return s === "system" ? (prefersDark() ? "dark" : "light") : s;
}

function apply() {
  document.documentElement.setAttribute("data-skin", resolvedSkin());
  varCache.clear();
  for (const l of listeners) l();
}

export function setSkin(s: Skin) {
  current = s;
  try {
    localStorage.setItem(KEY, s);
  } catch {
    /* ignore */
  }
  apply();
}

export function initTheme() {
  apply();
  // The popup and the on-screen display are other windows of the same app:
  // a skin picked in the main window reaches them through storage events.
  try {
    window.addEventListener("storage", (e) => {
      if (e.key !== KEY) return;
      current = read();
      apply();
    });
  } catch {
    /* ignore */
  }
  try {
    window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
      if (current === "system") apply();
    });
  } catch {
    /* ignore */
  }
}

export function useSkin(): Skin {
  return useSyncExternalStore(
    (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    () => current,
  );
}

/** Read a CSS custom property from the root (for canvas painters). */
export function cssVar(name: string): string {
  let v = varCache.get(name);
  if (v === undefined) {
    v = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
    // An empty read may be a sheet not yet loaded: only cache real values.
    if (v) varCache.set(name, v);
  }
  return v;
}

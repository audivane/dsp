// Closing the main window to the tray destroys its webview (see
// src-tauri/src/app.rs), so a page made again starts afresh. The view comes
// back from local storage like after a restart; the scroll position of the
// view is kept by the app process (`saveMainView` / `loadMainView`), so it
// returns too, but not after a real restart.

import { useEffect, type RefObject } from "react";
import type { MainViewMemory } from "../api/shell";
import type { Transport } from "../api/transport";
import type { LayoutClass } from "../lib/layoutClass";
import { shellTransport } from "./shell";
import { STEMS_ENABLED } from "../lib/features";
import { canEditSpeaker } from "../lib/speaker";
import type { EditorView, ViewId } from "./types";

//
// Remote is the home page of a phone browser only. The desktop app, and a
// browser at medium or wide width, open on the remembered editor. A width
// change never moves away from the page shown, except that wide has no
// Remote: growing to wide returns to the remembered editor. Showing Remote
// never replaces the remembered editor, so that return and the next start
// find the editor last used.

/** Session storage: the page this browser tab showed, so a reload keeps it. */
export const SESSION_VIEW_KEY = "avdsp-session-view";

const ALL_VIEW_IDS: readonly ViewId[] = ["eq", "files", "codec", "conv", "ups", "out", "visualizer", "routing", "ab", "device", "stems", "opus", "pitch", "speaker", "crossfeed", "harmonics", "limiter", "remote", "player"];

/** The browser player owns its mixer independently of the packaged desktop stage. */
export function offersStems(kind: Transport["kind"]) {
  return kind === "engine" || STEMS_ENABLED;
}

function viewIds(stemsEnabled: boolean = STEMS_ENABLED): readonly ViewId[] {
  return stemsEnabled ? ALL_VIEW_IDS : ALL_VIEW_IDS.filter((v) => v !== "stems");
}

const VIEW_IDS: readonly ViewId[] = viewIds();

/** The default page a hidden page redirects to. */
export const DEFAULT_VIEW: ViewId = "eq";

/** Native file jobs are available only in the desktop shell and its dev harness. */
export function desktopFiles(kind: Transport["kind"]) {
  return kind === "tauri" || (import.meta.env.DEV && kind === "mock" && new URLSearchParams(globalThis.location?.search).has("files"));
}

export function visibleView(view: ViewId, stemsEnabled: boolean = STEMS_ENABLED, transport?: Transport["kind"]): ViewId {
  if (view === "speaker" && transport && transport !== "engine" && !canEditSpeaker(transport)) return DEFAULT_VIEW;
  if ((view === "files" || view === "codec") && transport && !desktopFiles(transport)) return DEFAULT_VIEW;
  return transport !== "engine" && !stemsEnabled && view === "stems" ? DEFAULT_VIEW : view;
}

/** A stored page id, or null when it is not a page this build has. */
export function knownView(id: unknown, stemsEnabled: boolean = STEMS_ENABLED): ViewId | null {
  const ids = stemsEnabled === STEMS_ENABLED ? VIEW_IDS : viewIds(stemsEnabled);
  return ids.includes(id as ViewId) ? (id as ViewId) : null;
}

/** The page a new window opens on. */
export function startView(o: {
  transport: Transport["kind"];
  layout: LayoutClass;
  /** The editor stored from the last run. */
  editor: EditorView;
  /** The page this browser tab showed before a reload (null: a fresh tab). */
  session: ViewId | null;
}): ViewId {
  const stemsEnabled = offersStems(o.transport);
  const editor = visibleView(o.editor, stemsEnabled, o.transport) as EditorView;
  if (o.transport === "tauri") return editor;
  const session = o.session ? visibleView(o.session, stemsEnabled, o.transport) : null;
  const page = session ?? (o.layout === "compact" ? "remote" : editor);
  return viewForLayout(page, o.layout, editor, stemsEnabled);
}

/** The page to show at this width class: the same one, except Remote at wide. A hidden Stems page redirects to the default. */
export function viewForLayout(view: ViewId, layout: LayoutClass, editor: EditorView, stemsEnabled: boolean = STEMS_ENABLED): ViewId {
  const shown = visibleView(view, stemsEnabled);
  const remembered = visibleView(editor, stemsEnabled) as EditorView;
  return shown === "remote" && layout === "wide" ? remembered : shown;
}

/** The remembered editor after `view` shows. */
export function editorAfter(view: ViewId, editor: EditorView, stemsEnabled: boolean = STEMS_ENABLED): EditorView {
  const shown = visibleView(view, stemsEnabled);
  return shown === "remote" ? (visibleView(editor, stemsEnabled) as EditorView) : (shown as EditorView);
}

/** Saves at most once per `delayMs` while scrolling; the last value always goes out. */
export function scrollKeeper(save: (m: MainViewMemory) => void, delayMs = 250) {
  let timer: ReturnType<typeof setTimeout> | null = null;
  let pending: MainViewMemory | null = null;
  const send = () => {
    timer = null;
    if (pending) save(pending);
    pending = null;
  };
  return {
    note(m: MainViewMemory) {
      pending = m;
      if (!timer) timer = setTimeout(send, delayMs);
    },
    flush() {
      if (timer) clearTimeout(timer);
      send();
    },
  };
}

/** Where to scroll `view` back to, when the memory is about it. */
function restoreTop(m: MainViewMemory | null, view: string): number | null {
  if (!m || m.view !== view || !Number.isFinite(m.scroll_top) || m.scroll_top <= 0) return null;
  return m.scroll_top;
}

let restored = false;
/** The view area's place right now (set while the view area is mounted). */
let current: (() => MainViewMemory) | null = null;

/** Where the main view is now, for the close handshake (null before the
 *  view area is shown, e.g. on the engine-down screen). */
export function currentMainView(): MainViewMemory | null {
  return current ? current() : null;
}

/** Keep `el`'s scroll position for `view`, and put it back once per page. */
export function useMainViewMemory(el: RefObject<HTMLElement | null>, view: string) {
  useEffect(() => {
    const t = shellTransport();
    const node = el.current;
    if (!t || !node || restored) return;
    restored = true;
    let cancelled = false;
    const stop = () => {
      cancelled = true;
    };
    // The user moving first wins over the restore.
    const opts = { passive: true, once: true } as const;
    node.addEventListener("wheel", stop, opts);
    node.addEventListener("pointerdown", stop, opts);
    node.addEventListener("keydown", stop, opts);
    void t.loadMainView().then((m) => {
      const top = restoreTop(m, view);
      if (top === null) return;
      // The view may still be filling in (plots, lists): try for a moment.
      const until = performance.now() + 1500;
      const step = () => {
        if (cancelled) return;
        node.scrollTop = top;
        if (Math.abs(node.scrollTop - top) > 1 && performance.now() < until) requestAnimationFrame(step);
      };
      step();
    });
    return () => {
      node.removeEventListener("wheel", stop);
      node.removeEventListener("pointerdown", stop);
      node.removeEventListener("keydown", stop);
    };
    // Once per page: the first view shown is the one restored.
  }, []);

  useEffect(() => {
    const t = shellTransport();
    const node = el.current;
    if (!t || !node) return;
    const keeper = scrollKeeper((m) => t.saveMainView(m));
    const here = () => ({ view, scroll_top: node.scrollTop });
    const onScroll = () => keeper.note(here());
    node.addEventListener("scroll", onScroll, { passive: true });
    current = here;
    return () => {
      node.removeEventListener("scroll", onScroll);
      if (current === here) current = null;
      keeper.flush();
    };
  }, [el, view]);
}

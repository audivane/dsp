// Moving between the Signal path and the editors it links to. The selected
// stage, the side and channel being inspected and the EQ cursor are session
// memory: kept while the app runs, so visiting an editor and coming back
// finds the same row focused. Nothing here writes to the engine: links
// only change the view (and, for Main EQ, which output the EQ page shows).

import type { AppState, ViewId } from "../../store/types";
import type { EqChannel } from "./eqCompare";
import { reconcileSelection, type LinkTarget, type PathStageId } from "./route";

export interface PathMemory {
  selected: PathStageId;
  /** The side the inspector shows (not the side playing). */
  inspect: "a" | "b";
  channel: EqChannel;
  /** The EQ comparison's cursor, Hz (null: none placed). */
  cursorHz: number | null;
  /** The editor a link opened: it shows a way back while it stays open. */
  returnTo: ViewId | null;
  /** Put focus back on the selected row when the view shows next. */
  refocus: boolean;
}

const DEFAULTS: PathMemory = { selected: "eq", inspect: "a", channel: 0, cursorHz: null, returnTo: null, refocus: false };

let memory: PathMemory = { ...DEFAULTS };

export function pathMemory(): Readonly<PathMemory> {
  return memory;
}

export function rememberPath(patch: Partial<PathMemory>) {
  memory = { ...memory, ...patch, selected: reconcileSelection(patch.selected ?? memory.selected) };
}

/** Tests: forget everything. */
export function resetPathMemory() {
  memory = { ...DEFAULTS };
}

/** The store calls a link needs, and nothing else. */
export interface PathNavigator {
  getState(): Pick<AppState, "blindRun" | "view">;
  setView(view: ViewId): void;
  setEqTarget(target: string | null): void;
}

/** Entering the Signal path would end a running blind test (leaving A/B compare abandons it): not from here. */
export function canEnterPath(state: Pick<AppState, "blindRun">): boolean {
  return state.blindRun?.phase !== "running";
}

export const BLIND_ENTRY_TITLE = "Finish or stop the blind test in A/B compare first";

/**
 * Open the Signal path from the sidebar or the way back, with focus on the
 * selected row. Returns false when a blind test keeps the view.
 */
export function enterPath(nav: PathNavigator): boolean {
  if (!canEnterPath(nav.getState())) return false;
  rememberPath({ returnTo: null, refocus: true });
  nav.setView("chain");
  return true;
}

/** The view a link opens. */
export function linkView(target: LinkTarget): ViewId {
  return target.kind === "main_eq" ? "eq" : target.view;
}

/**
 * Follow an inspector link. Main EQ always opens the main output's EQ, even
 * when the EQ page last showed another device: inspecting alone never
 * changes that choice, opening Main EQ does.
 */
export function followLink(nav: PathNavigator, target: LinkTarget) {
  const view = linkView(target);
  if (target.kind === "main_eq") nav.setEqTarget(null);
  rememberPath({ returnTo: view, refocus: true });
  nav.setView(view);
}

/** Whether the view area should offer the way back now. */
export function showBack(state: Pick<AppState, "blindRun" | "view">): boolean {
  return memory.returnTo !== null && memory.returnTo === state.view && canEnterPath(state);
}

/** The user went elsewhere: the way back is no longer about this visit. */
export function noteView(view: ViewId) {
  if (view !== "chain" && view !== memory.returnTo && memory.returnTo !== null) rememberPath({ returnTo: null, refocus: false });
}

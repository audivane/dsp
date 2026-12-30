// The import flow's state: the deck text, the daemon's draft of that text
// and Apply. Answers to older or cancelled requests are dropped, and a
// superseded request ends silently.

import type { CustomCircuitDraft } from "../../../api/generated";
import { applicable, draftProblem } from "../../../lib/harmonics/customCircuit";

type ImportFlow = {
  /** The file name, or "pasted" for typed text. */
  name: string;
  text: string;
  /** The newest request (increasing); answers to older ones are ignored. */
  request: number;
  checking: boolean;
  fitting?: boolean;
  expert?: "full" | "bounded";
  expertContext?: string;
  fitContext?: string;
  draft?: CustomCircuitDraft;
  /** The text `draft` was made from. */
  checkedText?: string;
  error?: string;
};

type ImportAction =
  | { type: "load"; name: string; text: string }
  | { type: "edit"; text: string }
  | { type: "check"; request: number; expert?: "full" | "bounded"; expertContext?: string; fitContext?: string }
  | { type: "cancel"; request: number }
  | { type: "checked"; request: number; text: string; draft: CustomCircuitDraft }
  | { type: "superseded"; request: number }
  | { type: "check_failed"; request: number; message: string }
  | { type: "failed"; message: string };

export const initialImport: ImportFlow = { name: "pasted", text: "", request: 0, checking: false };

export function importReducer(state: ImportFlow, action: ImportAction): ImportFlow {
  switch (action.type) {
    case "load":
      return { ...initialImport, request: state.request, name: action.name, text: action.text };
    case "edit":
      return action.text === state.text ? state : { ...state, text: action.text, name: state.text ? state.name : "pasted", error: undefined };
    case "check":
      return { ...state, request: action.request, checking: true, expert: action.expert, expertContext: action.expertContext, draft: undefined, fitting: action.fitContext !== undefined, fitContext: action.fitContext, error: undefined };
    case "cancel":
      return { ...state, request: action.request, checking: false };
    case "checked":
      if (action.request !== state.request) return state;
      if (state.fitting && !action.draft.quick_fit && !action.draft.diagnostics.length) {
        return { ...state, checking: false, error: "The engine did not return a quick fit." };
      }
      return { ...state, checking: false, draft: action.draft, checkedText: action.text };
    case "superseded":
      return action.request === state.request ? { ...state, checking: false } : state;
    case "check_failed":
      if (action.request !== state.request) return state;
      return { ...state, checking: false, error: action.message };
    case "failed":
      return { ...state, error: action.message };
  }
}

/** Whether the shown draft is for the text as it stands. */
export function isStale(state: ImportFlow): boolean {
  return state.draft !== undefined && state.checkedText !== state.text;
}

export type ImportStatus = { canApply: boolean; text: string; tone: "plain" | "warn" | "ok" };

/** What Apply waits for, in words. */
export function importStatus(state: ImportFlow, context?: string): ImportStatus {
  const wait = (text: string, tone: ImportStatus["tone"] = "plain") => ({ canApply: false, text, tone });
  const { draft } = state;
  if (state.error) return wait(state.error, "warn");
  if (!state.text.trim()) return wait("Choose a file, load the example or paste a deck.");
  if (state.checking) return wait(state.fitting ? "Fitting." : "Checking.");
  if (!draft) return wait("Check the deck to continue.");
  if (isStale(state)) return wait("The text changed. Check it again.");
  if (state.expert && (state.expertContext !== context || draft.circuit?.version !== 2 || draft.circuit.expert !== state.expert)) {
    return wait(draftProblem(draft) ?? "Expert settings or playback conditions changed. Check again.", "warn");
  }
  if (draft.quick_fit && state.fitContext !== context) return wait("The load or rate changed. Run Quick fit again.");
  const problem = draftProblem(draft);
  if (problem || !applicable(draft)) return wait(problem ?? "The circuit did not build.", "warn");
  if (draft.quick_fit) return { canApply: true, text: "Applies the parametric model without a circuit solver.", tone: "ok" };
  return { canApply: true, text: `Admitted at ${draft.gate.solver_rate_hz / 1000} kHz. Ready to apply.`, tone: "ok" };
}

/** One pending edit or native import per editor. Only a running job needs IPC to stop. */
export function importScheduler(cancelNative: () => void) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let running = false;
  let request = 0;
  function stop() {
    clearTimeout(timer);
    if (running) cancelNative();
    running = false;
    return ++request;
  }
  function start(id: number, typing: boolean, run: () => Promise<void>) {
    const begin = () => {
      if (id !== request) return;
      running = true;
      void run().finally(() => { if (id === request) running = false; });
    };
    if (typing) timer = setTimeout(begin, 450);
    else begin();
  }
  return { stop, start, current: () => request };
}

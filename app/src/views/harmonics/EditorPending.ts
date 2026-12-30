import { createContext, useContext, useLayoutEffect } from "react";

export type EditorState = { id: string; pending: boolean };
export const ReportEditor = createContext<((state: EditorState | null) => void) | null>(null);
export const InstalledCircuit = createContext<string | undefined>(undefined);

// Only the mounted editor for an installed device can compare path measurements.
// Draft builders have no corresponding audio or readout.
export function useEditorPending(pending: boolean) {
  const report = useContext(ReportEditor);
  const id = useContext(InstalledCircuit);
  useLayoutEffect(() => {
    if (!report || !id) return;
    report({ id, pending });
    return () => report(null);
  }, [report, id, pending]);
}

import { createContext, useContext, useState, type ReactNode } from "react";
import { useApp } from "../../store/store";
import { useDesktopLibrary } from "../effects/DesktopLibrary";
import type { Delivery, ExportSettings, Track } from "./api";
import "./files.css";

export type FileView = "files" | "codec";
export const defaults: ExportSettings = { mode: "studio", trim_db: 0, tail: false, dither: false, format: "wav32" };

function useSession() {
  const [track, setTrack] = useState<Track>();
  const [options, setOptions] = useState(defaults);
  const [busy, setBusy] = useState<{ label: string; view: FileView }>();
  const [result, setResult] = useState<Delivery>();
  const speaker = useApp((s) => s.view === "speaker");
  const library = useDesktopLibrary(speaker || !!track, !!track);
  return { track, setTrack, options, setOptions, busy, setBusy, result, setResult, library };
}

export const FileSession = createContext<ReturnType<typeof useSession> | null>(null);

export function DesktopFileSession({ children }: { children: ReactNode }) {
  const session = useSession();
  return <FileSession.Provider value={session}>{children}</FileSession.Provider>;
}

export function useFileEditor() {
  const session = useContext(FileSession);
  if (!session) return null;
  const { options, setOptions, setResult } = session;
  return {
    ...session,
    update(patch: Partial<ExportSettings>) {
      setResult(undefined);
      setOptions({ ...options, ...patch });
    },
  };
}

import { useEffect, useState } from "react";
import type { Companion, DesktopLibrary } from "../../api/transport";
import { fileName } from "../../lib/chain";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";

/** Returning from a companion can add exports or remove an earlier choice.
 * Only the latest request from this view may publish results. */
export function useDesktopLibrary(enabled = true, clearOnRefresh = false) {
  const st = store();
  const [library, setLibrary] = useState<DesktopLibrary>();
  useEffect(() => {
    if (!enabled) return;
    const discover = st.transport.desktopLibrary?.bind(st.transport);
    if (!discover) return;
    let revision = 0;
    const refresh = async () => {
      const request = ++revision;
      if (clearOnRefresh) setLibrary(undefined);
      try {
        const result = await discover();
        if (request === revision) setLibrary(result);
      } catch {
        if (request !== revision) return;
        setLibrary(undefined);
        st.toast("Could not read the Audivane library.", "error");
      }
    };
    void refresh();
    window.addEventListener("focus", refresh);
    return () => {
      ++revision;
      window.removeEventListener("focus", refresh);
    };
  }, [st, enabled, clearOnRefresh]);
  return library;
}

export function OpenCompanion({ app, label }: { app: Companion; label: string }) {
  const st = store();
  const [starting, setStarting] = useState(false);
  const missing = useApp((s) => s.status?.waiting_for_device);
  async function open() {
    if (starting || !st.transport.openCompanion) return;
    setStarting(true);
    try {
      await st.transport.openCompanion(app);
    } catch (err) {
      st.toast(errorText(err), "error");
    } finally {
      setStarting(false);
    }
  }
  return (
    <>
      <button type="button" className="btn" disabled={starting} aria-busy={starting} onClick={() => void open()}>
        {starting ? "Starting…" : label}
      </button>
      {app === "roomcal" && missing && <span className="hint" role="status">Connect an output device before measuring.</span>}
    </>
  );
}

export function LibrarySelect({ label, paths, value, disabled, onChange }: {
  label: string;
  paths: string[];
  value: string;
  disabled?: boolean;
  onChange: (path: string) => void;
}) {
  return (
    <select className="plain library-select" aria-label={label} disabled={disabled}
      value={paths.includes(value) ? value : ""} onChange={(e) => onChange(e.target.value)}>
      <option value="" disabled>Choose from library…</option>
      {paths.map((path) => <option key={path} value={path}>{fileName(path)}</option>)}
    </select>
  );
}

export function LibraryApply({ label, paths, action, disabled, apply }: {
  label: string;
  paths: string[];
  action: string;
  disabled: boolean;
  apply: (path: string) => Promise<boolean>;
}) {
  const [selection, setSelection] = useState("");
  const [busy, setBusy] = useState(false);
  const path = paths.includes(selection) ? selection : "";
  async function submit() {
    if (!path || busy || disabled) return;
    setBusy(true);
    try {
      if (await apply(path)) setSelection("");
    } finally {
      setBusy(false);
    }
  }
  return (
    <>
      <LibrarySelect label={label} paths={paths} value={path} onChange={setSelection} disabled={busy} />
      <button type="button" className="btn" disabled={busy || disabled || !path} onClick={() => void submit()}>{action}</button>
    </>
  );
}

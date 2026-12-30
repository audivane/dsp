// What the web transport shows over the app: an upload's progress, and the
// text to copy by hand when the browser refused to copy it.

import { useEffect, useRef } from "react";
import { setWebUi, useWebUi } from "../../api/webUi";
import { fmtBytes } from "./UploadsPanel";
import "./web.css";

function UploadBar() {
  const up = useWebUi((s) => s.upload);
  if (!up) return null;
  const pct = up.total > 0 ? Math.min(100, Math.round((up.loaded / up.total) * 100)) : 0;
  const files =
    up.filesTotal && up.filesTotal > 0
      ? `${up.filesDone ?? 0} of ${up.filesTotal} files, `
      : "";
  return (
    <div className="web-upload" role="status" aria-live="polite">
      <span className="text">
        Uploading {up.name}: {files}
        {fmtBytes(up.loaded)} of {fmtBytes(up.total)}
      </span>
      <progress max={100} value={pct} aria-label={`Upload of ${up.name}`} />
      <button className="btn small" onClick={up.cancel}>
        Cancel
      </button>
    </div>
  );
}

function CopyDialog() {
  const text = useWebUi((s) => s.copy);
  const area = useRef<HTMLTextAreaElement>(null);
  useEffect(() => {
    if (text === null) return;
    area.current?.focus();
    area.current?.select();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setWebUi({ copy: null });
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [text]);
  if (text === null) return null;
  return (
    <div className="web-scrim" onMouseDown={(e) => e.target === e.currentTarget && setWebUi({ copy: null })}>
      <div className="web-dialog" role="dialog" aria-modal="true" aria-labelledby="web-copy-title">
        <h2 id="web-copy-title">Copy this text</h2>
        <p className="hint">This browser does not allow copying from a plain HTTP page. Select the text and copy it yourself.</p>
        <textarea ref={area} className="web-copy-text" readOnly value={text} onFocus={(e) => e.currentTarget.select()} />
        <div className="row">
          <button className="btn primary" onClick={() => setWebUi({ copy: null })}>
            Done
          </button>
        </div>
      </div>
    </div>
  );
}

export function WebOverlays() {
  return (
    <>
      <UploadBar />
      <CopyDialog />
    </>
  );
}

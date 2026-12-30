import { useState } from "react";
import { NumberInput } from "../../components/NumberInput";
import type { CrossfeedConfig } from "../../api/types";
import { fileName } from "../../lib/chain";
import { errorText } from "../../store/shared";
import { canEditSpeaker } from "../../lib/speaker";
import { store, useApp } from "../../store/store";
import { LibrarySelect, OpenCompanion, useDesktopLibrary } from "./DesktopLibrary";

export function BinauralEditor({ config, disabled, onApply }: {
  config: CrossfeedConfig;
  disabled: boolean;
  onApply: (path: string, azimuth: number, elevation: number) => void;
}) {
  const st = store();
  const desktop = useApp((s) => canEditSpeaker(s.transport));
  const speaker = useApp((s) => s.config?.chain.speaker?.enabled);
  const conflict = speaker && config.enabled;
  const azimuth = config.speaker_azimuth_deg ?? 30;
  const elevation = config.speaker_elevation_deg ?? 0;
  const library = useDesktopLibrary();
  const responses = library ? [...library.brir, ...library.hrtf] : [];
  const [file, setFile] = useState(config.binaural_path ?? "");
  const [selection, setSelection] = useState("");
  const removed = !!selection && !responses.includes(selection);
  const path = removed ? "" : selection || file;
  const [az, setAz] = useState(String(azimuth));
  const [el, setEl] = useState(String(elevation));
  const [picking, setPicking] = useState(false);
  const wav = path.toLowerCase().endsWith(".wav");
  const a = wav ? azimuth : Number(az);
  const e = wav ? elevation : Number(el);
  const valid = wav || (az !== "" && el !== "" && a >= 5 && a <= 90 && e >= -30 && e <= 30);
  const unchanged = config.mode === "binaural" && path === config.binaural_path && a === azimuth && e === elevation;

  async function choose() {
    setPicking(true);
    try {
      const chosen = await st.transport.pickBinauralResponse();
      if (chosen) {
        setSelection("");
        setFile(chosen);
        st.setStageError("crossfeed", null);
      }
    } catch (err) {
      st.setStageError("crossfeed", errorText(err));
    } finally {
      setPicking(false);
    }
  }

  return (
    <form className="binaural-editor" aria-label="Binaural response" onSubmit={(event) => {
      event.preventDefault();
      if (path && valid && !unchanged && !disabled && !conflict && !picking) onApply(path, a, e);
    }}>
      <div className="row">
        <span className="k">Response file</span>
        {responses.length > 0 && (
          <LibrarySelect label="Binaural library" paths={responses} value={path} disabled={disabled || picking}
            onChange={(chosen) => {
              setSelection(chosen);
              st.setStageError("crossfeed", null);
            }} />
        )}
        <button type="button" className="btn" disabled={disabled || picking} onClick={() => void choose()}>
          {path ? "Change file…" : "Choose file…"}
        </button>
        {path && !responses.includes(path) && <span className="hint" title={path}>{fileName(path)}</span>}
        {library?.roomcal && <OpenCompanion app="roomcal" label="Open Roomcal" />}
      </div>
      {removed && <div className="notice warn" role="alert">That response is no longer in the library. Choose another file.</div>}
      {!wav && (
        <div className="row">
          <span className="k">Speaker angles</span>
          <label className="field">
            <span className="lbl">Azimuth ±</span>
            <NumberInput value={Number(az) || 0} min={5} max={90} step={1} disabled={disabled} aria-label="Azimuth in degrees" onCommit={(v) => setAz(String(v))} />
            <span className="unit">°</span>
          </label>
          <label className="field">
            <span className="lbl">Elevation</span>
            <NumberInput value={Number(el) || 0} min={-30} max={30} step={1} disabled={disabled} aria-label="Elevation in degrees" onCommit={(v) => setEl(String(v))} />
            <span className="unit">°</span>
          </label>
        </div>
      )}
      <div className="row">
        <button type="submit" className="btn" disabled={disabled || conflict || picking || !path || !valid || unchanged}>Apply binaural</button>
        {!path && <span className="hint">SOFA, four-channel WAV (LL, LR, RL, RR), HeSuVi or Impulcifer.</span>}
        {wav && <span className="hint">WAV responses use the recorded front speaker pair.</span>}
      </div>
      {desktop && (
        <div className="row">
          <button type="button" className="link-btn" onClick={() => st.setView("speaker")}>Virtual speaker</button>
          <span className="hint">{speaker ? "Turn off the virtual speaker before enabling binaural playback." : "Binaural playback and the virtual speaker cannot run together."}</span>
        </div>
      )}
    </form>
  );
}

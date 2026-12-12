import { useState } from "react";
import { NumberInput } from "../../components/NumberInput";
import type { CrossfeedConfig } from "../../api/types";
import { errorText, store } from "../../store/store";

export function BinauralEditor({ config, disabled, onApply }: {
  config: CrossfeedConfig;
  disabled: boolean;
  onApply: (path: string, azimuth: number, elevation: number) => void;
}) {
  const st = store();
  const azimuth = config.speaker_azimuth_deg ?? 30;
  const elevation = config.speaker_elevation_deg ?? 0;
  const [path, setPath] = useState(config.binaural_path ?? "");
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
        setPath(chosen);
        st.setStageError("crossfeed", null);
      }
    } catch (err) {
      st.setStageError("crossfeed", errorText(err));
    } finally {
      setPicking(false);
    }
  }

  return (
    <form aria-label="Binaural response" onSubmit={(event) => {
      event.preventDefault();
      if (path && valid && !unchanged && !disabled && !picking) onApply(path, a, e);
    }}>
      <div className="row">
        <span className="k">Response file</span>
        <button type="button" className="btn small" disabled={disabled || picking} onClick={() => void choose()}>
          {path ? "Change file…" : "Choose file…"}
        </button>
        {path && <span className="hint" title={path}>{path.split(/[\\/]/).pop()}</span>}
      </div>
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
        <button type="submit" className="btn small" disabled={disabled || picking || !path || !valid || unchanged}>Apply binaural</button>
        {!path && <span className="hint">SOFA or a HeSuVi/Impulcifer WAV.</span>}
        {wav && <span className="hint">WAV responses use the recorded front speaker pair.</span>}
      </div>
    </form>
  );
}

import { useEffect, useRef, useState } from "react";
import type { HarmonicsClipReadout, HarmonicsConfig } from "../../api/generated";
import { Seg } from "../../components/Seg";
import { deepEqual } from "../../lib/chain";
import { fmtDb } from "../../lib/format";
import { calibrateGain, calibrationState, withPostGain, type CalibrationReceipt } from "../../lib/harmonics/gainStaging";
import { pathFromConfig, type HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { driveFollows, slotRole, volumePosition } from "../../lib/harmonics/signalPath";
import { store, useApp } from "../../store/store";
import { errorText } from "../../store/shared";
import type { Edit } from "./HarmonicsEdit";
import { HarmonicsNumber } from "./HarmonicsNumber";

// Identify replacements without treating part tweaks, trim or solver-rate edits as replacements.
function upstream(path: HarmonicsPath, id: string) {
  const i = path.devices.findIndex(d => d.id === id);
  if (i < 0) return null;
  return JSON.stringify(path.devices.slice(0, i).map(d => d.kind === "amplifier"
    ? [d.preset, d.import_revision, d.circuit?.model.kind]
    : [d.kind]));
}

export function useGainStaging(stage: HarmonicsConfig, path: HarmonicsPath, commit: Edit, generation: { readonly current: number }, disabled: boolean) {
  const [target, setTarget] = useState(-3);
  const [auto, setAuto] = useState(false);
  const [match, setMatch] = useState(false);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [receipt, setReceipt] = useState<CalibrationReceipt>();
  const ticket = useRef(0);
  const st = store();
  const blind = useApp(s => !!s.status?.ab?.blind || s.blindRun?.phase === "running");
  const context = useApp(s => JSON.stringify([s.connEpoch, s.status?.output_rate, s.status?.load_calibration?.[0],
    s.status?.load_calibration_held_generation, blind]));
  const confirmation = useApp(s => receipt && calibrationState(receipt, context,
    s.config?.chain.harmonics, s.stageDrafts.harmonics, !!s.stageErrors.harmonics));
  useEffect(() => { if (confirmation === "discard") setReceipt(undefined); }, [confirmation]);
  const power = path.devices.findLastIndex(d => slotRole(d) === "power");
  const id = path.devices[power]?.id;
  const available = !!id && !disabled && !blind && driveFollows(path, volumePosition(stage), power)
    && st.transport.kind !== "mock";
  useEffect(() => () => { ticket.current++; }, []);
  const cancel = () => { ticket.current++; setBusy(false); setNote(""); setReceipt(undefined); };

  async function stageGain(base: HarmonicsConfig, candidate: HarmonicsConfig, replacing: boolean) {
    const seq = ++ticket.current;
    const version = generation.current;
    const { connEpoch, status } = st.getState();
    const rate = status?.output_rate;
    const sameContext = () => {
      const s = st.getState();
      return version === generation.current && connEpoch === s.connEpoch
        && rate === s.status?.output_rate && !s.status?.ab?.blind && s.blindRun?.phase !== "running";
    };
    const valid = () => seq === ticket.current && sameContext() && deepEqual(st.stage("harmonics"), base);
    if (!valid()) return;
    setReceipt(undefined);
    setBusy(true);
    setNote("");
    let result = candidate;
    let message = "";
    try {
      result = await calibrateGain(candidate, target, match ? base : undefined, rate, async config => {
        const r = await st.call<HarmonicsClipReadout>("harmonics_readout", { config, clip_only: true });
        if (!valid()) throw new Error("Calibration cancelled.");
        return r;
      });
    } catch (e) {
      // Preserve the requested preamp replacement, never an intermediate gain.
      message = errorText(e);
    } finally {
      if (seq === ticket.current) setBusy(false);
    }
    if (!valid()) return;
    if (replacing || !deepEqual(result, candidate)) {
      commit(current => sameContext() && deepEqual(current, base) ? result : current);
    }
    if (!message) setReceipt({ config: result, context });
    setNote(message);
  }

  const edit: Edit = (fn, mode) => {
    cancel();
    if (auto && available && id && mode !== "drag" && deepEqual(st.stage("harmonics"), stage)) {
      const next = fn(stage);
      const p = pathFromConfig(next);
      if (p && upstream(p, id) !== null && upstream(p, id) !== upstream(path, id)) {
        void stageGain(stage, next, true);
        return;
      }
    }
    commit(fn, mode);
  };
  const choose = (db: number) => { setTarget(db); setNote(""); setReceipt(undefined); };
  const version = generation.current;
  const outputControl = <div className="gain-controls">
    <HarmonicsNumber label="Output compensation (dB)" min={-24} max={24} step={0.1}
      value={stage.post_gain_db ?? 0} disabled={disabled || busy || blind}
      onCommit={db => edit(c => generation.current === version && deepEqual(c, stage) ? withPostGain(c, db) : c)} />
  </div>;
  const controls = id && <div className="gain-staging">
    <div className="gain-controls">
      <HarmonicsNumber label="Clip target (dB)" min={-24} max={3} step={0.1}
        value={target} disabled={!available || busy} onCommit={choose} />
      <Seg<number> label="Target clip point" options={[[-3, "−3 dB"], [0, "0 dB"], [3, "+3 dB"]]}
        value={target} disabled={!available || busy} onChange={choose} />
    </div>
    <div className="gain-controls">
      <label className="check"><input type="checkbox" checked={match} disabled={!available || busy}
        onChange={e => setMatch(e.target.checked)} />Match level at 1 kHz</label>
      <label className="check"><input type="checkbox" checked={auto} disabled={!available || busy}
        onChange={e => setAuto(e.target.checked)} />Recalibrate on preamp change</label>
      <button type="button" className="btn small" disabled={!available || busy}
        onClick={() => void stageGain(stage, stage, false)}>Calibrate</button>
      {!available && <p>Requires a connected engine and volume before the final power amp, outside blind listening.</p>}
    </div>
    {outputControl}
  </div>;
  const feedback = confirmation === "confirmed" ? `Clip target reached within 0.15 dB of ${fmtDb(target, 2)} dB.` : note;
  const notice = !blind && (busy || feedback) && <p className="gain-notice" role="status">{busy
    ? <>Calibrating… <button type="button" className="link-btn" onClick={cancel}>Cancel</button></>
    : <>{feedback} <button type="button" className="link-btn" onClick={cancel}>Dismiss</button></>}</p>;
  return { edit, controls, outputControl, notice };
}

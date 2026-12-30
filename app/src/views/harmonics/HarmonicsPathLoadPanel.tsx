import { useEffect, useState, type ReactNode } from "react";
import type { LoadRef } from "../../api/generated";
import { NumberInput } from "../../components/NumberInput";
import { InlineError } from "../../components/StageParts";
import type { HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { loadGroups } from "../../lib/harmonics/outputStage";
import { HarmonicsNumber } from "./HarmonicsNumber";
import { fmtOhm as fmtNominal, useImportCurve } from "./HarmonicsOutputStage";
import { loadTitle, PanelHead } from "./HarmonicsPathPanelParts";

export function LoadPanel({ outputControl, termination: t, terminalPeak, disabled, setTermination, setPeak }: {
  outputControl: ReactNode;
  termination: HarmonicsPath["termination"];
  terminalPeak: number;
  disabled: boolean;
  setTermination: (termination: HarmonicsPath["termination"]) => void;
  setPeak: (peak: number) => void;
}) {
  return <>
    <PanelHead role="Load" name={loadTitle(t)}>
      <span className="hint">Your headphones or speakers, remembered for each jack level (line, speaker) and kept when you change the system, unless that system brings its own. Level and clip point are measured for it.</span>
    </PanelHead>
    {t.kind === "speaker" ? (
      <div className="pn-body"><LoadChoice load={t.load} disabled={disabled} setLoad={(load) => setTermination({ kind: "speaker", load })} /></div>
    ) : (
      <div className="pn-body">
        <div className="pn-col">
          <h3>Line input</h3>
          <HarmonicsNumber label="Termination (Ω)" value={t.impedance_ohm} min={50} max={1_000_000} disabled={disabled}
            onCommit={(impedance_ohm) => setTermination({ kind: "line", impedance_ohm })} />
          <p>This path ends at line level (no power amp): the load is the next input.</p>
        </div>
      </div>
    )}
    <div className="pn-wide">
      {outputControl}
      <details className="harm-advanced">
        <summary>Load jack calibration</summary>
        <HarmonicsNumber label="Load nominal peak (V)" value={terminalPeak} min={0.01} max={1000} disabled={disabled}
          onCommit={setPeak} />
      </details>
    </div>
    <InlineError slot="harmonics" />
  </>;
}

/** Choose a load: flat resistor first, then the headphone and speaker archetypes, or an imported curve. */
function LoadChoice({ load, disabled, setLoad }: { load: LoadRef; disabled: boolean; setLoad: (load: LoadRef) => void }) {
  const { busy, importCurve } = useImportCurve(setLoad);
  const flat = load.kind === "resistor";
  const [ohm, setOhm] = useState(flat ? load.ohm : 32);
  useEffect(() => { if (load.kind === "resistor") setOhm(load.ohm); }, [load]);
  const opt = (id: string, name: string, nominal: number, description: string) => (
    <button key={id} type="button" className="load-opt" role="radio" aria-checked={load.kind === "archetype" && load.id === id} disabled={disabled}
      title={description} onClick={() => setLoad({ kind: "archetype", id })}>
      <i className="dot" /><span>{name}</span><span className="z">{fmtNominal(nominal)}</span>
    </button>
  );
  return <div className="load-choice">
    <div className="pn-col">
      <h3>Flat</h3>
      <div className={"flat-row" + (flat ? " on" : "")}>
        <button type="button" role="radio" aria-checked={flat} disabled={disabled} onClick={() => setLoad({ kind: "resistor", ohm })}><i className="dot" />Flat (resistor), ohms</button>
        <NumberInput className="num-input" aria-label="Flat load in ohms" value={ohm} min={0.1} max={100_000} disabled={disabled}
          onCommit={(v) => { setOhm(v); setLoad({ kind: "resistor", ohm: v }); }} />
        <span className="unit">Ω</span>
      </div>
      <p>A plain resistor: no frequency-dependent load.</p>
    </div>
    {loadGroups().map((g) => (
      <div key={g.label} className="pn-col">
        <h3>{g.label}</h3>
        <div className="load-list" role="radiogroup" aria-label={g.label}>{g.loads.map((l) => opt(l.id, l.name, l.nominal_ohm, l.description))}</div>
      </div>
    ))}
    <div className="pn-col">
      <h3>Measured</h3>
      {load.kind === "curve" && <div className="load-opt" aria-checked role="radio"><i className="dot" /><span>{load.name || "Imported curve"}</span><span className="z">{load.points.length} points</span></div>}
      <button type="button" className="btn small" disabled={disabled || busy} title="Choose an impedance export in ZMA, CSV or plain text" onClick={() => void importCurve()}>
        {busy ? "Importing…" : "Import a curve…"}
      </button>
    </div>
  </div>;
}

import { useEffect, useState } from "react";
import type { CircuitModel, HarmonicsPreset } from "../../api/generated";
import { circuitFamilies, referenceCircuitDevice, type CircuitFamily } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { circuitLevel, DEFAULT_LINE_LOAD, fittedDevice, newAmplifier, type Amplifier, type PathDevice } from "../../lib/harmonics/harmonicsDevices";
import { ApproximationPicker } from "./HarmonicsApproximation";
import { HarmonicsCircuitAssembly } from "./HarmonicsCircuitAssembly";
import { PanelHead } from "./HarmonicsPathPanelParts";
import { HarmonicsPicker, pickerMatches } from "./HarmonicsPickers";

export function AddPanel({ kind, presets, disabled, blocked, onAdd, onCancel, cancelCurve }: {
  kind: "rec" | "pre" | "power";
  presets: HarmonicsPreset[];
  disabled: boolean;
  blocked: (device: PathDevice) => string | undefined;
  onAdd: (device: PathDevice) => void;
  onCancel: () => void;
  cancelCurve: () => void;
}) {
  const [family, setFamily] = useState<CircuitFamily | "fitted" | null>(null);
  useEffect(() => setFamily(null), [kind]);
  const level = kind === "power" ? "speaker" : "line";
  const title = kind === "rec" ? "Add a recording device" : kind === "pre" ? "Add a preamp" : "Add a power amp";
  if (kind === "rec") {
    const tapes = presets.filter((p) => p.layer.kind === "hysteresis");
    return <>
      <PanelHead role="Recording" name={title} />
      <div className="pn-wide">
        <p className="stage-note">Tape is part of the record: it plays before the Source at a fixed drive and never follows the volume.</p>
        <ApproximationPicker presets={tapes} onCancel={onCancel} blocked={(layer) => blocked(fittedDevice("line", layer))}
          onPick={(layer) => onAdd(fittedDevice("line", layer))} />
      </div>
    </>;
  }
  const fitted = kind === "pre" ? "Line approximation" : "Power approximation";
  return <>
    <PanelHead role={kind === "pre" ? "Preamp" : "Power amp"} name={title} />
    <div className="pn-wide">
      {family === null ? (
        <HarmonicsPicker title="Choose a device" searchLabel="Search devices" onCancel={onCancel}>
          {(query) => {
            const choices = [
              ...circuitFamilies.filter(({ id }) => kind === "power" ? true : id === "line_stage").map(({ id, label }) => ({ id: id as CircuitFamily | "fitted", name: label, group: "Build a circuit" })),
              { id: "fitted" as const, name: fitted, group: "Build an approximation" },
            ].filter((c) => pickerMatches(query, c.name));
            if (!choices.length) return <p className="stage-note">No matching devices.</p>;
            return ["Build a circuit", "Build an approximation"].map((group) => {
              const list = choices.filter((c) => c.group === group);
              return list.length > 0 && <div key={group} className="harm-picker-group" role="group" aria-label={group}>
                <div className="side-label" aria-hidden="true">{group}</div>
                {list.map((c) => <button type="button" key={c.id} className="harm-system" disabled={disabled} onClick={() => setFamily(c.id)}>{c.name}</button>)}
              </div>;
            });
          }}
        </HarmonicsPicker>
      ) : family === "fitted" ? (
        <ApproximationPicker presets={presets.filter((p) => p.layer.kind !== "hysteresis")} onCancel={() => { cancelCurve(); setFamily(null); }}
          blocked={(layer) => blocked(fittedDevice(level, layer))} onPick={(layer) => onAdd(fittedDevice(level, layer))} />
      ) : (
        <HarmonicsCircuitAssembly family={family} disabled={disabled} blocked={(model) => blocked(circuitDevice(model))}
          onApply={(model) => onAdd(circuitDevice(model))} onCancel={() => setFamily(null)} />
      )}
    </div>
  </>;
}

function circuitDevice(model: CircuitModel): Amplifier {
  const level = circuitLevel(model);
  const reference = referenceCircuitDevice(model.kind, level === "speaker");
  const { impedance, ...input } = reference.inputs[0];
  return {
    ...newAmplifier(level), active_model: "circuit",
    circuit: { model, ...(reference.circuit.solver_rate ? { solver_rate: reference.circuit.solver_rate } : {}) },
    input: { ...input, impedance_ohm: impedance.kind === "resistor" ? impedance.ohm : DEFAULT_LINE_LOAD },
    output: { ...reference.outputs[0] },
  };
}

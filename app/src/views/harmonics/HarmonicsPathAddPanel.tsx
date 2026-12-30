import { useEffect, useState } from "react";
import type { HarmonicsPreset } from "../../api/generated";
import { circuitFamilies, referenceCircuitDevice, type CircuitFamily, type StockCircuitModel } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { circuitLevel, DEFAULT_LINE_LOAD, fittedDevice, newAmplifier, type Amplifier, type PathDevice } from "../../lib/harmonics/harmonicsDevices";
import { ApproximationPicker } from "./HarmonicsApproximation";
import { HarmonicsCircuitAssembly } from "./HarmonicsCircuitAssembly";
import { PanelHead } from "./HarmonicsPathPanelParts";
import { HarmonicsPicker, pickerMatches } from "./HarmonicsPickers";
import { CustomCircuitImport } from "./custom/CustomCircuitImport";
import { rememberImport } from "./custom/customCircuitStore";
import { EXAMPLE_DECKS, type ExampleDeck } from "./custom/exampleDecks";
import { customDevice, type PathLoads } from "../../lib/harmonics/customCircuit";

export function AddPanel({ kind, presets, disabled, loads, blocked, onAdd, onCancel, cancelCurve }: {
  kind: "rec" | "pre" | "power";
  presets: HarmonicsPreset[];
  disabled: boolean;
  /** What a device added here drives, for importing a custom circuit. */
  loads?: PathLoads;
  blocked: (device: PathDevice) => string | undefined;
  onAdd: (device: PathDevice) => void;
  onCancel: () => void;
  cancelCurve: () => void;
}) {
  const [family, setFamily] = useState<CircuitFamily | "fitted" | "custom" | { deck: ExampleDeck } | null>(null);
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
  const fitted = kind === "pre" ? "Parametric line stage" : "Parametric power stage";
  return <>
    <PanelHead role={kind === "pre" ? "Preamp" : "Power amp"} name={title} />
    <div className="pn-wide">
      {family === null ? (
        <HarmonicsPicker title="Choose a device" searchLabel="Search stock circuits, reference decks and parametric models" onCancel={onCancel} controls={
          <div className="harm-circuit-toolbar">
            <button type="button" className="btn primary" disabled={disabled} onClick={() => setFamily("custom")}>
              Import custom circuit
            </button>
            <span className="hint">Paste circuit text, open a file or pick a reference deck below.</span>
          </div>
        }>
          {(query) => {
            const choices: { id: string; name: string; group: string; pick: () => void }[] = [
              ...circuitFamilies
                .filter(({ id }) => kind === "power" || id === "line_stage")
                .map(({ id, label }) => ({ id, name: label, group: "Stock circuits", pick: () => setFamily(id) })),
              ...EXAMPLE_DECKS
                .filter((deck) => kind === "power" || deck.level === "line")
                .map((deck) => ({ id: `deck:${deck.id}`, name: deck.name, group: "Reference circuit decks", pick: () => setFamily({ deck }) })),
              { id: "fitted", name: fitted, group: "Approximations", pick: () => setFamily("fitted") },
            ].filter((c) => pickerMatches(query, c.name));
            if (!choices.length) return <p className="stage-note">No matching circuits or parametric models.</p>;
            return ["Stock circuits", "Reference circuit decks", "Approximations"].map((group) => {
              const list = choices.filter((c) => c.group === group);
              return list.length > 0 && <div key={group} className="harm-picker-group" role="group" aria-label={group}>
                <div className="side-label" aria-hidden="true">{group}</div>
                {list.map((c) => <button type="button" key={c.id} className="harm-system" disabled={disabled} onClick={c.pick}>{c.name}</button>)}
              </div>;
            });
          }}
        </HarmonicsPicker>
      ) : family === "custom" || (typeof family === "object" && family !== null) ? (
        <CustomCircuitImport
          title={typeof family === "object" ? family.deck.name : "Custom circuit"}
          initialDeck={typeof family === "object" ? family.deck : undefined}
          loads={loads} disabled={disabled} onCancel={() => setFamily(null)}
          onApply={(draft) => {
            const device = customDevice(draft);
            const reason = blocked(device);
            if (reason) return reason;
            if (draft.circuit) rememberImport(draft.circuit);
            onAdd(device);
            return undefined;
          }} />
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

function circuitDevice(model: StockCircuitModel): Amplifier {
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

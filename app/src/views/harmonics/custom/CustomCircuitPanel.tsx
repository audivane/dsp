import "./customCircuit.css";
// A custom circuit inside the Harmonics device panel: the
// fixed notes that apply to it, the parts editor and replacing the deck from
// a file. Also the Standard-or-higher solver rate row and the read-only jacks.

import { useEffect, useState } from "react";
import type { CircuitSolverRate } from "../../../api/generated";
import { Seg } from "../../../components/Seg";
import {
  customCircuitOf, customModel, CUSTOM_TEXT, settleLiveEdit, unavailableCustomRate,
  type CustomCircuitModel, type LiveEditView,
} from "../../../lib/harmonics/customCircuit";
import type { Amplifier } from "../../../lib/harmonics/harmonicsDevices";
import { formatSi } from "../../../lib/format";
import { store, useApp } from "../../../store/store";
import { CustomCircuitParts } from "./CustomCircuitParts";
import { useImported } from "./customCircuitStore";

type Mode = "drag" | "commit";

export function CustomCircuitPanel({ device, model: configModel, disabled, end, set }: {
  device: Amplifier;
  model: CustomCircuitModel;
  disabled: boolean;
  end?: () => void;
  set: (fn: (device: Amplifier) => Amplifier, mode?: Mode) => void;
}) {
  const [live, setLive] = useState<LiveEditView>({ since: 0 });
  const edit = useApp((s) => s.status?.custom_circuit_edit);
  const stageError = useApp((s) => s.stageErrors.harmonics);
  const drafting = useApp((s) => "harmonics" in s.stageDrafts);
  useEffect(() => {
    setLive((view) => settleLiveEdit(view, configModel, drafting, edit, device.id, stageError));
  }, [configModel, drafting, edit, device.id, stageError]);
  // The latest edit sent until the daemon settles it; the config otherwise.
  const model = live.sent ?? configModel;
  const circuit = customCircuitOf(model);
  const imported = useImported(circuit);
  const setModel = (next: CustomCircuitModel, mode?: Mode) => {
    // The daemon coalesces live edits: every step goes out, the latest wins.
    // A new edit replaces an earlier refusal's message, so a repeat of it is seen.
    store().clearStageError("harmonics");
    const { status, stageErrors } = store().state;
    setLive({ sent: next, since: status?.custom_circuit_edit?.requested ?? 0, error: stageErrors.harmonics });
    set((current) => current.circuit?.model.kind === "custom" ? { ...current, circuit: { ...current.circuit, model: next } } : current, mode);
  };
  const reset = imported && (() => setModel(customModel(imported)));
  return (
    <div className="cc-panel">
      {circuit.expert && <p className="stage-note">Expert / {circuit.expert === "bounded"
        ? "Drive protection attenuates above the input peak and caps drive at 1.25× peak, independently of the musical limiter."
        : "Full drive"}</p>}
      {live.refused && <div className="notice warn" role="alert">Not applied: {live.refused} The previous values keep playing.</div>}
      <CustomCircuitParts model={model} jacks={device} imported={imported} disabled={disabled} end={end} onChange={setModel} onReset={reset}
        refusal={live.refused} status={live.sent && <span className="hint" role="status">Applying</span>} />
    </div>
  );
}

const TIERS: [CircuitSolverRate, string, string?][] = [
  ["standard", "Standard"],
  ["high", "High"],
  ["highest", "Highest", "High CPU load can cause dropouts."],
  ["auto", "Auto", "Starts and stops at Standard for a custom circuit."],
];

/** The solver rate for a custom circuit: Low and Match output are unavailable. */
export function CustomSolverRateRow({ rate, disabled, onChange }: { rate: CircuitSolverRate; disabled: boolean; onChange: (rate: CircuitSolverRate) => void }) {
  return (
    <>
      <div className="row">
        <span className="k">Solver rate</span>
        <Seg<CircuitSolverRate> label="Solver rate" value={rate} disabled={disabled} onChange={onChange}
          options={[["low", "Low", CUSTOM_TEXT.standard, true], ...TIERS, ["output", "Match output", CUSTOM_TEXT.standard, true]]} />
      </div>
      {unavailableCustomRate(rate) && <p className="stage-note warn-t" role="status">{CUSTOM_TEXT.standard}</p>}
    </>
  );
}

/** The device's jacks from the file, read-only. */
export function CustomJacks({ device }: { device: Amplifier }) {
  const { input, output } = device;
  return (
    <div className="kv cc-jacks" aria-label="Jacks from the file">
      <span className="k">Input resistance</span><span className="v">{formatSi(input.impedance_ohm, "Ω")}</span>
      <span className="k">Input peak</span><span className="v">{formatSi(input.nominal_peak_v, "V")}</span>
      <span className="k">Output</span><span className="v txt">{output.level === "speaker" ? "Speaker or headphone level" : "Line level"}</span>
      <span className="k">Output peak</span><span className="v">{formatSi(output.nominal_peak_v, "V")}</span>
      <span className="k" />
      <span className="v txt hint">Jacks change in the file. Import it again to apply them.</span>
    </div>
  );
}

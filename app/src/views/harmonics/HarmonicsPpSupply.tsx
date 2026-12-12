import { useState } from "react";
import type { PpSupply } from "../../api/generated";
import { optionalCircuitValue, ppSupplyParts, ppSupplyProblem } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { CircuitField } from "./HarmonicsCircuitAssembly";

/** The push-pull supply's parts and their fields, one list (an approximation's column); changes apply together. */
export function HarmonicsPpSupply({ supply, disabled, apply }: {
  supply: PpSupply;
  disabled: boolean;
  apply: (supply: PpSupply) => void;
}) {
  const [draft, setDraft] = useState<Partial<PpSupply>>();
  const values = draft ?? supply;
  const problem = ppSupplyProblem(values);
  const field = (part: (typeof ppSupplyParts)[number], field: (typeof ppSupplyParts)[number]["fieldDefinitions"][number]) => (
    <CircuitField key={field.id} field={field} value={values[field.id as keyof PpSupply]} disabled={disabled}
      fallback={field.optional ? optionalCircuitValue("pp_pentode", part.id, field.id) : undefined}
      onChange={(value) => {
        const next = { ...values };
        if (value === undefined) delete next[field.id as keyof PpSupply];
        else Object.assign(next, { [field.id]: value });
        setDraft(next);
      }} />
  );
  const actions = draft && <div className="row">
    {problem && <p className="stage-note" role="status">{problem}</p>}
    <button type="button" className="btn small" onClick={() => setDraft(undefined)}>Discard supply changes</button>
    <button type="button" className="btn small primary" disabled={disabled || !!problem} onClick={() => {
      if (problem) return;
      apply(draft as PpSupply);
      setDraft(undefined);
    }}>Apply supply changes</button>
  </div>;
  return <div className="pp-supply-inline" role="group" aria-label="Supply components">
      {ppSupplyParts.map((part) => (
        <div key={part.id} data-pp-supply-part={part.id} className="pp-supply-part">
          <h5>{part.label}</h5>
          {part.fieldDefinitions.map((f) => field(part, f))}
        </div>
      ))}
      {actions}
    </div>;
}

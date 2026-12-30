import { useMemo, useState } from "react";
import type { CustomCircuit } from "../../../api/generated";
import { previewCircuit } from "../../../lib/harmonics/previewCircuit";
import { CustomSchematic } from "./CustomSchematic";
import { displayId, partSummary, pinList } from "./customParts";

const unedited = new Set<string>();

/** Source only. A fit result has no editable circuit, and a failed live
 * size check may have returned just the diagnostics. */
export function SourcePreview({ text, checked }: { text: string; checked?: CustomCircuit }) {
  const circuit = useMemo(() => checked ?? previewCircuit(text), [checked, text]);
  const [selected, select] = useState("");
  const part = circuit?.parts.find(p => p.id === selected) ?? circuit?.parts.find(p =>
    Object.values(p.pins).includes(circuit.ports.input.node)) ?? circuit?.parts[0];
  if (!circuit || !part) return (
    <p className="stage-note">Source preview unavailable. Check the deck for diagnostics.</p>
  );
  return (
    <section className="cc-source-preview" aria-label="Read-only source schematic">
      <div className="harm-circuit-toolbar">
        <strong>Source schematic / Read only</strong>
        <span className="hint">{circuit.parts.length} parts / {circuit.nodes.length} non-ground nodes</span>
      </div>
      <CustomSchematic circuit={circuit} selected={part.id} select={select} edited={unedited} />
      <div className="cc-preview-part" aria-live="polite">
        <strong>{displayId(part.id)} / {partSummary(part)}</strong>
        <span>{pinList(part).map(({ label, node }) => label + " " + node).join(", ")}</span>
      </div>
    </section>
  );
}

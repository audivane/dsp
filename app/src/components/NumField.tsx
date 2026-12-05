// A labelled number field: shows the value formatted, takes typed text on
// focus, commits on Enter or blur (Escape restores); arrow keys and the wheel
// nudge it (Shift: fine). Built on the shared NumberInput.

import { parseNumber } from "../lib/format";
import { NumberInput } from "./NumberInput";

export function NumField({ label, unit, value, format, parse = parseNumber, onCommit, disabled, title, className, step, min, max }: { label: string; unit?: string; value: number; format: (v: number) => string; parse?: (text: string) => number | null; onCommit: (v: number) => void; disabled?: boolean; title?: string; className?: string; step?: number; min?: number; max?: number }) {
  return (
    <label className={className ? "field " + className : "field"} title={title}>
      <span className="lbl">{label}</span>
      <NumberInput value={value} format={format} parse={parse} onCommit={onCommit} disabled={disabled} step={step} min={min} max={max} title={title} />
      {unit && <span className="unit">{unit}</span>}
    </label>
  );
}

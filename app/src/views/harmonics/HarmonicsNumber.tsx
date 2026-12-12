import { useId } from "react";
import { NumberInput } from "../../components/NumberInput";
import { Row } from "./HarmonicsCircuitParts";

/** A labelled number field; a unit in brackets at the end of the label ("Input impedance (Ω)") shows beside the field. */
export function HarmonicsNumber({ label, value, min, max, step, disabled, onCommit }: {
  label: string;
  value: number;
  min: number;
  max: number;
  step?: number;
  disabled: boolean;
  onCommit: (value: number) => void;
}) {
  const id = useId();
  const [, name = label, unit] = /^(.*?)(?: \(([^)]+)\))?$/.exec(label) ?? [];
  return (
    <Row id={id} label={name} title={`${name}, ${min} to ${max}${unit ? ` ${unit}` : ""}`}>
      <span className="numfield">
        <NumberInput id={id} className="num-input" value={value} min={min} max={max} step={step} disabled={disabled} onCommit={onCommit}
          format={(v) => String(Number(v.toPrecision(6)))} />
        {/* A fixed unit column keeps stacked inputs lined up. */}
        <span className="unit unit-col">{unit}</span>
      </span>
    </Row>
  );
}

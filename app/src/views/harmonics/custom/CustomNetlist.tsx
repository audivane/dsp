import type { CustomCircuit, CustomPart } from "../../../api/generated";
import type { Amplifier } from "../../../lib/harmonics/harmonicsDevices";
import "./customReview.css";

// Match custom/text.rs terminal order independently of JSON property order.
function partLine(part: CustomPart): string {
  const { id, pins, kind } = part;
  switch (kind) {
    case "resistor": return `${id} ${pins.a} ${pins.b} ${part.ohm}`;
    case "capacitor": return `${id} ${pins.a} ${pins.b} ${part.farad}`;
    case "inductor": return `${id} ${pins.a} ${pins.b} ${part.henry}`;
    case "voltage_source": return `${id} ${pins.plus} ${pins.minus} dc ${part.volts}`;
    case "current_source": return `${id} ${pins.from} ${pins.to} dc ${part.amps}`;
    case "pot": return `${id} ${pins.top} ${pins.wiper} ${pins.bottom} ${part.ohm} ${part.fraction}`;
    case "diode": return `${id} ${pins.anode} ${pins.cathode} ${part.model}`;
    case "triode": return `${id} ${pins.plate} ${pins.grid} ${pins.cathode} ${part.model}`;
    case "pentode": return `${id} ${pins.plate} ${pins.grid} ${pins.screen} ${pins.cathode} ${part.model}`;
    case "output_transformer": return `${id} ${pins.plate} ${pins.rail} ${pins.out} ${part.model}`;
    case "bjt":
    case "mosfet":
    case "jfet": {
      const nodes = "collector" in pins ? [pins.collector, pins.base, pins.emitter] : [pins.drain, pins.gate, pins.source];
      const settings = Object.entries(part.overrides ?? {}).flatMap(([key, value]) =>
        value === undefined ? [] : [`${key}=${value}`]);
      return [id, ...nodes, part.model, ...settings].join(" ");
    }
  }
}

export type DeckJacks = Pick<Amplifier, "input" | "output">;

export function deckText(circuit: CustomCircuit, jacks?: DeckJacks): string {
  const { parts, ports } = circuit;
  const declarations = jacks ? [
    `.in ${ports.input.node} ${jacks.input.impedance_ohm} ${jacks.input.nominal_peak_v}`,
    `.out ${ports.output.node} ${jacks.output.level} ${jacks.output.nominal_peak_v}`,
  ] : [`* Input node: ${ports.input.node}`, `* Output node: ${ports.output.node}`];
  return [...declarations, ...parts.map(partLine), ".end"].join("\n");
}

export function CustomNetlist({ circuit, jacks }: { circuit: CustomCircuit; jacks?: DeckJacks }) {
  const { parts, nodes } = circuit;
  return (
    <section className="cc-netlist" aria-label="Read-only netlist">
      <strong>{parts.length} parts / {nodes.length} non-ground nodes</strong>
      <p className="stage-note">Current values in SI units. {jacks
        ? "Includes the installed input and output jacks."
        : "Jack values are unavailable. Restore the .in and .out declarations before importing."}</p>
      <pre tabIndex={0} aria-label="Current circuit parts">{deckText(circuit, jacks)}</pre>
    </section>
  );
}

import type { CustomCircuit, CustomPart } from "../../../api/generated";
import type { Layout, Wire } from "./schematicGeometry";
import { pinList } from "./customParts";

// Position, label offset, orientation, and the exact pin map for the fixed drawing.
type J113Position = [number, number, number, number, boolean, CustomPart["kind"], Record<string, string>];
const stage: Record<string, J113Position> = {
  v1: [50, 80, 24, -3, false, "voltage_source", { plus: "rail", minus: "0" }],
  rfeed: [139, 33, -3, 23, false, "resistor", { a: "rail", b: "t2" }],
  cfeed: [206, 91, -22, 2, true, "capacitor", { a: "t2", b: "0" }],
  rd: [272, 83, 21, -3, true, "resistor", { a: "t2", b: "d" }],
  rin: [88, 203, 0, -32, false, "resistor", { a: "in", b: "g" }],
  rg: [156, 244, -18, -2, true, "resistor", { a: "g", b: "0" }],
  j1: [272, 203, 28, -2, false, "jfet", { drain: "d", gate: "g", source: "0" }],
  cout: [334, 141, 24, -42, false, "capacitor", { a: "d", b: "ac" }],
  rsh: [385, 222, 19, -3, true, "resistor", { a: "ac", b: "0" }],
  rout: [439, 141, 0, -32, false, "resistor", { a: "ac", b: "out" }],
};
function matchesStage({ ports, parts }: CustomCircuit) {
  return (
    ports.input.node === "in" &&
    ports.output.node === "out" &&
    parts.length === 10 && new Set(parts.map(p => p.id)).size === 10 &&
    parts.every(
      (part) =>
        stage[part.id]?.[5] === part.kind && (part.kind !== "jfet" || part.model !== "jfet_p") &&
        pinList(part).every(({ pin, node }) => stage[part.id][6][pin] === node),
    )
  );
}

export function j113Layout(circuit: CustomCircuit): Layout | undefined {
  if (!matchesStage(circuit)) return;
  const wires: Wire[] = [];
  const run = (net: string, ...points: [number, number][]) => {
    wires.push({ net, points: points.map(([x, y]) => ({ x, y })) });
  };
  run("rail", [50, 59], [50, 33], [114, 33]);
  run("t2", [164, 33], [272, 33], [272, 58]);
  run("t2", [206, 33], [206, 72]);
  run("d", [272, 108], [272, 169]);
  run("d", [272, 141], [315, 141]);
  run("ac", [353, 141], [414, 141]);
  run("ac", [385, 141], [385, 197]);
  run("out", [464, 141], [494, 141]);
  run("in", [19, 203], [63, 203]);
  run("g", [113, 203], [228, 203]);
  run("g", [156, 203], [156, 219]);
  const grounds = [[156, 269, 278], [272, 237, 278], [385, 247, 278], [50, 101, 114], [206, 110, 124]];
  for (const [x, y, end] of grounds) run("0", [x, y], [x, end]);
  return {
    width: 510, height: 305, stages: [], wires,
    parts: circuit.parts.map(({ id }) => {
      const [x, y, tx, ty, vertical] = stage[id];
      return { id, x, y, rotate: vertical ? 90 : 0, label: { x: x + tx, y: y + ty },
        align: tx > 4 ? "start" : tx < -4 ? "end" : "middle" };
    }),
    dots: Object.entries({ t2: [206, 33], d: [272, 141], g: [156, 203], ac: [385, 141] })
      .map(([net, [x, y]]) => ({ net, x, y })),
    flags: [
      ...grounds.map(([x, , y]) => ({ net: "0", kind: "ground" as const, x, y })),
      { net: "in", kind: "port", x: 19, y: 188, text: "IN" },
      { net: "out", kind: "port", x: 500, y: 126, text: "OUT", align: "end" },
    ],
  };
}

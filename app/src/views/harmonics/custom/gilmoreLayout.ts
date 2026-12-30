import type { CustomCircuit, CustomPart } from "../../../api/generated";
import { anchor, type Layout, type Placement, type Wire } from "./schematicGeometry";

type Waypoint = [number, number] | string;

/** The bundled complementary headphone stage. Every endpoint must agree with
 * the source. Changing a value or reordering the file keeps the drawing. */
export function gilmoreLayout(circuit: CustomCircuit): Layout | undefined {
  if (circuit.parts.length !== 37 || circuit.ports.input.node !== "in" || circuit.ports.output.node !== "out") return;
  const byId = new Map(circuit.parts.map(p => [p.id, p]));
  if (byId.size !== circuit.parts.length) return;
  const layout: Layout = {
    width: 1512, height: 930,
    stages: [
      { title: "Input pairs", x: 8, y: 6, width: 400, height: 738 },
      { title: "Drivers & bias", x: 420, y: 6, width: 334, height: 738 },
      { title: "Output banks", x: 766, y: 6, width: 738, height: 738 },
      { title: "Feedback", x: 8, y: 756, width: 550, height: 166 },
      { title: "Supplies", x: 570, y: 816, width: 934, height: 106 },
    ],
    parts: [], wires: [], flags: [], dots: [],
  };
  const positions = new Map<string, Placement>();
  let matches = true;
  function place(id: string, kind: CustomPart["kind"], x: number, y: number, dx: number,
    opts: Partial<Pick<Placement, "flipX" | "flipY" | "rotate" | "labelWidth">> = {}, pChannel = false) {
    const part = byId.get(id);
    if (!part || part.kind !== kind || ("model" in part && part.model.endsWith("_p") !== pChannel)) {
      matches = false;
      return;
    }
    const pos: Placement = {
      id, x, y, label: { x: x + dx, y: y - (dx ? 3 : 34) },
      align: dx > 0 ? "start" : dx < 0 ? "end" : "middle", ...opts,
    };
    positions.set(id, pos);
    layout.parts.push(pos);
  }
  function wire(net: string, ...route: Waypoint[]) {
    if (!matches) return;
    const feedback = net === "fb" || route[0] === "rfb.a";
    const kind: Wire["kind"] = net === "pos" || net === "neg" ? "supply" : feedback ? "feedback" : "signal";
    const points = route.map(point => {
      if (typeof point !== "string") return { x: point[0], y: point[1] };
      const [id, pin] = point.split(".");
      const part = byId.get(id)!;
      if ((part.pins as Record<string, string>)[pin] !== net) matches = false;
      const { x, y } = anchor(part, pin, positions.get(id)!);
      return { x, y };
    });
    layout.wires.push({ net, points, kind });
  }
  function dot(net: string, x: number, y: number) {
    layout.dots.push({ net, x, y });
  }
  function rail(net: string, x: number, y: number) {
    layout.flags.push({ net, x, y, kind: "rail", text: net });
  }
  function ground(x: number, y: number) {
    layout.flags.push({ net: "0", x, y, kind: "ground" });
  }

  place("vbias", "voltage_source", 654, 390, 24, { labelWidth: 70 });
  // Mirror the two signal paths around OUT. The grounded supplies and
  // current sources retain their declared plus/minus and from/to order.
  for (const lower of [false, true]) {
    const y = (top: number) => lower ? 780 - top : top;
    const supply = lower ? "neg" : "pos";
    const drain = lower ? "dp" : "dn";
    const tail = lower ? "pt" : "nt";
    const bias = lower ? "bp" : "bn";
    const vertical = { rotate: lower ? 270 : 90 } as const;
    const drive = lower ? "q2" : "q1";
    const feed = lower ? "r6" : "r5";
    const shunt = lower ? "r8" : "r7";
    const current = lower ? "itop" : "ibottom";
    const tailX = lower ? 285 : 130;
    const supplyId = lower ? "vminus" : "vplus";
    const supplyX = lower ? 1170 : 905;
    place(supplyId, "voltage_source", supplyX, 870, 26);
    wire(supply, supplyId + ".plus", [supplyX, 842]);
    rail(supply, supplyX, 837);
    wire("0", supplyId + ".minus", [supplyX, 896]);
    ground(supplyX, 896);
    wire(supply, [88, y(64)], [1390, y(64)]);
    rail(supply, 60, y(64) + 4);

    place(drive, "bjt", 504, y(204), 30, { flipY: !lower }, !lower);
    place(feed, "resistor", 504, y(106), 18, vertical);
    wire(supply, [504, y(64)], feed + ".a");
    dot(supply, 504, y(64));
    wire(lower ? "en" : "ep", feed + ".b", drive + ".emitter");

    for (const right of [false, true]) {
      const index = (lower ? 3 : 1) + Number(right);
      const j = "j" + index;
      const r = "r" + index;
      const x = right ? 300 : 120;
      place(j, "jfet", x, y(204), right ? -30 : 30, { flipX: right, flipY: lower, labelWidth: 55 }, lower);
      place(r, "resistor", x, y(106), right ? -16 : 16, { ...vertical, labelWidth: 70 });
      wire(supply, [x, y(64)], r + ".a");
      dot(supply, x, y(64));
      wire(right ? drain + "r" : drain, r + ".b", j + ".drain");
      wire(tail, j + ".source", [x, y(260)]);
    }
    wire(drain, [120, y(150)], [446, y(150)], [446, y(204)], drive + ".base");
    dot(drain, 120, y(150));
    wire(tail, [120, y(260)], [300, y(260)]);
    place(current, "current_source", tailX, y(313), 24, { labelWidth: 65 });
    wire(tail, [tailX, y(260)], current + (lower ? ".to" : ".from"));
    dot(tail, tailX, y(260));
    const other = lower ? "pos" : "neg";
    wire(other, current + (lower ? ".from" : ".to"), [tailX, y(348)]);
    rail(other, tailX, y(348) + (lower ? -5 : 15));

    wire(bias, drive + ".collector", [504, y(265)], [780, y(265)], [780, y(113)], [1296, y(113)]);
    place(shunt, "resistor", 546, y(315), 17, vertical);
    wire(bias, [546, y(265)], shunt + ".a");
    dot(bias, 546, y(265));
    wire(bias, [654, y(265)], lower ? "vbias.minus" : "vbias.plus");
    dot(bias, 654, y(265));
    if (lower) {
      wire("0", shunt + ".b", [546, 423], [508, 423]);
      ground(508, 423);
    } else {
      wire("0", shunt + ".b", [546, 354]);
      ground(546, 354);
    }

    for (let i = 0; i < 4; i++) {
      const x = 890 + 150 * i;
      const branch = (lower ? 5 : 1) + i;
      const q = "q" + (branch + 2);
      const r = "re" + branch;
      place(q, "bjt", x, y(201), 30, { flipY: lower, labelWidth: 70 }, lower);
      place(r, "resistor", x, y(305), 17, vertical);
      wire(supply, [x, y(64)], q + ".collector");
      dot(supply, x, y(64));
      wire(bias, [x - 44, y(113)], q + ".base");
      if (i < 3) dot(bias, x - 44, y(113));
      wire("e" + branch, q + ".emitter", r + ".a");
      wire("out", r + ".b", [x, 390]);
      if (!lower) dot("out", x, 390);
    }
  }
  place("rfb", "resistor", 486, 798, 0, { rotate: 180 });
  place("rg", "resistor", 270, 850, 16, { rotate: 90 });
  wire("in", "j1.gate", [54, 204], [54, 576], "j3.gate");
  wire("in", [23, 390], [54, 390]);
  dot("in", 54, 390);
  layout.flags.push({ net: "in", x: 23, y: 379, kind: "port", text: "IN" });
  wire("fb", "j2.gate", [367, 204], [367, 798], "rfb.b");
  wire("fb", "j4.gate", [367, 576]);
  dot("fb", 367, 576);
  wire("fb", [367, 798], [270, 798], "rg.a");
  dot("fb", 367, 798);
  wire("0", "rg.b", [270, 892]);
  ground(270, 892);
  wire("out", [890, 390], [1485, 390]);
  wire("out", "rfb.a", [1460, 798], [1460, 390]);
  dot("out", 1460, 390);
  layout.flags.push({ net: "out", x: 1485, y: 379, kind: "port", text: "OUT" });
  return matches ? layout : undefined;
}

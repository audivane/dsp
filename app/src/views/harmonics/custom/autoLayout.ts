import type { CustomCircuit, CustomPart } from "../../../api/generated";
import { anchor, type Layout, type Placement, type Point, type Wire } from "./schematicGeometry";
import { device, nets, stages } from "./autoLayoutStages";

const grid = 12;
const pitch = 240, row = 192;
const point = (x: number, y: number) => ({ x, y });

/** Keep groups side-by-side and place common-drive output slices in two
 * rows, with each ballast on the emitter side of its own transistor. */
export function autoLayout(circuit: CustomCircuit): Layout {
  const { groups, rails, pairs } = stages(circuit);
  const layout: Layout = { width: 0, height: 0, stages: [], parts: [], flags: [], wires: [], dots: [] };
  const byId = new Map(circuit.parts.map(p => [p.id, p]));
  const returns = new Set(groups.find(group => group.title === "Feedback")?.parts.flatMap(nets));
  returns.delete(circuit.ports.output.node);
  const placed = new Set<CustomPart>();
  let left = 72, bottom = 0;
  const longest = Math.max(4, Math.ceil(Math.sqrt(circuit.parts.length * 1.25)));
  for (const { title, parts } of groups) {
    const stage = { title, x: left, y: 48, width: 0, height: 0 };
    const active = parts.filter(p => device(p));
    const slices = new Map<string, { part: CustomPart; leg: CustomPart }[]>();
    for (const part of active) {
      const d = device(part)!;
      if (!rails.has(d.load)) continue;
      const leg = parts.find(p => p.kind === "resistor" && nets(p).includes(d.tail) &&
        nets(p).includes(circuit.ports.output.node));
      if (!leg || d.tail === circuit.ports.output.node) continue;
      const key = JSON.stringify([part.kind, d.polarity, d.load, d.control]);
      const bank = slices.get(key) ?? [];
      bank.push({ part, leg });
      slices.set(key, bank);
    }
    const place = (p: CustomPart, col: number, r: number, vertical = false, flipY = false) => {
      if (placed.has(p)) return;
      placed.add(p);
      const x = left + 96 + col * pitch, y = 180 + r * row;
      const passive = "a" in p.pins || p.kind === "diode";
      const rotate = passive && vertical ? (flipY ? 270 : 90) : 0;
      const placement: Placement = { id: p.id, x, y, rotate, flipY,
        label: point(x + 17, y - 45), align: "start", labelWidth: 104 };
      layout.parts.push(placement);
      stage.width = Math.max(stage.width, (col + 1) * pitch);
      stage.height = Math.max(stage.height, 48 + (r + 1) * row);
    };
    let cursor = 0;
    for (const bank of slices.values()) {
      if (bank.length < 2) continue;
      const reverse = device(bank[0].part)!.polarity;
      bank.forEach(({ part, leg }, index) => {
        const r = cursor + Math.floor(index / 6) * 2;
        place(part, index % 6, r + Number(reverse), false, reverse);
        place(leg, index % 6, r + Number(!reverse), true, reverse);
      });
      cursor += Math.ceil(bank.length / 6) * 2;
    }
    // A load above, control in the middle and shunt below a gain device.
    const remaining = active.filter(p => !placed.has(p));
    remaining.forEach((part, i) => {
      const d = device(part)!;
      const r = cursor + Math.floor(i / 5) * 3;
      const series = (node: string) => remaining.length === 1 && parts.find(p => !device(p) && "a" in p.pins &&
        nets(p).includes(node) && !nets(p).some(n => rails.has(n)));
      const feed = series(d.control);
      const col = feed ? 1 : i % 5;
      if (feed) place(feed, 0, r + 1);
      const findLoad = (n: string) => !rails.has(n) && parts.find(p => !placed.has(p) && !device(p) &&
        nets(p).includes(n) && nets(p).some(node => rails.has(node)));
      const load = findLoad(d.load);
      if (load) place(load, col, r, true);
      place(part, col, r + 1);
      const mate = pairs.get(part);
      if (mate && placed.has(mate)) layout.parts.at(-1)!.flipX = true;
      const shunt = findLoad(d.tail);
      if (shunt) place(shunt, col, r + 2, true);
      const coupling = series(circuit.ports.output.node);
      if (coupling) place(coupling, col + 1, r + 1);
    });
    cursor += Math.ceil(remaining.length / 5) * 3;
    const rest = parts.filter(p => !placed.has(p));
    const cols = Math.max(1, Math.ceil(rest.length / longest), remaining.length > 0 ? Math.min(remaining.length, 5) : 1);
    rest.forEach((p, i) => place(p, i % cols, cursor + Math.floor(i / cols),
      nets(p).some(n => rails.has(n))));
    layout.stages.push(stage);
    left += stage.width + 24;
    bottom = Math.max(bottom, stage.y + stage.height);
  }
  layout.width = left + 72;
  layout.height = bottom + 60;
  route(layout, circuit, byId, rails, returns);
  return layout;
}

// Grid edges are exclusive. A second net may cross a straight run only at
// right angles. Bends, branches, flags, labels and all pin escapes are solid.
function route(layout: Layout, circuit: CustomCircuit, byId: Map<string, CustomPart>, rails: Set<string>, returns: Set<string>) {
  const style = (net: string): Wire["kind"] =>
    rails.has(net) ? "supply" : returns.has(net) ? "feedback" : "signal";
  const stride = layout.width / grid + 1;
  const count = stride * (layout.height / grid + 1);
  const cell = (x: number, y: number) => y / grid * stride + x / grid;
  const coords = (i: number) => point(i % stride * grid, Math.floor(i / stride) * grid);
  const solid = -1;
  const occupied = new Map<number, number>();
  const endpoints = new Map<string, number[]>();
  const block = (x: number, y: number, w: number, h: number) => {
    for (let j = y; j <= y + h; j += grid)
      for (let i = x; i <= x + w; i += grid) occupied.set(cell(i, j), solid);
  };
  const contact = (net: string, x: number, y: number) => {
    const key = cell(x, y);
    const points = endpoints.get(net) ?? [];
    points.push(key);
    endpoints.set(net, points);
    occupied.set(key, solid);
  };
  for (const stage of layout.stages) block(stage.x, stage.y, stage.width, 36);
  for (const place of layout.parts) {
    const part = byId.get(place.id)!;
    const { x, y } = place;
    block(x - 48, y - 48, 96, 96);
    block(x + 12, y - 60, 108, 36);
    for (const [pin, net] of Object.entries(part.pins).sort(([a], [b]) => a.localeCompare(b))) {
      const a = anchor(part, pin, place);
      const end = point(x + a.dx * 60, y + a.dy * 60);
      const points = [point(a.x, a.y)];
      if (a.dx && a.y !== y) points.push(point(x + a.dx * 48, a.y), point(x + a.dx * 48, y));
      points.push(end);
      layout.wires.push({ net, points, kind: style(net) });
      if (net === "0") {
        if (a.dy === -1) {
          points.push(point(end.x - 24, end.y));
          block(end.x - 24, end.y, 24, 0);
        }
        const g = points.at(-1)!;
        layout.flags.push({ ...g, net, kind: "ground" });
        block(g.x - 12, g.y, 24, 24);
      } else contact(net, end.x, end.y);
    }
  }
  for (const [name, { node }] of Object.entries(circuit.ports)) {
    const x = name === "input" ? 36 : layout.width - 36;
    const y = 180;
    layout.flags.push({ net: node, text: name === "input" ? "IN" : "OUT", kind: "port", x, y: y - 10 });
    block(x - 24, y - 24, 48, 12);
    contact(node, x, y);
  }

  const dirs = [1, -1, stride, -stride];
  let budget = Math.min(260000, 6000 + layout.parts.length * 3500);
  // Extend the nearest trunk directly or through one free elbow before
  // considering a grid search. Prefer a clear corridor over a crossing.
  function direct(start: number, tree: Set<number>) {
    let goal = start, best = Infinity;
    for (const n of tree) {
      const d = distance(n, start);
      if (d < best) { best = d; goal = n; }
    }
    for (const horizontal of [true, false]) {
      const path = [start];
      let n = start;
      while (n !== goal) {
        const dx = goal % stride - n % stride;
        const dy = Math.floor(goal / stride) - Math.floor(n / stride);
        n += dx && (horizontal || !dy) ? Math.sign(dx) : Math.sign(dy) * stride;
        path.push(n);
        if (tree.has(n)) return path.reverse();
        if (occupied.has(n)) break;
      }
    }
    return [];
  }
  function search(start: number, tree: Set<number>) {
    const simple = direct(start, tree);
    if (simple.length) return simple;
    const queue = [start];
    const parent = new Map([[start, start]]);
    for (let k = 0; k < queue.length && k < 6500 && budget > 0; k++, budget--) {
      const n = queue[k], prev = parent.get(n)!;
      const straight = n - prev;
      const cross = n !== start && occupied.has(n);
      for (let step = straight ? -1 : 0; step < dirs.length; step++) {
        const dir = step < 0 ? straight : dirs[step];
        if (cross && dir !== straight) continue;
        const next = n + dir;
        if (next < stride || next >= count - stride || next % stride === 0 || next % stride === stride - 1 ||
          parent.has(next)) continue;
        if (tree.has(next)) {
          const path = [next, n];
          while (path.at(-1) !== start) path.push(parent.get(path.at(-1)!)!);
          return path;
        }
        const obstacle = occupied.get(next);
        if (obstacle === solid || obstacle === Math.abs(dir)) continue;
        parent.set(next, n);
        queue.push(next);
      }
    }
    return [];
  }

  const distance = (a: number, b: number) =>
    Math.abs(a % stride - b % stride) + Math.abs(Math.floor(a / stride) - Math.floor(b / stride));
  const span = (points: number[]) => Math.max(...points.map(p => distance(p, points[0])));
  const groups = [...endpoints].sort((a, b) => span(a[1]) - span(b[1]));
  for (const [net, pins] of groups) {
    const degree = new Map<number, number>();
    const tree = new Set([pins[0]]);
    const kind = style(net);
    const flag = (key: number) => {
      const { x, y } = coords(key);
      layout.flags.push({ net, x, y: y - 4, kind: rails.has(net) ? "rail" : "net", text: net });
    };
    let marked = false;
    for (const pin of pins) degree.set(pin, 1);
    for (const pin of pins.slice(1)) {
      const path = search(pin, tree);
      if (!path.length) {
        if (!marked) flag(pins[0]);
        marked = true;
        flag(pin);
        continue;
      }
      const points: Point[] = [];
      path.forEach((n, i) => {
        const before = n - path[i - 1], after = path[i + 1] - n;
        const corner = !i || i === path.length - 1 || before !== after;
        if (corner) points.push(coords(n));
        if (!occupied.has(n) || tree.has(n) || n === pin) tree.add(n);
        const branch = (degree.get(n) ?? 0) + (i === 0 || i === path.length - 1 ? 1 : 2);
        degree.set(n, branch);
        occupied.set(n, corner || branch > 2 || occupied.has(n) ? solid : Math.abs(before));
      });
      layout.wires.push({ net, points, kind });
    }
    if (pins.length === 1) flag(pins[0]);
    for (const [key, d] of degree) if (d > 2) layout.dots.push({ ...coords(key), net });
  }
}

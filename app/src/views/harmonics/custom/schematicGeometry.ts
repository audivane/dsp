import type { CustomPart } from "../../../api/generated";

export type Point = { x: number; y: number };
export type Anchor = Point & { dx: number; dy: number };
export type Placement = Point & {
  id: string; rotate?: 0 | 90 | 180 | 270; flipX?: boolean; flipY?: boolean;
  // Absolute label baseline. Second line is 16 units lower.
  label: Point; align?: "start" | "middle" | "end"; labelWidth?: number; hideValue?: boolean;
};
export type Stage = Point & { title: string; width: number; height: number };
export type Wire = { net: string; points: Point[]; kind?: "signal" | "supply" | "feedback" };
export type Flag = Point & { net: string; text?: string; kind?: "ground" | "rail" | "port" | "net"; align?: "start" | "middle" | "end" };
export type Layout = {
  width: number; height: number; stages: Stage[]; parts: Placement[];
  wires: Wire[]; dots: (Point & { net: string })[]; flags: Flag[];
};

// Contact coordinates correspond to the symbol paths before mirroring and rotation.
export function anchor(part: CustomPart, pin: string, place: Placement): Anchor {
  const end = part.kind === "capacitor" ? 19 : 25;
  let x = 0, y = 0, dx = 0, dy = 0;
  switch (pin) {
    case "a": case "anode": x = -end; dx = -1; break;
    case "b": x = end; dx = 1; break;
    case "plus": case "from": y = -21; dy = -1; break;
    case "minus": case "to": y = 21; dy = 1; break;
    case "grid": case "gate": case "base": case "wiper": x = -44; dx = -1; break;
    case "out": case "screen": x = 36; y = -8; dx = 1; break;
    case "cathode":
      if (part.kind === "diode") { x = 25; dx = 1; }
      else { y = 34; dy = 1; }
      break;
    case "source": case "emitter": case "bottom": y = 34; dy = 1; break;
    case "plate":
      dy = part.kind === "output_transformer" ? 1 : -1;
      y = 34 * dy;
      break;
    case "rail":
      if ("plate_right" in part.pins) { x = -44; dx = -1; }
      else { y = -34; dy = -1; }
      break;
    case "plate_right": case "drain": case "collector": case "top": y = -34; dy = -1; break;
    default: throw new Error("Unknown schematic pin " + pin);
  }
  if (place.flipX) { x = -x; dx = -dx; }
  if (place.flipY) { y = -y; dy = -dy; }
  for (let r = 0; r < (place.rotate ?? 0); r += 90) {
    [x, y, dx, dy] = [-y, x, -dy, dx];
  }
  return { x: place.x + x, y: place.y + y, dx: dx || 0, dy: dy || 0 };
}

// Break only the vertical stroke at crossings between unrelated nets. Every
// electrical branch is rendered separately as a junction dot. Geometry stays
// continuous for hit testing and connectivity checks.
export function wirePaths(wires: Wire[]): string[] {
  const rows = new Map<number, { lo: number; hi: number; net: string }[]>();
  for (const { net, points } of wires) {
    for (let i = 1; i < points.length; i++) {
      const a = points[i - 1], b = points[i];
      if (a.y !== b.y) continue;
      const row = rows.get(a.y) ?? [];
      row.push({ lo: Math.min(a.x, b.x), hi: Math.max(a.x, b.x), net });
      rows.set(a.y, row);
    }
  }
  const ys = [...rows.keys()].sort((a, b) => a - b);
  return wires.map(({ net, points }) => {
    if (!points.length) return "";
    let d = `M${points[0].x} ${points[0].y}`;
    for (let i = 1; i < points.length; i++) {
      const a = points[i - 1], b = points[i];
      if (a.x !== b.x) {
        d += `L${b.x} ${b.y}`;
        continue;
      }
      const lo = Math.min(a.y, b.y), hi = Math.max(a.y, b.y);
      let left = 0, right = ys.length;
      while (left < right) {
        const mid = (left + right) >>> 1;
        if (ys[mid] <= lo) left = mid + 1;
        else right = mid;
      }
      const cuts: number[] = [];
      for (let j = left; j < ys.length && ys[j] < hi; j++) {
        if (rows.get(ys[j])!.some(h => h.net !== net && h.lo < a.x && h.hi > a.x)) cuts.push(ys[j]);
      }
      const sign = Math.sign(b.y - a.y);
      if (sign < 0) cuts.reverse();
      for (const [j, y] of cuts.entries()) {
        const gap = Math.min(6, Math.abs(y - (cuts[j - 1] ?? a.y)) / 2, Math.abs(y - (cuts[j + 1] ?? b.y)) / 2);
        d += `V${y - sign * gap}M${a.x} ${y + sign * gap}`;
      }
      d += `V${b.y}`;
    }
    return d;
  });
}

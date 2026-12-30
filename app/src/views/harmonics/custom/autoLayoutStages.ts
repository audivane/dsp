import type { CustomCircuit, CustomPart } from "../../../api/generated";

type Device = { control: string; tail: string; load: string; polarity: boolean };

export function device(p: CustomPart): Device | undefined {
  switch (p.kind) {
    case "jfet":
    case "mosfet":
      return { control: p.pins.gate, tail: p.pins.source, load: p.pins.drain, polarity: p.model.endsWith("_p") };
    case "bjt":
      return { control: p.pins.base, tail: p.pins.emitter, load: p.pins.collector, polarity: p.model.endsWith("_p") };
    case "triode":
    case "pentode":
      return { control: p.pins.grid, tail: p.pins.cathode, load: p.pins.plate, polarity: false };
    case "output_transformer":
      return { control: p.pins.plate, tail: p.pins.out, load: p.pins.rail, polarity: false };
  }
}

export type Group = { title: string; parts: CustomPart[] };
export const nets = (part: CustomPart): string[] => Object.values(part.pins).sort();

/** Follow control pins first. The other control of a differential pair is
 * a possible return, never a shortcut through the output network. */
export function stages({ parts, ports }: CustomCircuit) {
  const input = ports.input.node, output = ports.output.node;
  const rails = new Set(["0"]);
  const supplies = new Set<CustomPart>();
  const devices = new Map<CustomPart, Device>();
  const connected = new Map<string, CustomPart[]>();
  for (const p of parts) {
    const pins = nets(p);
    if (p.kind === "voltage_source" && pins.includes("0")) {
      supplies.add(p);
      for (const node of pins) rails.add(node);
    }
    const d = device(p);
    if (d) devices.set(p, d);
    for (const node of new Set(pins)) {
      const list = connected.get(node) ?? [];
      list.push(p);
      connected.set(node, list);
    }
  }
  const at = (n: string) => connected.get(n) ?? [];
  const pairs = new Map<CustomPart, CustomPart>();
  for (const [p, d] of devices) {
    if (rails.has(d.tail)) continue;
    const tail = at(d.tail);
    if (!tail.some(t => (t.kind === "resistor" || t.kind === "current_source") && nets(t).some(n => rails.has(n)))) continue;
    const pair = tail.filter(t => {
      const b = devices.get(t);
      return t.kind === p.kind && b?.tail === d.tail && b.polarity === d.polarity;
    });
    if (pair.length === 2 && devices.get(pair[0])!.control !== devices.get(pair[1])!.control)
      pairs.set(p, pair.find(t => t !== p)!);
  }

  const ranks = new Map<CustomPart, number>();
  const nodes = new Map<string, number>();
  const controls = new Set<string>();
  const returns = new Set<string>();
  const feedback = new Set<CustomPart>();
  const frontier = new Set([input]);
  const series = (p: CustomPart) => !devices.has(p) && !supplies.has(p) &&
    p.kind !== "current_source" && p.kind !== "voltage_source" && !nets(p).some(n => rails.has(n));
  for (let rank = 0; frontier.size; rank++) {
    const wave = new Set(frontier);
    frontier.clear();
    // Walk passive chains without crossing the output jack or a previous stage.
    for (const n of wave) {
      if (nodes.has(n) || rails.has(n)) continue;
      nodes.set(n, rank);
      if (n === output) continue;
      for (const p of at(n)) if (series(p)) {
        for (const other of nets(p)) if (other !== output && !nodes.has(other)) wave.add(other);
      }
    }
    for (const [p, d] of devices) {
      if (ranks.has(p) || (nodes.get(d.control) !== rank &&
        !(nodes.get(d.tail) === rank && !nodes.has(d.control)))) continue;
      for (const member of [p, pairs.get(p)]) {
        if (!member) continue;
        const m = devices.get(member)!;
        ranks.set(member, rank);
        controls.add(m.control);
        if (member !== p && !nodes.has(m.control)) returns.add(m.control);
        for (const n of [m.load, m.tail]) {
          if (!rails.has(n) && !nodes.has(n)) frontier.add(n);
        }
      }
    }
  }
  // Trace series feedback from the output to an early control. Intermediate
  // nodes must be private to the chain, so emitter ballasts stay local.
  for (const start of at(output)) {
    const chain = new Set<CustomPart>();
    let node = output, p = start;
    while (p && series(p) && !chain.has(p) && nets(p).length === 2) {
      chain.add(p);
      node = nets(p).find(n => n !== node) ?? node;
      if (controls.has(node)) {
        for (const part of chain) feedback.add(part);
        break;
      }
      const next = at(node);
      if (next.length !== 2) break;
      p = next.find(t => t !== p)!;
    }
  }
  for (const node of returns) {
    if (at(node).some(p => feedback.has(p))) {
      for (const p of at(node)) if (p.kind === "resistor" && nets(p).includes("0")) feedback.add(p);
    }
  }
  // Attach a local load to its driving device. A series input resistor
  // belongs with the control it feeds. No distances depend on part values.
  const last = Math.max(0, ...ranks.values());
  for (const p of parts) {
    if (ranks.has(p) || supplies.has(p) || feedback.has(p)) continue;
    const pins = nets(p).filter(n => !rails.has(n));
    const near = pins.flatMap(n => at(n).filter(t => ranks.has(t) && devices.has(t)));
    const target = series(p) ? near.find(t => pins.includes(devices.get(t)!.control)) ?? near[0]
      : near.find(t => pins.includes(devices.get(t)!.load)) ?? near[0];
    if (target) ranks.set(p, ranks.get(target)!);
    else {
      const rank = pins.map(n => nodes.get(n)).find(r => r !== undefined);
      if (rank !== undefined) ranks.set(p, Math.min(rank, last));
      else if (!pins.length) supplies.add(p);
    }
  }
  const groups: Group[] = [];
  const add = (title: string, list: CustomPart[]) => { if (list.length) groups.push({ title, parts: list }); };
  for (let r = 0; r <= last; r++) {
    const list = parts.filter(p => ranks.get(p) === r);
    const title = list.some(p => pairs.has(p)) ? "Differential input"
      : list.some(p => p.kind === "voltage_source") ? "Drivers & bias"
      : last === 0 ? "Signal path" : r === 0 ? "Input stage" : r === last ? "Output stage" : "Stage " + (r + 1);
    add(title, list);
  }
  add("Feedback", [...feedback]);
  add("Supplies", [...supplies]);
  add("Auxiliary", parts.filter(p => !ranks.has(p) && !supplies.has(p) && !feedback.has(p)));
  return { groups, rails, pairs };
}

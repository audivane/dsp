import { expect, it } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { circuitTopology, type CircuitAssembly, type CircuitFamily } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { StockCircuitDiagram } from "./StockCircuitDiagram";
import { stockToSchematic } from "./stockToSchematic";

const cases: [CircuitFamily, CircuitAssembly["parts"]][] = [
  ["line_stage", {}], ["line_stage", { follower: {} }], ["line_stage", { bypass: {} }],
  ["line_stage", { follower: {}, bypass: {} }],
  ["mosfet_follower", { coupling: { output_coupling: "servo" } }],
  ["mosfet_follower", { coupling: { output_coupling: "capacitor" } }],
  ["se_triode", {}], ["se_triode", { driver_cathode: {}, driver_load: { kind: "resistor" } }],
  ["pp_triode", {}], ["pp_triode", { phase_splitter: { phase_splitter: "cathodyne" } }], ["pp_pentode", {}], ["ss_feedback", {}],
  ["ss_feedback", { differential: { front_end: "vintage" } }],
];

it.each(cases)("expands every active %s part into a real electrical schematic", (family, values) => {
  const topology = circuitTopology(family, values);
  const parts = topology.parts.map(({ id, label }) => ({ id, label, summary: "", fields: [] }));
  const assembly = {
    family, parts: Object.fromEntries(parts.map(({ id }) => [id, values[id] ?? {}])), wires: [...topology.wires],
  };
  const { circuit, ownerOf } = stockToSchematic(assembly);
  if (family === "ss_feedback") {
    const vintage = values.differential?.front_end === "vintage";
    expect(circuit.parts.filter(p => p.kind === "bjt")).toHaveLength(vintage ? 8 : 11);
    expect(circuit.parts.find(p => p.id === "Q3")?.pins).toMatchObject({ base: vintage ? "c1" : "buf" });
    expect(circuit.parts.find(p => p.id === "Q2")?.pins).toMatchObject({ collector: vintage ? "vn" : "c2" });
  }
  const activeIds = new Set(parts.map(p => p.id));
  const coveredOwners = new Set(ownerOf.values());
  expect(coveredOwners).toEqual(activeIds);
  expect(circuit.parts.length).toBeGreaterThanOrEqual(parts.length);

  const selected = parts[0].id;
  const expectedSelected = circuit.parts.filter(p => ownerOf.get(p.id) === selected).length;
  const html = renderToStaticMarkup(createElement(StockCircuitDiagram, { assembly, parts, selected, select: () => {} }));
  expect(html.match(/data-part="/g)).toHaveLength(circuit.parts.length);
  expect(html.match(/aria-pressed="true"/g)).toHaveLength(expectedSelected);
  expect(html).not.toMatch(/undefined|NaN/);
});

it("drives the output pair from opposite ends of one matched split-load triode", () => {
  const { circuit, ownerOf } = stockToSchematic({
    family: "pp_triode", parts: { phase_splitter: { phase_splitter: "cathodyne" }, power_left: { bias_v: -68 } }, wires: [],
  });
  const part = (id: string) => circuit.parts.find(p => p.id === id);
  expect(circuit.parts.filter(p => p.kind === "triode").map(p => ownerOf.get(p.id)))
    .toEqual(["driver", "phase_splitter", "power_left", "power_right"]);
  expect(part("VinRail")).toMatchObject({ volts: 200, pins: { plus: "bin" } });
  expect(part("Rp1")).toMatchObject({ ohm: 150000, pins: { a: "bin", b: "p1" } });
  expect(part("Rs2")).toMatchObject({ pins: { a: "p1", b: "ga" } });
  expect(part("T2")).toMatchObject({ pins: { plate: "pa", grid: "ga", cathode: "ka" } });
  expect(part("Rpa")).toMatchObject({ ohm: 22000, pins: { a: "b", b: "pa" } });
  expect(part("Rka")).toMatchObject({ ohm: 22000, pins: { a: "ka", b: "0" } });
  expect(part("X1")).toMatchObject({ pins: { plate: "pl", plate_right: "pr", rail: "b", out: "out" } });
  expect(part("Vbias")).toMatchObject({ volts: -68, pins: { plus: "bias" } });
  for (const [side, source, grid, tube] of [["1", "pa", "gl", "T3"], ["2", "ka", "gr", "T4"]]) {
    const rc = "rc" + side;
    expect(part("C" + side)).toMatchObject({ farad: 0.33e-6, pins: { a: source, b: rc } });
    expect(part("Rg" + side)).toMatchObject({ ohm: 100000, pins: { a: rc, b: "bias" } });
    expect(part("Rstop" + side)).toMatchObject({ ohm: 1000, pins: { a: rc, b: grid } });
    expect(part(tube)).toMatchObject({ model: "low_mu_power", pins: { grid } });
  }
});

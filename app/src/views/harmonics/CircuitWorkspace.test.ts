import { createElement } from "react";
import { describe, expect, it } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { CircuitWorkspace, matchingParts, type WorkspacePart } from "./CircuitWorkspace";

const parts: WorkspacePart[] = [
  { id: "q10", label: "Output transistor", summary: "Power NPN", fields: [] },
  { id: "q1", label: "Input transistor", summary: "Small signal", fields: [
    { id: "beta", label: "Current gain", control: "Current gain" },
  ] },
];

describe("finding circuit parts", () => {
  it("prefers an exact ID to partial matches while preserving circuit order", () => {
    expect(matchingParts(parts, " Q1 ")).toEqual([parts[1], parts[0]]);
    expect(matchingParts(parts, "transistor")).toEqual(parts);
    expect(matchingParts(parts, "")).toEqual(parts);
    expect(parts[0].id).toBe("q10");
  });

  it("includes part labels, summaries and parameter labels", () => {
    expect(matchingParts(parts, "input")).toEqual([parts[1]]);
    expect(matchingParts(parts, "npn")).toEqual([parts[0]]);
    expect(matchingParts(parts, "GAIN")).toEqual([parts[1]]);
    expect(matchingParts(parts, "missing")).toEqual([]);
  });

  it("keeps the drawing and one inspector with an optional netlist", () => {
    const draw = (initial: string, custom = false) => renderToStaticMarkup(
      createElement(CircuitWorkspace, {
        parts, initial, identity: "test", title: "Circuit components",
        diagram: selected => "Drawing " + selected,
        deck: custom ? createElement("pre", null, "Deck") : undefined,
      }),
    );
    const custom = draw("q1", true);
    expect(custom).toContain("Drawing q1");
    expect(custom).toContain("Current gain");
    expect(custom).toContain(">Netlist</button>");
    expect(custom).not.toMatch(/Tuning desk|>Pin<|>Nodes<|>Parts<|>Circuit components</);
    const stock = draw("removed");
    expect(stock).toContain("Drawing q10");
    expect(stock).not.toMatch(/Current gain|Netlist/);
  });
});

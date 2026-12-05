import { describe, expect, it } from "vitest";
import { fitterLoadName } from "../lib/outputStage";
import { fitLoadLabel, staleOrigin } from "./HarmonicsApproximation";

describe("stale fit wording", () => {
  it("names the fitted load when the load changed", () => {
    const now = fitterLoadName({ kind: "resistor", ohm: 32 });
    expect(now).toBe("Flat 32 Ω");
    expect(staleOrigin("Ported two-way bookshelf, 8 Ω", now)).toBe("Fitted into Ported two-way bookshelf, 8 Ω, not this load");
    expect(staleOrigin("Flat 10000 Ω", "Flat 32 Ω")).toBe("Fitted into Flat (resistor), 10 kΩ, not this load");
  });

  it("points at other edits when the load is the same", () => {
    expect(staleOrigin("Flat 32 Ω", "Flat 32 Ω")).toBe("Fitted from earlier settings of this circuit or its wiring");
  });

  it("stays general when the load cannot be compared", () => {
    expect(staleOrigin(undefined, "Flat 32 Ω")).toBe("Fitted from an earlier version of this circuit or its load");
    expect(staleOrigin("Flat 32 Ω", undefined)).toBe("Fitted from an earlier version of this circuit or its load");
    expect(fitLoadLabel("Flat 32 Ω")).toBe("Flat (resistor), 32 Ω");
  });
});

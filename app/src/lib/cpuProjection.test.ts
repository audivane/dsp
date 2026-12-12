import { describe, expect, it } from "vitest";
import { cpuProjectionWarning } from "./cpuProjection";

describe("CPU projection warning", () => {
  it("stays quiet about projected load without a pinned overload", () => {
    expect(cpuProjectionWarning({
      state: "playing",
      output_rate: 192_000,
      cpu_projection: { load: 1.13, dominant_stage: "harmonics", pinned_solver_overload: false },
    })).toBeNull();
  });

  it("reports measured overload for a pin even while the estimate is pending", () => {
    expect(cpuProjectionWarning({
      state: "playing",
      output_rate: 768_000,
      cpu_projection: { dominant_stage: "harmonics", pinned_solver_overload: true },
    })).toContain("The pin stays in effect.");
  });
});

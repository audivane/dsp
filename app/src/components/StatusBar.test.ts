import { expect, it } from "vitest";
import type { Status } from "../api/types";
import { latencyTip } from "./StatusBar";

it("keeps the stem worker delay out of the device queue estimate", () => {
  const status = {
    active_sink: "dsp", dsp_enabled: true, graph_rate: 48000, quantum: 1024,
    latency_ms: 130, filter_latency_ms: 32, stems: { latency_ms: 30 }, outputs: { alignment_ms: 4 },
  } as Status;
  expect(latencyTip(status)).toContain("Output queue ≈ 64 ms");
  expect(latencyTip(status)).toContain("Stems ≈ 30 ms");
  expect(latencyTip(status)).toContain("21.3 ms");
  expect(latencyTip({ ...status, active_sink: "direct" })).not.toContain("Stems");
});

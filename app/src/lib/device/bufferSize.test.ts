import { expect, it } from "vitest";
import type { EngineConfig, Status } from "../../api/types";
import { blockEstimateLabel, processingBlockTiming, quantumChoices } from "./bufferSize";

const cfg = {
  rate: { default_rate: 48000 }, quantum: 128, alsa_periods: 3, chain: { upsampler: {} },
} as EngineConfig;
const playing = {
  state: "playing", graph_rate: 48000, output_rate: 48000, ratio: 1,
  dsp_enabled: true, active_sink: "dsp", latency_ms: 14, filter_latency_ms: 0,
  alsa_buffer: { period_frames: 128, buffer_frames: 384 },
} as Status;

it("shows just queue time without live data and scales at each rate", () => {
  expect(blockEstimateLabel(cfg, null, 256, 3)).toBe("≈ 11 ms queue");
  const idle = { ...playing, state: "idle" as const, effective_default_rate: 44100 };
  expect(blockEstimateLabel(cfg, idle, 256, 2)).toBe("≈ 5.8 ms queue");
  const high = { ...playing, state: "ready" as const, graph_rate: 96000 };
  expect(processingBlockTiming(cfg, high).duration(256)).toBe("5.3 ms");
  expect(blockEstimateLabel(cfg, high, 256, 2)).toBe("≈ 5.3 ms queue");
  expect(quantumChoices(64)).toContain(64);
});

it("keeps the observed offset and accounts for ALSA rounding at the DAC rate", () => {
  expect(blockEstimateLabel(cfg, playing, 128, 3)).toBe("≈ 14 ms total");
  expect(blockEstimateLabel(cfg, playing, 1024, 3)).toBe("≈ 51 ms total");
  const rounded = { ...playing, output_rate: 96000, ratio: 2, alsa_buffer: { period_frames: 256, buffer_frames: 512 } };
  expect(blockEstimateLabel(cfg, rounded, 256, 2)).toBe("≈ 17 ms total");
});

it("scales the stems deadline once and leaves model delay intact", () => {
  const status = { ...playing, latency_ms: 30, stems: { latency_ms: 16, deadline_ms: 128 / 48 } } as Status;
  expect(blockEstimateLabel(cfg, status, 1024, 3)).toBe("≈ 86 ms total");
  expect(blockEstimateLabel(cfg, { ...status, active_sink: "direct" }, 1024, 3)).toBe("≈ 67 ms total");
});

it("changes both AAC worker delay and the integer FIR block when switching sizes", () => {
  const engine = { ...cfg, quantum: 1024, chain: { codec: { enabled: true, kind: "aac", kbps: 192 }, upsampler: { design: { kind: "lanczos" } } } } as EngineConfig;
  const status = { ...playing, latency_ms: 180, filter_latency_ms: 137, ratio: 4, output_rate: 192000, alsa_buffer: { period_frames: 4096, buffer_frames: 12288 } };
  expect(blockEstimateLabel(engine, status, 256, 2)).toBe("≈ 105 ms total");
});

import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, expect, it, vi } from "vitest";
import { outputMethods } from "../../store/slices/output";
import { DeviceAdvanced } from "./DeviceAdvanced";

const initial = () => ({
  config: { rate: { default_rate: 48000 }, custom_circuit_expert: false, quantum: 256, alsa_periods: undefined as number | undefined },
  status: null as { windows_endpoints: object } | null,
  transport: "web",
});
const state = initial();
vi.mock("../../store/store", () => ({
  store: () => ({ transport: { kind: "web" } }),
  useApp: (select: (s: typeof state) => unknown) => select(state),
}));

afterEach(() => {
  vi.unstubAllGlobals();
  Object.assign(state, initial());
});

function panel() {
  vi.stubGlobal("localStorage", { getItem: () => "1" });
  return renderToStaticMarkup(createElement(DeviceAdvanced, { extraOutputs: false, ref: null }));
}

it("exposes the machine Expert switch without opening a circuit or configuring extra outputs", () => {
  expect(panel()).toContain("Allow Expert circuits on this machine");
  expect(panel()).not.toContain('checked=""');
  state.config.custom_circuit_expert = true;
  expect(panel()).toContain('checked=""');
});

it("shows the main queue and estimates only on an ALSA engine with queue support", () => {
  expect(panel()).not.toMatch(/Main queue|≈/);
  state.config.alsa_periods = 2;
  const html = panel();
  expect(html).toContain("Processing block");
  expect(html).toContain("5.3 ms · ≈ 5.3 ms queue");
  expect(html).toContain("Standard (3 periods)");
  expect(html).toContain("Low latency (2 periods)");
  state.transport = "engine";
  expect(panel()).not.toMatch(/Main queue|≈/);
  state.transport = "web";
  state.status = { windows_endpoints: {} };
  expect(panel()).not.toMatch(/Main queue|≈/);
});

it("writes both edits once and preserves fresh fields on a queue-only edit", async () => {
  const call = vi.fn();
  const output = {
    ...outputMethods,
    state,
    mutate: (fn: () => Promise<void>) => fn(),
    freshConfig: async () => ({ quantum: 512, alsa_periods: 3, dsp_enabled: true }),
    call,
  };
  await output.setProcessingTiming(256, 2, vi.fn());
  expect(call).toHaveBeenCalledExactlyOnceWith("set_config", { quantum: 256, alsa_periods: 2, dsp_enabled: true });
  call.mockClear();
  await output.setProcessingTiming(undefined, 2, vi.fn());
  expect(call).toHaveBeenCalledExactlyOnceWith("set_config", { quantum: 512, alsa_periods: 2, dsp_enabled: true });
});

import { expect, it } from "vitest";
import { MockDaemon } from "./daemon";
import { DEFAULT_CUSTOM_FIELDS, legacyToDesign } from "./upsamplerAdapter";
import { catalogueDesign } from "./mockCatalogue";
import { nyquistStopBlockReason } from "../../lib/upsampling/upsamplerLimits";
import type { ChainConfig, ConvolutionConfig, FilterDesign, UpsamplerConfig } from "../types";

const call = (d: MockDaemon, method: string, params?: unknown) => d.handle({ method, params } as Parameters<MockDaemon["handle"]>[0]);
const sinc = (u: UpsamplerConfig) => u.design as Extract<FilterDesign, { kind: "windowed_sinc" }>;

it("opens on a 4x Custom Kaiser that stops at the Nyquist", () => {
  const d = new MockDaemon();
  const u = d.config.chain.upsampler;
  expect(u.target).toEqual({ ratio: 4 });
  expect(u.preset).toBeNull();
  const k = sinc(u);
  expect(k.kind).toBe("windowed_sinc");
  expect(k.cutoff).toEqual({ mode: "nyquist_stop" });
  expect(k.window).toEqual({ type: "kaiser", beta: DEFAULT_CUSTOM_FIELDS.kaiser_beta, sampling: "symmetric" });
  expect(k.length).toEqual({ rule: "fixed", taps: DEFAULT_CUSTOM_FIELDS.taps });
  expect(k.phase).toEqual({ type: "linear" });
  expect(k.numerics.path).toBe("standard");
  // A design the daemon accepts as is.
  const check = call(d, "check_design", { design: k }) as { errors: unknown[] };
  expect(check.errors).toEqual([]);
  // The editor offers Stop at Nyquist for these settings on the demo's rates.
  const f = { ...DEFAULT_CUSTOM_FIELDS, target: u.target };
  expect(nyquistStopBlockReason(f, d.config.rate.allowed_rates)).toBeNull();
});

it("lists the crossfeed impulse response off and the room correction on, and toggles it", () => {
  const d = new MockDaemon();
  const conv = d.config.chain.convolution as ConvolutionConfig[];
  expect(conv.map((c) => [c.ir_path.split("/").pop(), c.enabled])).toEqual([
    ["Living room correction.wav", true],
    ["HD650 crossfeed.wav", false],
  ]);
  call(d, "set_convolution", conv.map((c) => ({ ...c, enabled: true })));
  expect((d.config.chain.convolution as ConvolutionConfig[]).every((c) => c.enabled)).toBe(true);
});

it("keeps the stock preset in step with the opening chain", () => {
  const d = new MockDaemon();
  const preset = call(d, "get_preset", { name: "HD650 AutoEQ" }) as { chain: ChainConfig };
  expect(preset.chain.upsampler).toEqual(d.config.chain.upsampler);
  expect(preset.chain.convolution).toEqual(d.config.chain.convolution);
});

it("leaves preset expansion and APO imports on their own defaults", () => {
  const d = new MockDaemon();
  // A catalogue preset still expands to its own design.
  call(d, "set_upsampler", { target: { ratio: 4 }, preset: "recommended", design: null });
  expect(d.config.chain.upsampler.preset).toBe("recommended");
  expect(call(d, "resolve_design", { preset: "recommended" })).toEqual(catalogueDesign("recommended"));
  // An imported EQ carries `ChainConfig::default()`: no upsampling, a fraction cutoff.
  call(d, "import_apo", { name: "Imported", text: "Preamp: -3 dB\nFilter 1: ON PK Fc 1000 Hz Gain -2 dB Q 1\n" });
  const imported = call(d, "get_preset", { name: "Imported", part: "eq" }) as { chain: ChainConfig };
  expect(imported.chain.upsampler).toEqual({ target: "off", preset: null, design: legacyToDesign(DEFAULT_CUSTOM_FIELDS) });
  expect(sinc(imported.chain.upsampler).cutoff).toEqual({ mode: "fraction", value: 1 });
  expect(imported.chain.convolution).toEqual([]);
});

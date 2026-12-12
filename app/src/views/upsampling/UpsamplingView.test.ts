import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { MockTransport } from "../../api/mock/mock";
import { AppStore, type AppState } from "../../store/store";
import { useUpsamplingResponse } from "./upsamplingResponse";
import { UpsamplingView } from "./UpsamplingView";

const fixture = vi.hoisted(() => ({ store: null as AppStore | null }));
vi.mock("../../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../store/store")>()),
  store: () => fixture.store,
  useApp: (select: (s: AppState) => unknown) => select(fixture.store!.getState()),
}));
vi.mock("./upsamplingResponse", () => ({ useUpsamplingResponse: vi.fn(), useResponseWindow: () => null }));
vi.mock("../plot/ZoomPlot", () => ({ ZoomPlot: () => null }));

it("requests and displays the saved design during a live overload fallback", async () => {
  const transport = new MockTransport();
  const app = fixture.store = new AppStore(transport);
  const config = transport.daemon.config;
  const saved = { target: { ratio: 4 }, preset: "recommended", design: null };
  config.chain.upsampler = saved;
  app.applyConfig(config);
  app.set({
    status: {
      ...transport.daemon.status(),
      state: "playing",
      graph_rate: 48000,
      effective_rates: [48000],
      output_rate: 96000,
      rate_ratio: { up: 2, down: 1 },
      overload: { stage: "upsampler", source_rate: 48000, output_rate: 96000, load: 1.2, action: "light_upsampler", message: "Playing a lighter filter.", episode: 1, applied: true },
    },
  });
  const response = await transport.upsamplerResponse(saved, 48000);
  vi.mocked(useUpsamplingResponse).mockReturnValue({
    response,
    responseKey: "saved",
    current: true,
    loading: false,
    err: null,
    retry: vi.fn(),
    fetchWindow: vi.fn(),
  });

  const html = renderToStaticMarkup(createElement(UpsamplingView));
  expect(vi.mocked(useUpsamplingResponse)).toHaveBeenCalledWith(saved, expect.any(String), 48000, expect.any(Function));
  expect(html).toContain(">Saved setting</span>");
  expect(html).toContain("192 kHz");
  expect(html).toContain("Playing a lighter filter.");
});

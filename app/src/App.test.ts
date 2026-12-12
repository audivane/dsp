import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { App } from "./App";
import { StatusBar } from "./components/StatusBar";
import { MockTransport } from "./api/mock/mock";
import type { HarmonicsConfig } from "./api/types";
import { AppStore, type AppState } from "./store/store";

const fixture = vi.hoisted(() => ({ store: null as AppStore | null }));
vi.mock("./store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./store/store")>()),
  store: () => fixture.store,
  useApp: (select: (s: AppState) => unknown) => select(fixture.store!.getState()),
}));
vi.mock("./components/TopBar", () => ({ TopBar: () => null, DevicePicker: () => null }));

it("shows upgrade instructions when a legacy Harmonics config arrives before status", () => {
  const transport = new MockTransport();
  const app = fixture.store = new AppStore(transport);
  app.set({ conn: "up", appImage: { systemPackage: true, installed: null } });
  const config = transport.daemon.config;
  config.chain.harmonics = { enabled: true, layers: [] } as unknown as HarmonicsConfig;
  app.applyConfig(config);

  const html = renderToStaticMarkup(createElement(App));
  expect(html).toContain("Update the Audivane DSP engine");
  expect(html).toContain("avdsp upgrade");
});

it("shows the PipeWire outage and returns to the current device state on reconnect", () => {
  const transport = new MockTransport();
  const app = fixture.store = new AppStore(transport);
  const status = transport.daemon.status();
  app.set({ status: { ...status, state: "ready", pipewire_reconnecting: true } });
  const during = renderToStaticMarkup(createElement(StatusBar));
  expect(during).toContain("Waiting for PipeWire");
  expect(during).not.toContain("Engine error");

  app.set({ status: { ...status, state: "idle", pipewire_reconnecting: false } });
  expect(renderToStaticMarkup(createElement(StatusBar))).toContain("Device released");
});

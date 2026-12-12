import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, expect, it, vi } from "vitest";
import { MockDaemon } from "../api/mock/mock";
import type { AppState, VolumeDraft } from "../store/store";
import { VolumeControls } from "./TopBar";

type Fixture = Pick<AppState, "status" | "config" | "volumeDraft" | "volumeFresh" | "connEpoch">;
const fixture = vi.hoisted(() => ({ state: {} as Fixture }));
vi.mock("../store/store", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../store/store")>()),
  useApp: (select: (s: Fixture) => unknown) => select(fixture.state),
  store: () => ({
    volumeView(): { level: VolumeDraft } | null {
      const s = fixture.state;
      if (!s.volumeFresh || !s.status?.volume?.instance) return null;
      if (s.volumeDraft) return { level: s.volumeDraft };
      const v = s.status?.volume;
      return v ? { level: { volume_db: v.volume_db, balance_db: v.balance_db, muted: v.muted } } : null;
    },
    beginVolumeGesture() {
      return null;
    },
    setVolume() {},
  }),
}));

beforeEach(() => {
  const daemon = new MockDaemon();
  fixture.state = { status: daemon.status(), config: null, volumeDraft: null, volumeFresh: true, connEpoch: 1 };
});

function controls(): { vol: string; bal: string; mute: string } {
  const html = renderToStaticMarkup(createElement(VolumeControls));
  const after = (label: string) => html.split(`aria-label="${label}"`)[1];
  return {
    vol: after("Volume").split("</output>")[0],
    bal: after("Balance").split("</output>")[0],
    mute: html.split("<button")[1].split(">")[0],
  };
}

it("after a reconnect, volume, balance and mute wait for the new daemon's status", () => {
  // The old daemon's status is still there, but not from this connection.
  fixture.state.status = { ...fixture.state.status!, volume: { ...fixture.state.status!.volume!, volume_db: -12, balance_db: -2 } };
  fixture.state.volumeFresh = false;
  const c = controls();
  expect(c.vol).not.toContain("fine-knob");
  expect(c.vol).not.toContain("12.0");
  expect(c.bal).not.toContain("fine-knob");
  expect(c.bal).toMatch(/>-$/);
  expect(c.mute).toContain("disabled");
  expect(renderToStaticMarkup(createElement(VolumeControls))).toContain("Waiting for the engine");
  fixture.state.volumeFresh = true;
  const d = controls();
  expect(d.vol).toContain("fine-knob");
  expect(d.bal).toContain("fine-knob");
  expect(d.mute).not.toContain("disabled");
});

it("the DIG badge shows while the engine scales the signal", () => {
  const base = fixture.state.status!.volume!;
  fixture.state.status = { ...fixture.state.status!, volume: { ...base, volume_db: 0, balance_db: 0, muted: false, software_db: 0 } };
  let html = renderToStaticMarkup(createElement(VolumeControls));
  expect(html).not.toContain(">DIG<");
  fixture.state.status = { ...fixture.state.status!, volume: { ...base, volume_db: -20, software_db: -20 } };
  html = renderToStaticMarkup(createElement(VolumeControls));
  expect(html).toContain(">DIG<");
});


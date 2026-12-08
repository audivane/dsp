import { describe, expect, it } from "vitest";
import type { HardwareVolume } from "../api/types";
import { hwLabel, hwTaper, hwWriter } from "./hardwareVolume";

const reply = (device: string, level_db: number): HardwareVolume => ({ device, outputs: [device], available: true, level_db, min_db: -60, max_db: 0, control: "PCM" });

function harness() {
  const sent: [string, number][] = [];
  const pending: { resolve: (v: HardwareVolume) => void; reject: (e: Error) => void }[] = [];
  const replies: [number | null | undefined, boolean][] = [];
  const errors: string[] = [];
  const w = hwWriter(
    (device, db) => {
      sent.push([device, db]);
      return new Promise((resolve, reject) => pending.push({ resolve, reject }));
    },
    (v, settled) => replies.push([v.level_db, settled]),
    (_d, m) => errors.push(m),
  );
  const tick = () => new Promise((r) => setTimeout(r, 0));
  return { w, sent, pending, replies, errors, tick };
}

describe("hwWriter", () => {
  it("keeps one write in flight per card and sends only the latest waiting value", async () => {
    const h = harness();
    h.w.push("A", -40);
    h.w.push("A", -35);
    h.w.push("A", -30);
    h.w.push("A", -25);
    expect(h.sent).toEqual([["A", -40]]);
    expect(h.w.busy("A")).toBe(true);
    h.pending.shift()!.resolve(reply("A", -40));
    await h.tick();
    expect(h.sent).toEqual([["A", -40], ["A", -25]]);
    expect(h.replies).toEqual([[-40, false]]);
    h.pending.shift()!.resolve(reply("A", -25));
    await h.tick();
    expect(h.replies).toEqual([[-40, false], [-25, true]]);
    expect(h.w.busy("A")).toBe(false);
  });

  it("writes to different cards independently", () => {
    const h = harness();
    h.w.push("A", -10);
    h.w.push("B", -20);
    expect(h.sent).toEqual([["A", -10], ["B", -20]]);
  });

  it("reports a failed write once nothing newer waits", async () => {
    const h = harness();
    h.w.push("A", -10);
    h.pending.shift()!.reject(new Error("This DAC has no volume control Audivane can set."));
    await h.tick();
    expect(h.errors).toEqual(["This DAC has no volume control Audivane can set."]);
    expect(h.w.busy("A")).toBe(false);
  });
});

describe("hwLabel and hwTaper", () => {
  it("names each output on the card", () => {
    const devices = [
      { id: "hw:CARD=USB,DEV=0", name: "USB Audio", card: "USB", hdmi: false, loopback: false, active: true, channels: [] },
      { id: "hw:CARD=Pro,DEV=0", name: "Pro DAC", card: "Pro", hdmi: false, loopback: false, active: false, channels: [] },
    ];
    expect(hwLabel({ ...reply("hw:CARD=USB,DEV=0", 0), outputs: ["hw:CARD=USB,DEV=0", "hw:CARD=USB,DEV=1"] }, devices)).toBe("USB Audio, hw:CARD=USB,DEV=1");
    expect(hwLabel(reply("hw:CARD=Pro,DEV=0", 0), devices)).toBe("Pro DAC");
  });

  it("maps the card's range straight", () => {
    const t = hwTaper(-60, 0);
    expect(t.db(0.5)).toBe(-30);
    expect(t.pos(-15)).toBe(0.75);
    expect(t.pos(10)).toBe(1);
  });
});

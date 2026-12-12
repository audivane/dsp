import { describe, expect, it, vi } from "vitest";
import type { HardwareVolume } from "../../api/types";
import { HW_COMMIT_TIMEOUT_MS, hwGestures, hwLabel, hwTaper, hwWriter } from "./hardwareVolume";

const reply = (device: string, level_db: number): HardwareVolume => ({ device, outputs: [device], card_token: device, available: true, level_db, min_db: -60, max_db: 0, control: "PCM" });

function harness() {
  const sent: [string, number][] = [];
  const pending: { resolve: (v: HardwareVolume) => void; reject: (e: Error) => void }[] = [];
  const replies: [number | null | undefined, boolean][] = [];
  const errors: string[] = [];
  const w = hwWriter<number>(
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

describe("hardware slider gestures", () => {
  function gesturesHarness() {
    const sent: number[] = [];
    const pending: ((v: HardwareVolume) => void)[] = [];
    const readbacks: (number | null | undefined)[] = [];
    const draftsEnded: string[] = [];
    const gestures = hwGestures(
      (_device, _token, change) => {
        if ("level_db" in change) sent.push(change.level_db);
        return new Promise((resolve) => pending.push(resolve));
      },
      (_device, v) => readbacks.push(v.level_db),
      () => undefined,
      (device) => draftsEnded.push(device),
    );
    gestures.syncCards([reply("A", -30)]);
    const echo = async (db: number) => {
      pending.shift()!(reply("A", db));
      await Promise.resolve();
    };
    return { gestures, sent, readbacks, draftsEnded, echo };
  }

  it("keeps the drag value through delayed polls and accepts its final card step", async () => {
    const { gestures, readbacks, draftsEnded, echo } = gesturesHarness();
    const before = gestures.pollRevision();
    const drag = gestures.begin("A", "A");
    gestures.change("A", drag, { level_db: -18 }, "drag");
    await echo(-18);
    expect(draftsEnded).toEqual([]);
    gestures.change("A", drag, { level_db: -20.1 }, "drag");
    const during = gestures.pollRevision();
    expect(gestures.acceptsPoll("A", during)).toBe(false);
    expect(gestures.acceptsPoll("B", during)).toBe(true);
    gestures.change("A", drag, { level_db: -20.1 }, "commit");
    await echo(-20.5);
    expect(draftsEnded).toEqual([]);
    expect(gestures.acceptsPoll("A", during)).toBe(false);
    await echo(-20.5);
    expect(readbacks).toEqual([-18, -20.5, -20.5]);
    expect(draftsEnded).toEqual(["A"]);
    expect(gestures.acceptsPoll("A", before)).toBe(false);
    expect(gestures.acceptsPoll("A", during)).toBe(false);
    expect(gestures.acceptsPoll("A", gestures.pollRevision())).toBe(true);
  });

  it("ends the optimistic display at the deadline and still sends the queued release", async () => {
    vi.useFakeTimers();
    try {
      const { gestures, sent, readbacks, draftsEnded, echo } = gesturesHarness();
      const drag = gestures.begin("A", "A");
      gestures.change("A", drag, { level_db: -12 }, "drag");
      gestures.change("A", drag, { level_db: -48 }, "commit");
      const committing = gestures.pollRevision();
      await vi.advanceTimersByTimeAsync(HW_COMMIT_TIMEOUT_MS - 1);
      expect(draftsEnded).toEqual([]);
      expect(gestures.acceptsPoll("A", committing)).toBe(false);
      await vi.advanceTimersByTimeAsync(1);
      expect(draftsEnded).toEqual(["A"]);
      expect(gestures.acceptsPoll("A", committing)).toBe(false);
      const afterDeadline = gestures.pollRevision();
      expect(gestures.acceptsPoll("A", afterDeadline)).toBe(true);
      expect(sent).toEqual([-12]);

      await echo(-12);
      expect(sent).toEqual([-12, -48]);
      await echo(-48.5);
      expect(readbacks).toEqual([-12, -48.5]);
      expect(gestures.acceptsPoll("A", afterDeadline)).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("drops a queued write and ignores a late readback when the DAC changes", async () => {
    const { gestures, sent, readbacks, echo } = gesturesHarness();
    const old = gestures.begin("A", "A");
    gestures.change("A", old, { level_db: -12 }, "drag");
    gestures.change("A", old, { level_db: -48 }, "commit");
    expect(gestures.syncCards([{ ...reply("A", -30), card_token: "another" }])).toEqual(new Set(["A"]));
    expect(gestures.change("A", old, { level_db: -12 }, "commit")).toBe(false);
    expect(gestures.begin("A", "A")).toBeNull();
    await echo(-12);
    expect(sent).toEqual([-12]);
    expect(readbacks).toEqual([]);
  });

  it("discards a delayed wheel commit after a newer drag begins", async () => {
    const { gestures, sent, readbacks, draftsEnded, echo } = gesturesHarness();
    const wheel = gestures.begin("A", "A");
    gestures.change("A", wheel, { level_db: -20 }, "drag");
    const drag = gestures.begin("A", "A");
    gestures.change("A", drag, { level_db: -38 }, "drag");
    gestures.change("A", drag, { level_db: -40 }, "commit");
    expect(gestures.change("A", wheel, { level_db: -20 }, "commit")).toBe(false);
    await echo(-20);
    expect(draftsEnded).toEqual([]);
    expect(sent).toEqual([-20, -40]);
    await echo(-40);
    expect(readbacks).toEqual([-40]);
    expect(draftsEnded).toEqual(["A"]);
  });
});

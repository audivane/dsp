import { describe, expect, it } from "vitest";
import { MockDaemon } from "../../api/mock/mock";
import type { AbConfig, ChainConfig, EngineConfig, OverloadReport, Status } from "../../api/types";
import { materializeB } from "../ab/abPatch";
import { bOwner, buildRoute, buildRows, eqPartOwners, PATH_ORDER, stageDetail, stepSelection, type PathInputs } from "./route";

const band = (freq_hz: number, gain_db: number) => ({ kind: "peaking" as const, freq_hz, q: 1, gain_db, enabled: true });

function base(): { config: EngineConfig; status: Status } {
  const d = new MockDaemon();
  const config = structuredClone(d.config);
  config.ab = null;
  config.dsp_enabled = true;
  config.chain.eq = { name: "A", version: 2, preamp_db: -3, linked_enabled: true, bands: [band(1000, 4)] };
  const status: Status = { ...d.status(), state: "playing", active_sink: "dsp", graph_rate: 48000, output_rate: 192000, overload: null, waiting_for_device: false, pipewire_reconnecting: false, ab: null };
  return { config, status };
}

function withB(config: EngineConfig, b: AbConfig["b"], chain_b: ChainConfig | undefined = materializeB(config.chain, b)): EngineConfig {
  return { ...config, ab: { b, label: "Test B", chain_b, level: { mode: "analytic", weighting: "k" }, headroom: { mode: "auto" } } };
}

function inputs(config: EngineConfig, status: Status | null, more: Partial<PathInputs> = {}): PathInputs {
  return { config, status, conn: "up", configCurrent: true, statusCurrent: true, volumeFresh: true, blind: false, ...more };
}

const overload = (action: OverloadReport["action"], applied: boolean): OverloadReport => ({ stage: "chain", output_rate: 192000, load: 1.1, action, message: `Test ${action}`, episode: 1, applied, source_rate: 48000 });

describe("signal path rows", () => {
  it("keep the processing order fixed from source to output, whatever is on", () => {
    const { config, status } = base();
    expect(buildRows(inputs(config, status)).map((r) => r.id)).toEqual([...PATH_ORDER]);
    config.dsp_enabled = false;
    config.chain.eq = null;
    expect(buildRows(inputs(config, null, { statusCurrent: false })).map((r) => r.id)).toEqual([...PATH_ORDER]);
  });

  it("a partial patch overrides tone while B's bands follow A, and ownership comes from paths not values", () => {
    const { config, status } = base();
    // `dc_block` repeats A's value exactly: it is still B's own.
    const cfg = withB(config, { patch: { eq: { tone: { bass_db: 3, treble_db: 0 } }, dc_block: config.chain.dc_block ?? null } });
    const parts = Object.fromEntries(eqPartOwners(cfg.ab).map((p) => [p.label, p.owner]));
    expect(parts).toMatchObject({ Bands: "inherits", Preamp: "inherits", Tone: "override", Tilt: "inherits" });
    expect(bOwner(cfg.ab, "eq")).toBe("override");
    expect(bOwner(cfg.ab, "dc_block")).toBe("override");
    expect(bOwner(cfg.ab, "crossfeed")).toBe("inherits");
    expect(bOwner(cfg.ab, "limiter")).toBe("shared");
    expect(bOwner(cfg.ab, "output")).toBe("shared");
    const eq = buildRows(inputs(cfg, status)).find((r) => r.id === "eq")!;
    expect(eq.b?.owner).toBe("override");
  });

  it("a patch with eq null takes over every EQ part; a bands array owns every band", () => {
    const { config } = base();
    expect(eqPartOwners(withB(config, { patch: { eq: null } }).ab).every((p) => p.owner === "override")).toBe(true);
    const bands = Object.fromEntries(eqPartOwners(withB(config, { patch: { eq: { bands: [] } } }).ab).map((p) => [p.label, p.owner]));
    expect(bands).toMatchObject({ Bands: "override", Preamp: "inherits" });
  });

  it("a preset B owns its stages but shares A's rate target, limiter and output", () => {
    const { config, status } = base();
    const chain = structuredClone(config.chain);
    chain.output = { bits: 16, dither: "none" };
    const cfg = withB(config, { chain });
    expect(bOwner(cfg.ab, "eq")).toBe("preset");
    expect(bOwner(cfg.ab, "upsampling")).toBe("preset");
    expect(bOwner(cfg.ab, "output")).toBe("shared");
    expect(bOwner(cfg.ab, "limiter")).toBe("shared");
    const ups = stageDetail("upsampling", inputs(cfg, status));
    expect(ups.settings.find((s) => s.label === "Rate target")?.bOwner).toBe("shared");
    // B's resolved output is A's: one quantizer.
    const out = stageDetail("output", inputs(cfg, status));
    expect(out.notes.join(" ")).not.toMatch(/quantize differently/);
  });

  it("B's own bits and dither mean a second quantizer", () => {
    const { config, status } = base();
    config.chain.output = { bits: 24, dither: "tpdf" };
    const cfg = withB(config, { patch: { output: { bits: 16, dither: "shaped" } } });
    const row = buildRows(inputs(cfg, status)).find((r) => r.id === "output")!;
    expect(row.b?.owner).toBe("override");
    expect(stageDetail("output", inputs(cfg, status)).notes.join(" ")).toMatch(/quantize differently/);
  });

  it("uses the daemon's resolved B, and marks B unavailable without it", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    delete cfg.ab!.chain_b;
    const i = inputs(cfg, { ...status, ab: { ...emptyAb(), enabled: true, current: "a" } });
    const route = buildRoute(i);
    expect(route.bUnavailable).toBe(true);
    const eq = buildRows(i, route).find((r) => r.id === "eq")!;
    expect(eq.b).toBeNull();
    expect(eq.marks.map((m) => m.text)).toContain("B unavailable");
    // The resolved chain wins over a local merge: a B the daemon reports as flat reads flat.
    const flat = withB(config, { patch: { dc_block: { enabled: true } } }, { ...config.chain, eq: null });
    expect(buildRows(inputs(flat, status)).find((r) => r.id === "eq")!.b?.summary).toBe("Off");
  });
});

function emptyAb(): NonNullable<Status["ab"]> {
  return { enabled: false, current: "a", blind: false, offset_db: 0, gain_a_db: 0, gain_b_db: 0, headroom_db: 0, headroom_bound_db: null, overs: { a: 0, b: 0 }, level: { mode: "analytic", weighting: "k" }, measuring: null, measure_error: null, error: null };
}

describe("signal path route", () => {
  it("Direct skips the chain and the limiter but keeps volume and output", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    const i = inputs(cfg, { ...status, active_sink: "direct", graph_rate: 44100, output_rate: 44100 });
    const route = buildRoute(i);
    expect(route.mode).toBe("direct");
    expect(route.pair).toBe("skipped");
    const rows = buildRows(i, route);
    const inPath = rows.filter((r) => r.inPath).map((r) => r.id);
    expect(inPath).toEqual(["source", "volume", "output"]);
    expect(rows.find((r) => r.id === "eq")!.marks[0].text).toBe("Not in Direct");
    expect(stageDetail("volume", i, route).notes.join(" ")).toMatch(/still apply/);
  });

  it("DSP off reads as bypass even without live evidence", () => {
    const { config } = base();
    config.dsp_enabled = false;
    const route = buildRoute(inputs(config, null, { statusCurrent: false }));
    expect([route.mode, route.live]).toEqual(["bypass", false]);
  });

  it("an A/B overload fallback is pending until applied, then running; B stays requested", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    const pending = buildRoute(inputs(cfg, { ...status, overload: overload("ab_off", false), ab: { ...emptyAb(), enabled: true } }));
    expect(pending.pair).toBe("fallback_pending");
    const applied = inputs(cfg, { ...status, overload: overload("upsampler_off", true), ab: emptyAb() });
    const route = buildRoute(applied);
    expect(route.pair).toBe("fallback");
    const rows = buildRows(applied, route);
    expect(rows.find((r) => r.id === "ab")!.marks.map((m) => m.text)).toContain("Fallback");
    expect(rows.find((r) => r.id === "upsampling")!.marks.map((m) => m.text)).toContain("Fallback");
    // Still configured: B's cells come from the config.
    expect(rows.find((r) => r.id === "eq")!.b).not.toBeNull();
    // A varispeed step leaves the pair alone.
    expect(buildRoute(inputs(cfg, { ...status, overload: overload("varispeed_unity", true), ab: { ...emptyAb(), enabled: true } })).pair).toBe("running");
  });

  it("an applied overload bypass takes the DSP path out; a pending one does not yet", () => {
    const { config, status } = base();
    expect(buildRoute(inputs(config, { ...status, overload: overload("bypass", false) })).mode).toBe("dsp");
    const r = buildRoute(inputs(config, { ...status, overload: overload("bypass", true) }));
    expect([r.mode, r.overloadBypass]).toEqual(["bypass", true]);
  });

  it("claims nothing live from a status read before a reconnect, or while idle", () => {
    const { config, status } = base();
    const stale = inputs(config, { ...status, overload: overload("bypass", true) }, { statusCurrent: false });
    const r = buildRoute(stale);
    expect(r.live).toBe(false);
    expect(r.why).toMatch(/reconnecting/);
    // The old report's fallback is not this engine's.
    expect([r.mode, r.overload]).toEqual(["dsp", null]);
    expect(stageDetail("output", stale, r).evidence).toBeNull();
    const idle = buildRoute(inputs(config, { ...status, state: "idle" }));
    expect([idle.live, idle.why]).toEqual([false, "Nothing is playing."]);
    const waiting = buildRoute(inputs(config, { ...status, waiting_for_device: true }));
    expect(waiting.why).toMatch(/waiting/);
    expect(buildRoute(inputs(config, status, { conn: "connecting" })).why).toMatch(/Reconnecting/);
  });

  it("reports latency values apart, never summed", () => {
    const { config, status } = base();
    const d = stageDetail("output", inputs(config, { ...status, latency_ms: 30, filter_latency_ms: 12, conv_latency_ms: 5 }));
    const facts = Object.fromEntries(d.evidence!.map((f) => [f.label, f.value]));
    expect(facts["Total latency"]).toBe("30 ms");
    expect(facts["Chain delay"]).toBe("12 ms");
    expect(Object.values(facts)).not.toContain("47 ms");
  });

  it("hides the side playing during a blind test, here or on the daemon", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    const running = { ...status, ab: { ...emptyAb(), enabled: true, current: "b" as const } };
    expect(buildRoute(inputs(cfg, running)).monitor).toBe("b");
    expect(buildRoute(inputs(cfg, running, { blind: true })).monitor).toBeNull();
    const remote = buildRoute(inputs(cfg, { ...running, ab: { ...running.ab, blind: true, current: null } }));
    expect([remote.blind, remote.monitor]).toEqual([true, null]);
    const ab = stageDetail("ab", inputs(cfg, running, { blind: true }));
    expect(ab.evidence!.map((f) => f.label)).not.toContain("Playing");
  });

  it("shows the level only when it is this connection's", () => {
    const { config, status } = base();
    const s = { ...status, volume: { ...status.volume!, volume_db: -12, muted: false } };
    expect(buildRows(inputs(config, s)).find((r) => r.id === "volume")!.a.summary).toBe("−12.0 dB");
    expect(buildRows(inputs(config, s, { volumeFresh: false })).find((r) => r.id === "volume")!.a.summary).toBe("In the top bar");
    expect(stageDetail("volume", inputs(config, s, { volumeFresh: false })).evidence).toBeNull();
  });

  it("links Main EQ explicitly and side B to A/B compare", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    const links = stageDetail("eq", inputs(cfg, status)).links;
    expect(links[0].target).toEqual({ kind: "main_eq" });
    expect(links[1].target).toEqual({ kind: "view", view: "ab" });
    expect(stageDetail("varispeed", inputs(cfg, status)).links[0].target).toEqual({ kind: "view", view: "pitch" });
    expect(stageDetail("volume", inputs(cfg, status)).links).toEqual([]);
  });

  it("moves the selection with arrows, Home and End, stopping at the ends", () => {
    expect(stepSelection("eq", "ArrowDown")).toBe("convolution");
    expect(stepSelection("source", "ArrowUp")).toBe("source");
    expect(stepSelection("eq", "Home")).toBe("source");
    expect(stepSelection("eq", "End")).toBe("output");
    expect(stepSelection("eq", "a")).toBeNull();
  });
});

describe("signal path review fixes", () => {
  const calItem = (enabled: boolean) => ({ name: "Room", enabled, ir_path: "/cal/master.wav", gain_db: 0, calibration: true });

  it("an off limiter has no active node and no held headroom; only Auto reports headroom", () => {
    const { config, status } = base();
    config.chain.limiter = { ...config.chain.limiter, mode: "off" };
    const i = inputs(config, { ...status, limiter_held_db: 0 });
    const row = buildRows(i).find((r) => r.id === "limiter")!;
    expect([row.a.on, row.a.summary]).toEqual([false, "Off"]);
    const off = stageDetail("limiter", i);
    expect(off.evidence!.map((f) => f.label)).not.toContain("Headroom held");
    expect(off.notes.join(" ")).toMatch(/limiter is off/);
    config.chain.limiter = { ...config.chain.limiter, mode: "limit" };
    expect(stageDetail("limiter", i).evidence!.map((f) => f.label)).not.toContain("Headroom held");
    config.chain.limiter = { ...config.chain.limiter, mode: "auto_headroom" };
    expect(stageDetail("limiter", inputs(config, { ...status, limiter_held_db: 1.5 })).evidence).toContainEqual({ label: "Headroom held", value: "1.5 dB" });
  });

  it("scopes B's guidance to the fields its patch sets", () => {
    const { config, status } = base();
    const tone = withB(config, { patch: { eq: { tone: { bass_db: 3, treble_db: 0 } } } });
    const eqNote = stageDetail("eq", inputs(tone, status)).notes.join(" ");
    expect(eqNote).toContain("B sets its tone itself");
    expect(eqNote).toContain("Bands, preamp, left and right sections and tilt follow A");
    expect(eqNote).not.toMatch(/leaves B unchanged/);
    const cf = withB(config, { patch: { crossfeed: { enabled: false } } });
    expect(stageDetail("crossfeed", inputs(cf, status)).notes.join(" ")).toContain("B sets its on or off itself, even where the values match A. Its other settings follow A");
    const off = withB(config, { patch: { eq: null } });
    expect(stageDetail("eq", inputs(off, status)).notes.join(" ")).toMatch(/B sets this stage itself/);
  });

  it("attributes the reported dither depth to A when B has its own bits", () => {
    const { config, status } = base();
    config.chain.output = { bits: 24, dither: "tpdf" };
    const cfg = withB(config, { patch: { output: { bits: 16, dither: "tpdf" } } });
    const facts = stageDetail("output", inputs(cfg, { ...status, format: "s24", dither_bits: 24, ab: { ...emptyAb(), enabled: true, current: "a" } })).evidence!;
    expect(facts).toContainEqual({ label: "A dither depth", value: "24-bit" });
    expect(facts).toContainEqual({ label: "B dither depth", value: "16-bit" });
    expect(stageDetail("output", inputs(config, { ...status, format: "s24", dither_bits: 24 })).evidence).toContainEqual({ label: "Dither depth", value: "24-bit" });
  });

  it("counts the room calibration in the row and its ownership: A's, none on B, B's own, and off", () => {
    const { config, status } = base();
    config.chain.convolution = [calItem(true)];
    config.calibration = { path: "/cal/bundle.json", label: "Room", design_rate_hz: 48000, master: calItem(true), followers: [] };
    const rows = (c: EngineConfig) => buildRows(inputs(c, status)).find((r) => r.id === "convolution")!;
    const cal = (c: EngineConfig) => stageDetail("convolution", inputs(c, status)).settings.find((l) => l.label === "Room calibration")!;

    // B keeps A's calibration and follows its switch.
    const follows = withB(config, { patch: { crossfeed: { enabled: false } } });
    expect([rows(follows).a.on, rows(follows).a.summary, rows(follows).b?.owner]).toEqual([true, "Room calibration", "inherits"]);
    expect(cal(follows)).toMatchObject({ a: "Room", b: "Room", bOwner: "inherits" });

    // B without a calibration: the daemon leaves B's tagged item out.
    const none = withB(config, { patch: { crossfeed: { enabled: false } } }, { ...config.chain, convolution: [] });
    none.ab!.calibration_b = {};
    expect([rows(none).b?.on, rows(none).b?.owner]).toEqual([false, "override"]);
    expect(cal(none)).toMatchObject({ a: "Room", b: "None", bOwner: "override" });
    expect(stageDetail("convolution", inputs(none, status)).notes.join(" ")).toContain("B sets its room calibration itself, even where the values match A. Filters follow A");

    // B's own bundle against no calibration on A.
    const plain = structuredClone(config);
    plain.chain.convolution = [];
    delete plain.calibration;
    const own = withB(plain, { patch: { crossfeed: { enabled: false } } }, { ...plain.chain, convolution: [{ ...calItem(true), name: "Desk" }] });
    own.ab!.calibration_b = { label: "Desk", master: calItem(true) };
    expect([rows(own).a.on, rows(own).b?.on, rows(own).b?.owner]).toEqual([false, true, "override"]);
    expect(cal(own)).toMatchObject({ a: "None", b: "Desk", bOwner: "override" });

    // A's calibration switched off: its tagged item plays on neither side.
    const off = structuredClone(follows);
    off.calibration!.enabled = false;
    off.chain.convolution = [calItem(false)];
    off.ab!.chain_b!.convolution = [calItem(false)];
    expect([rows(off).a.on, rows(off).a.summary]).toEqual([false, "Room calibration off"]);
    expect(cal(off).a).toBe("Room (off)");
  });

  it("claims no fallback while idle or on Direct, even with an overload report held", () => {
    const { config, status } = base();
    const cfg = withB(config, { patch: { eq: null } });
    for (const s of [{ ...status, state: "idle" as const }, { ...status, active_sink: "direct" as const }]) {
      const i = inputs(cfg, { ...s, overload: overload("ab_off", true) });
      const r = buildRoute(i);
      expect(r.overload).toBeNull();
      expect(r.pair).not.toMatch(/fallback/);
      expect(buildRows(i, r).flatMap((row) => row.marks.map((m) => m.text))).not.toContain("Fallback");
      expect(stageDetail("ab", i, r).notes.join(" ")).not.toMatch(/Fallback running/);
    }
  });
});

describe("output evidence with B's own bits", () => {
  function setup() {
    const { config, status } = base();
    config.chain.output = { bits: 24, dither: "tpdf" };
    const cfg = withB(config, { patch: { output: { bits: 16, dither: "tpdf" } } });
    const playing: Status = { ...status, format: "s24", dither_bits: 24, ab: { ...emptyAb(), enabled: true, current: "a" } };
    return { cfg, playing };
  }
  const labels = (d: ReturnType<typeof stageDetail>) => (d.evidence ?? []).map((f) => f.label);

  it("attributes A and B dither depth only while the pair runs", () => {
    const { cfg, playing } = setup();
    const d = stageDetail("output", inputs(cfg, playing));
    expect(labels(d)).toEqual(expect.arrayContaining(["A dither depth", "B dither depth"]));
    expect(d.notes.join(" ")).toMatch(/halfway through each crossfade/);
  });

  it("claims A alone on Direct, bypass, while B starts and after the overload's A/B off, keeping B's request", () => {
    const { cfg, playing } = setup();
    const bypassed = structuredClone(cfg);
    bypassed.dsp_enabled = false;
    const cases: [string, PathInputs][] = [
      ["direct", inputs(cfg, { ...playing, active_sink: "direct", ab: null })],
      ["bypass", inputs(bypassed, { ...playing, ab: null })],
      ["starting", inputs(cfg, { ...playing, ab: emptyAb() })],
      ["ab_off", inputs(cfg, { ...playing, overload: overload("ab_off", true), ab: emptyAb() })],
    ];
    for (const [name, i] of cases) {
      const d = stageDetail("output", i);
      expect(labels(d), name).toContain("Dither depth");
      expect(labels(d), name).not.toContain("A dither depth");
      expect(labels(d), name).not.toContain("B dither depth");
      expect(d.notes.join(" "), name).not.toMatch(/crossfade/);
      expect(d.notes.join(" "), name).toMatch(/applies only while the A\/B pair runs/);
      expect(d.settings.find((l) => l.label === "Bits and dither"), name).toMatchObject({ a: "24-bit, TPDF dither", b: "16-bit, TPDF dither", bOwner: "override" });
    }
  });
});

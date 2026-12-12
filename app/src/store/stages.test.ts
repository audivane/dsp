// The effect stages' setters (targeted calls with a draft and the daemon's
// echo), the volume settings (get_config + set_config, never the level) and
// the EQ tilt, against the mock daemon.

import { afterEach, describe, expect, it } from "vitest";
import { MockDaemon, MockTransport } from "../api/mock/mock";
import { MOCK_CIRCUIT_PRESETS } from "../api/mock/mockHarmonics";
import { DaemonError, ErrorCode } from "../api/transport";
import type { CircuitSolverRate } from "../api/types";
import { blankPath, configFromPath, newAmplifier, terminalLoad } from "../lib/harmonics/harmonicsDevices";
import type { HarmonicsConfig } from "../api/types";
import { AppStore, clearStash } from "./store";

const until = async (pred: () => boolean, ms = 3000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
};

class SpyTransport extends MockTransport {
  calls: { method: string; params: unknown }[] = [];
  refuse = new Set<string>();
  rejectHarmonics = false;
  override async call<T>(method: string, params?: unknown): Promise<T> {
    this.calls.push({ method, params });
    if (this.refuse.has(method)) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
    if (this.rejectHarmonics && method === "set_harmonics") throw new DaemonError(ErrorCode.INVALID_PARAMS, "Circuit edit rejected");
    return super.call<T>(method, params);
  }
  count(method: string) {
    return this.calls.filter((c) => c.method === method).length;
  }
  last(method: string) {
    return [...this.calls].reverse().find((c) => c.method === method)?.params;
  }
}

let stores: AppStore[] = [];
async function setup(opts: { refuse?: string[] } = {}) {
  const daemon = new MockDaemon();
  const t = new SpyTransport(daemon, { request: 1, reply: 1, event: 1 });
  for (const m of opts.refuse ?? []) t.refuse.add(m);
  const s = new AppStore(t);
  stores.push(s);
  s.connect();
  await until(() => s.getState().conn === "up" && !!s.getState().config && !!s.getState().status);
  return { s, t, daemon };
}

afterEach(() => {
  for (const s of stores) s.disconnect();
  stores = [];
  clearStash();
});

it("toggles idle DAC silence through its own RPC", async () => {
  const { s, t } = await setup();
  expect(s.getState().config?.outputs?.keep_dac_awake).toBe(false);
  await s.setKeepDacAwake(true);
  await until(() => s.getState().config?.outputs?.keep_dac_awake === true);
  expect(t.last("set_keep_dac_awake")).toEqual({ enabled: true });
  expect(t.count("set_config")).toBe(0);
});

describe("circuit solver rate", () => {
  it("commits the selected rate, rolls back an engine error, and omits Standard", async () => {
    const { s, t, daemon } = await setup();
    const model = MOCK_CIRCUIT_PRESETS.find((preset) => preset.id === "se_triode_reference")!.circuit.model;
    const path = blankPath(true);
    const devices = [{ ...newAmplifier("speaker"), active_model: "circuit" as const, circuit: { model } }];
    s.setStage("harmonics", configFromPath({ ...path, devices, termination: terminalLoad(devices, path.termination) }));
    await until(() => s.getState().stageDrafts.harmonics === undefined);
    const amp = (config?: HarmonicsConfig | null) => config?.devices.find((device) => device.kind === "amplifier");
    expect(amp(s.stage("harmonics"))?.active_model).toBe("circuit");
    expect(amp(s.stage("harmonics"))?.circuit).not.toHaveProperty("solver_rate");

    const pick = (rate: CircuitSolverRate) => s.editStage("harmonics", (config) => config && ({
      ...config,
      devices: config.devices.map((device) => {
        if (device.kind !== "amplifier" || !device.circuit) return device;
        const { solver_rate: _rate, ...circuit } = device.circuit;
        return { ...device, circuit: rate === "standard" ? circuit : { ...circuit, solver_rate: rate } };
      }),
    }));
    pick("high");
    expect(amp(s.stage("harmonics"))?.circuit?.solver_rate).toBe("high");
    await until(() => s.getState().stageDrafts.harmonics === undefined);
    expect(amp(daemon.config.chain.harmonics)?.circuit?.solver_rate).toBe("high");

    t.rejectHarmonics = true;
    pick("highest");
    expect(amp(s.stage("harmonics"))?.circuit?.solver_rate).toBe("highest");
    await until(() => s.getState().stageDrafts.harmonics === undefined);
    expect(s.getState().stageErrors.harmonics).toBe("Circuit edit rejected.");
    expect(amp(s.stage("harmonics"))?.circuit?.solver_rate).toBe("high");
    expect(amp(daemon.config.chain.harmonics)?.circuit?.solver_rate).toBe("high");

    t.rejectHarmonics = false;
    pick("highest");
    await until(() => s.getState().stageDrafts.harmonics === undefined);
    expect(amp(daemon.config.chain.harmonics)?.circuit?.solver_rate).toBe("highest");

    pick("standard");
    await until(() => s.getState().stageDrafts.harmonics === undefined);
    expect(s.getState().stageErrors.harmonics).toBeUndefined();
    expect(amp(t.last("set_harmonics") as HarmonicsConfig)?.circuit).not.toHaveProperty("solver_rate");
    expect(amp(daemon.config.chain.harmonics)?.circuit).not.toHaveProperty("solver_rate");
  });
});

describe("volume settings", () => {
  it("go through set_config and never write the level", async () => {
    const { s, t, daemon } = await setup();
    const level = daemon.volume.volume_db;
    const sets = t.count("set_volume") + t.count("set_volume_guarded");
    await s.setVolumeSettings((v) => ({ ...v, guard: { ...v.guard, mode: "lock" }, sink_volume: "follow", volume_db: 0, muted: true }));
    expect(t.count("set_config")).toBe(1);
    expect(t.count("set_volume") + t.count("set_volume_guarded")).toBe(sets);
    const sent = t.last("set_config") as { volume: Record<string, unknown> };
    expect(sent.volume).not.toHaveProperty("volume_db");
    expect(sent.volume).not.toHaveProperty("muted");
    expect(sent.volume).not.toHaveProperty("balance_db");
    expect(daemon.config.volume.guard.mode).toBe("lock");
    expect(daemon.volume.volume_db).toBe(level);
    await until(() => s.getState().status?.volume?.guard === "lock" && s.getState().status?.volume?.sink_volume === "follow");
  });

  it("a ceiling below the level lowers it", async () => {
    const { s, daemon } = await setup();
    await s.setVolumeSettings((v) => ({ ...v, max_volume_db: -20 }));
    expect(daemon.volume.volume_db).toBe(-20);
    await until(() => s.getState().status?.volume?.ceiling_db === -20);
  });

});

import { afterEach, describe, expect, it, vi } from "vitest";
import type { EngineConfig } from "../types";
import { EngineIpc } from "./ipc-client";
import { PlayerClient, type PlayerClientOptions } from "./player-client";

const path = "/music/0";
const options = { destination: true, tail: false, driveDb: -6, trimDb: -24 };

function config(): EngineConfig {
  return {
    chain: { convolution: [{ enabled: true, calibration: true }] },
    quantum: 512,
    volume: { volume_db: -18 },
    varispeed: { enabled: false },
  } as EngineConfig;
}

function output() {
  // Model a view into a larger buffer to catch accidental inclusion of other bytes.
  const bytes = new Uint8Array(new ArrayBuffer(100), 8, 76);
  const view = new DataView(bytes.buffer, bytes.byteOffset);
  view.setUint32(0, 0x52494646);
  view.setUint32(4, bytes.length - 8, true);
  view.setUint32(8, 0x57415645);
  view.setUint32(12, 0x666d7420);
  view.setUint32(16, 40, true);
  view.setUint16(20, 0xfffe, true);
  view.setUint16(22, 2, true);
  view.setUint16(34, 32, true);
  view.setUint32(44, 3, true);
  view.setUint32(60, 0x64617461);
  view.setUint32(64, 8, true);
  return bytes;
}

async function fixture() {
  const host = {
    mountMusic: vi.fn<PlayerClientOptions["mountMusic"]>(),
    readHostFile: vi.fn<PlayerClientOptions["readHostFile"]>().mockResolvedValue(output()),
    writeHostFile: vi.fn<PlayerClientOptions["writeHostFile"]>().mockResolvedValue(undefined),
    removeHostPath: vi.fn<PlayerClientOptions["removeHostPath"]>().mockResolvedValue(undefined),
  };
  const player = new PlayerClient(host);
  const abort = new AbortController();
  let dispatched!: (id: string) => void;
  const request = new Promise<string>((resolve) => { dispatched = resolve; });
  let ipc!: EngineIpc;
  vi.spyOn(EngineIpc.prototype, "isActive", "get").mockReturnValue(true);
  vi.spyOn(EngineIpc.prototype, "attach").mockResolvedValue();
  const send = vi.spyOn(EngineIpc.prototype, "send").mockImplementation(function (this: EngineIpc, raw) {
    ipc = this;
    const msg = raw as { cmd: string; id: string; paths?: unknown[] };
    if (msg.cmd === "render") dispatched(msg.id);
    if (msg.cmd === "state") this.onEvent({ event: "state", state: { queue: [{ path }] } });
    if (msg.cmd === "add") this.onEvent({ event: "state", state: { queue: msg.paths } });
    if (msg.cmd === "remove") this.onEvent({ event: "state", state: { queue: [] } });
  });
  await player.attach({} as WebAssembly.Memory, 0, 1);
  send.mockClear();
  const event = (id: string, status: string, message?: string) => ipc.onEvent({ event: "render", id, status, message });
  return { host, player, abort, request, send, event, signal: abort.signal };
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("browser WAV export", () => {
  it("stages one snapshot and one model, ignores other jobs and returns just the output bytes", async () => {
    const { host, player, signal, request, send, event } = await fixture();
    const cfg = config();
    cfg.chain.speaker = { enabled: true, path: "/old", drive_db: -1, trim_db: -2, compensated: true };
    const speaker = new File(["{}"], "../unsafe.json");
    const job = player.exportWav(path, cfg, { ...options, speaker, trimDb: -8 }, signal);
    cfg.volume.volume_db = -40;
    const id = await request;
    const dir = `/data/render/${id}`;
    expect(id).toMatch(/^[a-f0-9]{32}$/);
    expect(send).toHaveBeenCalledExactlyOnceWith({ cmd: "render", id, path });
    const [[modelPath, data], [settingsPath, settings]] = host.writeHostFile.mock.calls;
    expect(modelPath).toBe(`${dir}/speaker.json`);
    expect(new TextDecoder().decode(data)).toBe("{}");
    expect(settingsPath).toBe(`${dir}/settings.json`);
    expect(JSON.parse(new TextDecoder().decode(settings))).toEqual({
      chain: { ...cfg.chain, speaker: { path: modelPath, enabled: true, compensated: false, drive_db: -6, trim_db: -24 } },
      quantum: 512, volume: { volume_db: -18 }, destination: true, tail: false, match_level: true,
    });
    expect(cfg.chain.speaker.path).toBe("/old");
    event("other", "done");
    event(id, "started");
    await expect(player.exportWav(path, config(), options, signal)).rejects.toThrow(/already running/);
    expect(host.readHostFile).not.toHaveBeenCalled();
    event(id, "done");
    const blob = await job;
    expect(blob.type).toBe("audio/wav");
    expect(new Uint8Array(await blob.arrayBuffer())).toEqual(output());
    expect(host.readHostFile).toHaveBeenCalledExactlyOnceWith(`${dir}/output.wav`);
    expect(host.removeHostPath).toHaveBeenCalledExactlyOnceWith(dir, true);
    expect(host.mountMusic).not.toHaveBeenCalled();
  });

  it("snapshots the editable controls before staging and keeps the imported bytes intact", async () => {
    const { host, player, signal, request, event } = await fixture();
    const speaker = new File(["original"], "design.json");
    const design: import("../../lib/physicalDesign").PhysicalDesign = {
      amp: "pp", shared: true, primary_h: 9.92, crossover_hz: 1800, tweeter: "physical", factor: 8,
      scales: [0.5, 1, 1, 1, 1],
    };
    const job = player.exportWav(path, config(), { ...options, speaker, physicalDesign: design }, signal);
    design.scales[0] = 1.5;
    const id = await request;
    const [[, model], [, settings]] = host.writeHostFile.mock.calls;
    expect(new TextDecoder().decode(model)).toBe("original");
    expect(JSON.parse(new TextDecoder().decode(settings)).physical_design).toEqual({ ...design, scales: [0.5, 1, 1, 1, 1] });
    event(id, "done");
    await job;
  });

  it("uses manual trim when matching is off and omits matching entirely without a speaker", async () => {
    for (const speaker of [new File(["{}"], "Manual.json"), undefined]) {
      const { host, player, signal, request, event } = await fixture();
      const job = player.exportWav(path, config(), {
        ...options, speaker, trimDb: -8, matchLevel: !speaker,
      }, signal);
      const id = await request;
      const [, bytes] = host.writeHostFile.mock.calls.at(-1)!;
      const settings = JSON.parse(new TextDecoder().decode(bytes));
      if (speaker) {
        expect(settings.match_level).toBe(false);
        expect(settings.chain.speaker.trim_db).toBe(-8);
      } else {
        expect(settings).not.toHaveProperty("match_level");
        expect(settings.chain).not.toHaveProperty("speaker");
      }
      event(id, "done");
      await job;
    }
  });

  it("rejects unsupported stages, oversized uploads and invalid tracks before writing", async () => {
    const { host, player, signal, send } = await fixture();
    const cfg = config();
    await expect(player.exportWav("/music/1", cfg, options, signal)).rejects.toThrow(/queue/);
    const speaker = { size: 64 * 1024 * 1024 + 1 } as File;
    await expect(player.exportWav(path, cfg, { ...options, speaker }, signal)).rejects.toThrow(/64 MiB/);
    cfg.varispeed.enabled = true;
    await expect(player.exportWav(path, cfg, options, signal)).rejects.toThrow(/varispeed/);
    cfg.varispeed.enabled = false;
    cfg.stems = { enabled: true } as EngineConfig["stems"];
    await expect(player.exportWav(path, cfg, options, signal)).rejects.toThrow(/stems/);
    expect(host.writeHostFile).not.toHaveBeenCalled();
    expect(send).not.toHaveBeenCalled();
  });

  it("does not reuse a mounted path when the queue changes during staging", async () => {
    const { host, player, signal, request, event } = await fixture();
    host.mountMusic.mockImplementation(async (files) => files.map((_, i) => `/music/${i}`));
    const first = new File([], "first");
    const next = new File([], "next");
    await player.add([first]);
    const job = player.exportWav(path, config(), options, signal);
    player.remove();
    const [added] = await player.add([next]);
    expect(added.path).toBe("/music/1");
    expect(host.mountMusic).toHaveBeenLastCalledWith([first, next]);
    event(await request, "done");
    await job;
  });

  it("reports render failures, drops disabled model paths and removes the job", async () => {
    const { host, player, signal, request, event } = await fixture();
    const cfg = config();
    cfg.chain.speaker = { enabled: false, path: "/old", drive_db: 0, trim_db: 0, compensated: true };
    const job = player.exportWav(path, cfg, options, signal);
    const id = await request;
    expect(JSON.parse(new TextDecoder().decode(host.writeHostFile.mock.calls[0][1])).chain.speaker).toBeUndefined();
    host.removeHostPath.mockRejectedValueOnce(new Error("Worker has stopped"));
    event(id, "error", "Cannot apply calibration twice.");
    await expect(job).rejects.toThrow("Cannot apply calibration twice.");
    expect(host.readHostFile).not.toHaveBeenCalled();
    expect(host.removeHostPath).toHaveBeenCalledExactlyOnceWith(`/data/render/${id}`, true);
  });

  it("aborts during staging without delivering a command", async () => {
    const { host, player, abort, signal, send } = await fixture();
    const job = player.exportWav(path, config(), options, signal);
    abort.abort();
    await expect(job).rejects.toMatchObject({ name: "AbortError" });
    expect(host.removeHostPath).toHaveBeenCalledOnce();
    expect(send).not.toHaveBeenCalled();
  });

  it("cancels the right job and cleans up after the engine closes the file", async () => {
    const { host, player, abort, signal, request, send, event } = await fixture();
    const job = player.exportWav(path, config(), options, signal);
    const id = await request;
    event(id, "started");
    abort.abort();
    expect(send).toHaveBeenLastCalledWith({ cmd: "cancel_render", id });
    expect(host.removeHostPath).not.toHaveBeenCalled();
    event(id, "error", "Cancelled");
    await expect(job).rejects.toMatchObject({ name: "AbortError" });
    expect(host.readHostFile).not.toHaveBeenCalled();
    expect(host.removeHostPath).toHaveBeenCalledExactlyOnceWith(`/data/render/${id}`, true);
  });

  it("cleans up on detach and ignores a late reply", async () => {
    const { host, player, signal, request, event } = await fixture();
    const job = player.exportWav(path, config(), options, signal);
    const id = await request;
    player.detach("Engine restarted");
    event(id, "done");
    await expect(job).rejects.toThrow("Engine restarted");
    expect(host.readHostFile).not.toHaveBeenCalled();
    expect(host.removeHostPath).toHaveBeenCalledExactlyOnceWith(`/data/render/${id}`, true);
  });

  it("cleans up when staging fails or a WAV is truncated", async () => {
    const { host, player, signal, request, event } = await fixture();
    host.writeHostFile.mockRejectedValueOnce(new Error("Storage full"));
    await expect(player.exportWav(path, config(), options, signal)).rejects.toThrow("Storage full");
    host.readHostFile.mockResolvedValueOnce(output().subarray(0, 70));
    const job = player.exportWav(path, config(), options, signal);
    event(await request, "done");
    await expect(job).rejects.toThrow(/incomplete WAV/);
    expect(host.removeHostPath).toHaveBeenCalledTimes(2);
  });

  it("times out when the engine does not recognize the command", async () => {
    vi.useFakeTimers();
    const { host, player, signal, request, send } = await fixture();
    const job = player.exportWav(path, config(), options, signal);
    const id = await request;
    const failed = expect(job).rejects.toThrow(/did not start/);
    await vi.advanceTimersByTimeAsync(15000);
    await failed;
    expect(send).toHaveBeenLastCalledWith({ cmd: "cancel_render", id });
    expect(host.removeHostPath).toHaveBeenCalledOnce();
  });
});

it("updates the live mixer independently and freezes an isolated output for rendering", async () => {
  const { host, player, signal, request, event, send } = await fixture();
  const stems = { tier: "medium" as const, gains: [1, 1, 0, 1, 1, 1] };
  player.setStems(stems);
  expect(send).toHaveBeenLastCalledWith({ cmd: "stems", mix: stems });
  const cfg = config();
  cfg.chain.speaker = { enabled: true, path: "/old", drive_db: -1, trim_db: -2, compensated: true };
  const job = player.exportWav(path, cfg, { ...options, stems, stemIndex: 0 }, signal);
  stems.gains.fill(0);
  player.setStems(null);
  const id = await request;
  const settings = JSON.parse(new TextDecoder().decode(host.writeHostFile.mock.calls[0][1]));
  expect(settings).toMatchObject({ stems: { tier: "medium", gains: [1, 1, 0, 1, 1, 1] }, stem_index: 0 });
  event(id, "done");
  await job;
  await expect(player.exportWav(path, cfg, { ...options, stemIndex: 6 }, signal)).rejects.toThrow(/six stems/);
});

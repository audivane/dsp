// Fit protocol simulation for the standalone browser. The desktop asks the Rust worker.

import type { HarmonicsApproximation, HarmonicsConfig, HarmonicsDevice, HarmonicsFitPhase, HarmonicsFitStatus } from "../generated";
import { DaemonError, ErrorCode } from "../transport";
import { MOCK_HARMONICS_PRESETS, MOCK_HARMONICS_SYSTEMS } from "./mockHarmonics";
import { graphOrder } from "../../lib/harmonics/harmonicsDevices";
import { clone } from "./fixtures";

type Amplifier = Extract<HarmonicsDevice, { kind: "amplifier" }>;
type Complete = Extract<HarmonicsFitStatus, { state: "complete" }>;

function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, item) =>
    item && typeof item === "object" && !Array.isArray(item)
      ? Object.fromEntries(Object.keys(item).sort().map((key) => [key, item[key]]))
      : item,
  );
}

function fitInput(config: HarmonicsConfig, device: Amplifier) {
  const order = graphOrder(config) ?? [];
  const index = order.findIndex(({ id }) => id === device.id);
  const next = order[index + 1];
  if (!next || !device.circuit) return undefined;
  const series = config.edges.find((edge) => edge.from.device === device.id)?.series_ohm ?? 0;
  const { model, solver_rate = "standard", input_network } = device.circuit;
  return canonical([model, solver_rate, input_network ?? null, device.inputs[0], device.outputs[0].nominal_peak_v,
    device.channels.count, next.inputs[0].impedance, series, config.dc_block]);
}

const catalogue = MOCK_HARMONICS_SYSTEMS.flatMap(({ config }) =>
  config.devices.flatMap((device) => {
    if (device.kind !== "amplifier" || !device.circuit || !device.approximation?.circuit_fit) return [];
    return [{ key: fitInput(config, device), device, approximation: device.approximation }];
  }),
);
const catalogueFits = new Map(catalogue.map(({ key, approximation }) => [key, approximation]));

function source(config: HarmonicsConfig, device: Amplifier): string | undefined {
  const key = fitInput(config, device);
  if (!key) return undefined;
  const stock = catalogueFits.get(key)?.circuit_fit?.source_hash;
  if (stock) return stock;
  let hash = 0x811c9dc5;
  for (const c of key) hash = Math.imul(hash ^ c.charCodeAt(0), 0x01000193);
  return `mock-${(hash >>> 0).toString(16)}`;
}

export function mockFitSources(config: HarmonicsConfig): Record<string, string> {
  return Object.fromEntries(config.devices.flatMap((device) => {
    const hash = device.kind === "amplifier" && source(config, device);
    return hash ? [[device.id, hash]] : [];
  }));
}

const phases: HarmonicsFitPhase[] = ["reference", "loading", "parameters", "residuals"];
const phaseMs = 160;
const previewFit = "The browser preview uses an illustrative fit. Connect the engine to measure the circuit.";

type MockJob = {
  job: string;
  device: string;
  started: number;
  previous: string;
  complete: Complete;
};

export class MockHarmonicsFits {
  private current?: MockJob;
  private next = 1;

  start(config: HarmonicsConfig, id: string): string {
    const device = config.devices.find((node): node is Amplifier => node.id === id && node.kind === "amplifier");
    const hash = device && source(config, device);
    if (!hash || !device) throw new DaemonError(ErrorCode.INVALID_PARAMS, "The device has no connected circuit.");
    const stock = catalogueFits.get(fitInput(config, device));
    const speaker = device.outputs[0].level === "speaker";
    const seed = catalogue.find((entry) =>
      entry.device.circuit?.model.kind === device.circuit?.model.kind &&
      entry.device.outputs[0].level === device.outputs[0].level,
    )?.approximation;
    const approximation: HarmonicsApproximation = stock ? clone(stock) : {
      layers: clone(seed?.layers ?? [MOCK_HARMONICS_PRESETS[0].layer]),
      ...(speaker ? { output_network: clone(seed?.output_network ?? { nominal_ohm: 8 }) } : {}),
      circuit_fit: {
        source_hash: hash,
        gain: (seed?.circuit_fit?.gain ?? 1) * (0.98 + (parseInt(hash.slice(5), 16) % 101) / 2500),
        source_ohm: seed?.circuit_fit?.source_ohm ?? device.outputs[0].impedance_ohm,
        limitations: [previewFit],
        accuracy: { settled: false, reason: previewFit },
      },
    };
    const job = `mock-fit-${this.next++}`;
    this.current = { job, device: id, started: Date.now(), previous: canonical(device.approximation ?? null),
      complete: { state: "complete", approximation,
        residuals: { response_db: 0.12, h2_h5_db: 6.1, h2_h5_deg: 32, thd_db: 4.2, thd_trend_db: 2.4, harmonics_compared: 80 },
      },
    };
    return job;
  }

  cancel(id: string) {
    if (this.current?.job === id) this.current = undefined;
    return null;
  }

  poll(id: string): HarmonicsFitStatus {
    const job = this.lookup(id);
    const phase = phases[Math.floor((Date.now() - job.started) / phaseMs)];
    return phase ? { state: "running", phase } : clone(job.complete);
  }

  apply(config: HarmonicsConfig | null | undefined, id: string): HarmonicsConfig {
    const job = this.lookup(id);
    const status = this.poll(id);
    if (status.state !== "complete") throw new DaemonError(ErrorCode.BAD_STATE, "The fit is not complete.");
    const target = config?.devices.find((node): node is Amplifier => node.id === job.device && node.kind === "amplifier");
    if (!config || !target || source(config, target) !== status.approximation.circuit_fit?.source_hash ||
      canonical(target.approximation ?? null) !== job.previous) {
      throw new DaemonError(ErrorCode.BAD_STATE, "The circuit, its load, or its parametric model changed during the fit. Fit again to use the current settings.");
    }
    return { ...config, devices: config.devices.map((node) =>
      node === target ? { ...target, approximation: status.approximation } : node,
    ) };
  }

  private lookup(job: string): MockJob {
    if (this.current?.job !== job) throw new DaemonError(ErrorCode.INVALID_PARAMS, "Unknown Harmonics fit job.");
    return this.current;
  }
}

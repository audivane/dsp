import type {
  HarmonicsChannelSpan, HarmonicsConfig, HarmonicsDevice, HarmonicsEdge,
  HarmonicsInputJack, HarmonicsLayer, HarmonicsOutputJack, HarmonicsOutputNetwork, HarmonicsSectionTransfer,
  HarmonicsVolumePosition, LoadRef, OutputStage,
} from "../../api/generated";
import type { StockCircuitModel } from "./harmonicsCircuitAssembly";
import { DEFAULT_LOAD, loadName } from "./outputStage";

type DeviceIdentity = { id?: string; incomingOhm?: number };
export type Amplifier = Pick<Extract<HarmonicsDevice, { kind: "amplifier" }>, "kind" | "preset" | "import_revision" | "trim_db" | "input_gain_db" | "pot" | "active_model" | "circuit" | "approximation"> &
  DeviceIdentity & { input: Omit<HarmonicsInputJack, "impedance"> & { impedance_ohm: number }; output: HarmonicsOutputJack };

export function amplifierInputImpedance(device: Amplifier): number {
  const model = device.circuit?.model;
  return device.active_model === "circuit" && model?.kind === "ss_feedback"
    ? model.input_bias_ohm
    : device.input.impedance_ohm;
}
export type LoadBox = DeviceIdentity & { kind: "load_box"; load: LoadRef; inputPeak?: number; pad_db: number; output: HarmonicsOutputJack };
export type PathDevice = Amplifier | LoadBox;
type Termination = { kind: "line"; impedance_ohm: number } | { kind: "speaker"; load: LoadRef };

/** Editable chain derived from the live graph. Routing always follows the edges. */
export type HarmonicsPath = {
  enabled: boolean;
  dc_block: boolean;
  source: { peak_v: number; impedance_ohm: number };
  devices: PathDevice[];
  termination: Termination;
  terminalPeak: number;
  terminalTransfer: HarmonicsSectionTransfer;
  terminalOhm?: number;
  channels: HarmonicsChannelSpan;
};

export type LayerSettings = {
  layers: HarmonicsLayer[];
  dc_block: boolean;
  output_stage?: OutputStage;
};

export const DEFAULT_LINE_LOAD = 100_000;
export const DEFAULT_POWER_LOAD = { kind: "archetype", id: DEFAULT_LOAD } as const;
export const DEFAULT_SOURCE = { peak_v: 2 * Math.SQRT2, impedance_ohm: 0 };
const LINE_JACK = { level: "line", nominal_peak_v: DEFAULT_SOURCE.peak_v } as const;
const lineOutput = (): HarmonicsOutputJack => ({ ...LINE_JACK, id: "out", impedance_ohm: 0 });

export function blankPath(enabled: boolean): HarmonicsPath {
  return {
    enabled, dc_block: true, source: { ...DEFAULT_SOURCE }, devices: [],
    termination: { kind: "line", impedance_ohm: DEFAULT_LINE_LOAD },
    terminalPeak: DEFAULT_SOURCE.peak_v, terminalTransfer: { kind: "flat" },
    channels: { first: 0, count: 2 },
  };
}

export function graphOrder(config: HarmonicsConfig): HarmonicsDevice[] | undefined {
  const byId = new Map(config.devices.map((device) => [device.id, device]));
  let nextId: string | undefined = config.devices.find((device) => device.kind === "source")?.id;
  const ordered: HarmonicsDevice[] = [];
  const seen = new Set<string>();
  if (config.edges.length !== config.devices.length - 1) return;
  while (nextId && !seen.has(nextId)) {
    const node = byId.get(nextId);
    if (!node || node.kind === "crossover") return;
    if (node.inputs.length !== (node.kind === "source" ? 0 : 1) || node.outputs.length !== (node.kind === "load" ? 0 : 1)) return;
    ordered.push(node);
    seen.add(node.id);
    if (node.kind === "load") break;
    const output = node.outputs[0];
    const outgoing = config.edges.filter((edge) => edge.from.device === node.id && edge.from.jack === output.id);
    if (outgoing.length !== 1) return;
    const { device, jack } = outgoing[0].to;
    const next = byId.get(device)?.inputs[0];
    if (!next || next.id !== jack || next.level !== output.level) return;
    nextId = device;
  }
  if (ordered.length !== config.devices.length || ordered.at(-1)?.kind !== "load") return;
  return ordered;
}

export function pathFromConfig(config: HarmonicsConfig): HarmonicsPath | undefined {
  const ordered = graphOrder(config);
  if (!ordered) return;
  const source = ordered[0];
  if (ordered.some(({ channels }) => channels.count !== source.channels.count || channels.first !== source.channels.first)) return;
  const terminal = ordered.at(-1);
  if (terminal?.kind !== "load" || terminal.sections.length !== 1) return;
  const devices: PathDevice[] = [];
  const incoming = (id: string) => config.edges.find((edge) => edge.to.device === id)?.series_ohm;
  for (const node of ordered.slice(1, -1)) {
    const [input] = node.inputs;
    const [output] = node.outputs;
    if (node.kind === "load_box") {
      devices.push({ kind: "load_box", id: node.id, incomingOhm: incoming(node.id), load: input.impedance,
        inputPeak: input.nominal_peak_v, pad_db: node.pad_db, output });
    } else if (node.kind === "amplifier" && input.impedance.kind === "resistor") {
      const { inputs: _inputs, outputs: _outputs, channels: _channels, ...amp } = node;
      const { impedance, ...jack } = input;
      devices.push({ ...amp, incomingOhm: incoming(node.id), input: { ...jack, impedance_ohm: impedance.ohm }, output });
    } else return;
  }
  const input = terminal.inputs[0];
  const termination: Termination = input.level === "speaker" ? { kind: "speaker", load: input.impedance }
    : { kind: "line", impedance_ohm: input.impedance.kind === "resistor" ? input.impedance.ohm : DEFAULT_LINE_LOAD };
  return {
    enabled: config.enabled, dc_block: config.dc_block, devices, termination,
    channels: source.channels, terminalOhm: incoming(terminal.id), terminalPeak: input.nominal_peak_v,
    terminalTransfer: terminal.sections[0].transfer,
    source: { peak_v: source.outputs[0].nominal_peak_v, impedance_ohm: source.outputs[0].impedance_ohm },
  };
}

const fixedIds = ["source", "load"];

export function deviceIdProblem(devices: HarmonicsPath["devices"], index: number, id: string): string | undefined {
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(id)) return "Use 1 to 64 ASCII letters, digits, underscores or hyphens.";
  if (fixedIds.includes(id) || devices.some((device, at) => at !== index && device.id === id)) return "This device ID is already in use.";
}

/** A recording device (tape): an amplifier with no circuit whose approximation has a hysteresis layer. It plays before the Source and the volume, and only in the Recording slot (right after the Source). */
export function isRecording(device: Pick<HarmonicsDevice, "kind"> & Partial<Pick<Amplifier, "circuit" | "approximation">>): boolean {
  return device.kind === "amplifier" && !device.circuit && !!device.approximation?.layers.some((layer) => layer.kind === "hysteresis");
}

/**
 * The config of an edited path. Everything the path does not hold (the
 * volume position, amp protection, the gain switch) is kept from `previous`;
 * a volume position on a device the path no longer has falls back to digital.
 */
export function configFromPath(path: HarmonicsPath, previous?: HarmonicsConfig): HarmonicsConfig {
  const { channels, termination } = path;
  const used = new Set([...fixedIds, ...path.devices.flatMap(({ id }) => id ? [id] : [])]);
  let nextId = 1;
  const deviceId = () => {
    while (used.has(`device-${nextId}`)) nextId += 1;
    return `device-${nextId++}`;
  };
  const rows: { node: HarmonicsDevice; incomingOhm?: number }[] = path.devices.map(({ id: current, incomingOhm, ...device }) => {
    const id = current ?? deviceId();
    const outputs = [{ ...device.output, id: "out" }];
    if (device.kind === "load_box") {
      return { incomingOhm, node: {
        id, channels, outputs, kind: "load_box", pad_db: device.pad_db,
        inputs: [{ id: "in", level: "speaker", impedance: device.load, nominal_peak_v: device.inputPeak ?? DEFAULT_SOURCE.peak_v }],
      } };
    }
    const { input, output: _out, ...amp } = device;
    const { impedance_ohm, ...jack } = input;
    return { incomingOhm, node: { ...amp, id, channels, outputs,
      inputs: [{ ...jack, id: "in", impedance: { kind: "resistor", ohm: impedance_ohm } }] } };
  });
  rows.unshift({ node: { id: "source", kind: "source", channels, inputs: [], outputs: [{
    ...lineOutput(), nominal_peak_v: path.source.peak_v, impedance_ohm: path.source.impedance_ohm,
  }] } });
  rows.push({ incomingOhm: path.terminalOhm, node: {
    id: "load", kind: "load", channels, outputs: [], inputs: [{
      id: "in", nominal_peak_v: path.terminalPeak, level: termination.kind,
      impedance: termination.kind === "speaker" ? termination.load : { kind: "resistor", ohm: termination.impedance_ohm },
    }], sections: [{ input: "in", transfer: path.terminalTransfer }],
  } });
  const devices = rows.map(({ node }) => node);
  const edges = rows.slice(1).map(({ node, incomingOhm }, index): HarmonicsEdge => ({
    from: { device: devices[index].id, jack: devices[index].outputs[0].id },
    to: { device: node.id, jack: node.inputs[0].id },
    ...(incomingOhm === undefined ? {} : { series_ohm: incomingOhm }),
  }));
  const { devices: _d, edges: _e, enabled: _en, dc_block: _dc, volume_position, ...kept } = previous ?? ({} as Partial<HarmonicsConfig>);
  void _d; void _e; void _en; void _dc;
  const position = volume_position?.kind === "device" && !devices.some((d) => d.id === volume_position.device && d.kind === "amplifier" && !isRecording(d))
    ? undefined : volume_position;
  return {
    ...kept, enabled: path.enabled, dc_block: path.dc_block, devices, edges,
    ...(position && position.kind !== "digital" ? { volume_position: position } : {}),
  };
}

/** `config` with path device `index` renamed to `id`: a volume position on that device follows it. */
export function renamePathDevice(config: HarmonicsConfig, index: number, id: string): HarmonicsConfig {
  const path = pathFromConfig(config);
  const device = path?.devices[index];
  if (!path || !device) return config;
  const devices = path.devices.map((current, at) => at === index ? { ...current, id } : current);
  const position = config.volume_position;
  const previous = position?.kind === "device" && device.id !== undefined && position.device === device.id
    ? { ...config, volume_position: { kind: "device" as const, device: id } } : config;
  return configFromPath({ ...path, devices }, previous);
}

export function blankHarmonics(enabled: boolean): HarmonicsConfig {
  return configFromPath(blankPath(enabled));
}

/** A stock circuit's output level. A custom circuit's is its output jack's. */
export function circuitLevel(model: StockCircuitModel): "line" | "speaker" {
  return model.kind === "line_stage" && model.load.kind === "resistor" ? "line" : "speaker";
}

export function newAmplifier(level: "line" | "speaker"): Amplifier {
  return {
    kind: "amplifier",
    input: { ...LINE_JACK, id: "in", impedance_ohm: DEFAULT_LINE_LOAD },
    output: { ...lineOutput(), level, impedance_ohm: level === "line" ? 0 : 0.1 },
    active_model: "approximation",
  };
}

export function fittedDevice(level: "line" | "speaker", layer: HarmonicsLayer): Amplifier {
  return {
    ...newAmplifier(level),
    approximation: { layers: [layer], ...(level === "speaker" ? { output_network: { nominal_ohm: 8 } } : {}) },
  };
}

/** The input gain the device plays at, dB: its approximation's own while that plays. */
export function playingInputGainDb(device: Amplifier): number {
  const own = device.active_model === "approximation" ? device.approximation?.input_gain_db : undefined;
  return own ?? device.input_gain_db ?? 0;
}

export function withPlayingInputGainDb<T extends Amplifier | Extract<HarmonicsDevice, { kind: "amplifier" }>>(device: T, db: number): T {
  if (!Number.isFinite(db) || db < -60 || db > 40 || isRecording(device)) return device;
  if (device.active_model === "approximation" && device.approximation?.input_gain_db != null) {
    return { ...device, approximation: { ...device.approximation, input_gain_db: db } };
  }
  return { ...device, input_gain_db: db };
}

export function newLoadBox(): LoadBox {
  return { kind: "load_box", load: { kind: "resistor", ohm: 8 }, pad_db: 20, output: lineOutput() };
}

export function terminalLoad(devices: readonly PathDevice[], current: Termination): Termination {
  const level = devices.at(-1)?.output.level ?? "line";
  if (current.kind === level) return current;
  return level === "line" ? { kind: "line", impedance_ohm: DEFAULT_LINE_LOAD } : { kind: "speaker", load: DEFAULT_POWER_LOAD };
}

/**
 * The index of the device the volume's knob sits right before (a pot before
 * the first device after the Recording slot, or the chosen device's own
 * pot); undefined for a digital volume or one after the path. A knob
 * between two circuits separates them.
 */
export function knobIndex(devices: readonly PathDevice[], position: HarmonicsVolumePosition | undefined): number | undefined {
  if (position?.kind === "pot") {
    const first = devices.findIndex((device) => !(device.kind === "amplifier" && isRecording(device)));
    return first < 0 ? undefined : first;
  }
  if (position?.kind === "device") {
    const at = devices.findIndex((device) => device.id === position.device);
    return at < 0 ? undefined : at;
  }
}

export function canCouple(devices: readonly PathDevice[], from: number, knob?: number): boolean {
  const line = devices[from];
  const power = devices[from + 1];
  if (line?.kind !== "amplifier" || power?.kind !== "amplifier" || knob === from + 1 || power.incomingOhm) return false;
  if (line.active_model !== "circuit" || power.active_model !== "circuit") return false;
  // Match Path::split_before. A loaded pot and a gain stage both split the
  // solver, even when their dB values sum to zero.
  if ((power.trim_db ?? 0) !== 0 || playingInputGainDb(power) !== 0) return false;
  const a = line.circuit?.model;
  const b = power.circuit?.model;
  if (a?.kind !== "line_stage" || a.follower || a.supply.kind !== "regulated" || a.load.kind !== "resistor") return false;
  return b?.kind === "se_triode" && b.supply.kind === "regulated" ||
    b?.kind === "mosfet_follower" && b.supply.regulated && b.output_coupling === "servo";
}

export function replacePathDevice(devices: readonly PathDevice[], index: number, device: PathDevice) {
  return devices.map((current, at) => at === index ? device : current);
}

export function coupledIndex(devices: readonly PathDevice[], index: number, position: HarmonicsVolumePosition | undefined): number {
  const knob = knobIndex(devices, position);
  return canCouple(devices, index - 1, knob) ? index - 1
    : canCouple(devices, index, knob) ? index + 1 : -1;
}

export function restoreDevice(path: HarmonicsPath, index: number, original: PathDevice, position: HarmonicsVolumePosition | undefined): PathDevice {
  const { id, incomingOhm } = path.devices[index];
  const restored = { ...original, id, incomingOhm };
  if (restored.kind !== "amplifier" || !restored.circuit) return restored;
  const devices = replacePathDevice(path.devices, index, restored);
  const partner = devices[coupledIndex(devices, index, position)];
  if (partner?.kind !== "amplifier") return restored;
  // The two circuits share a solver. Keep its current rate while restoring parts.
  const { solver_rate: _rate, ...circuit } = restored.circuit;
  const rate = partner.circuit?.solver_rate;
  return { ...restored, circuit: rate === undefined ? circuit : { ...circuit, solver_rate: rate } };
}

export function movePathDevice(devices: readonly PathDevice[], from: number, to: number): PathDevice[] {
  const copy = [...devices];
  const [device] = copy.splice(from, 1);
  copy.splice(to, 0, device);
  return copy;
}

/** A device id not in use (the path's own scheme). */
export function freshId(devices: readonly PathDevice[]): string {
  const used = new Set([...fixedIds, ...devices.flatMap(({ id }) => id ? [id] : [])]);
  let n = 1;
  while (used.has(`device-${n}`)) n += 1;
  return `device-${n}`;
}

/** `knob`: [`knobIndex`]. */
export function wiringProblem(devices: readonly PathDevice[], knob?: number): string | undefined {
  if (devices.length > 13) return "This solver supports up to 13 devices between the source and the load.";
  let level: "line" | "speaker" = "line";
  let played = false;
  for (const [index, device] of devices.entries()) {
    if (device.kind === "amplifier" && isRecording(device)) {
      if (played) return "A recording device (tape) can only sit in the Recording slot, right after the Source.";
    } else {
      played = true;
    }
    if (device.kind === "load_box") {
      if (level !== "speaker") return "A load box needs a speaker or headphone output.";
    } else {
      if (level !== "line") return "Insert a load box with a pad before connecting a power output to a line input.";
      if (device.active_model === "circuit" && !device.circuit) return "Build the circuit before selecting it.";
      if (device.active_model === "approximation" && !device.approximation) return "Add a curve component to the parametric model.";
      if (device.circuit && device.circuit.model.kind !== "custom" && circuitLevel(device.circuit.model) !== device.output.level) return "The circuit and output jack must have the same level.";
      if (device.approximation?.layers.some((layer) => layer.kind === "flux" && layer.follow_output) && !device.approximation.output_network) {
        return "A linked transformer core needs an output network.";
      }
      if (device.approximation && (device.output.level === "speaker") !== !!device.approximation.output_network) {
        return device.output.level === "speaker" ? "A parametric power stage requires one output network." : "A parametric line stage uses the next jack as its load.";
      }
    }
    if (device.incomingOhm && level !== "line") return "Series resistance is available on line-level connections.";
    if (canCouple(devices, index - 1, knob)) {
      const previous = devices[index - 1] as Amplifier;
      if ((previous.circuit?.solver_rate ?? "standard") !== ((device as Amplifier).circuit?.solver_rate ?? "standard")) {
        return "Coupled circuits need the same solver rate. Choose the second one's pot as the volume to set their rates separately.";
      }
    }
    level = device.output.level;
  }
}

export function finalLoadName(load: Termination): string {
  return load.kind === "line" ? `${load.impedance_ohm.toLocaleString("en-US")} Ω line termination` : loadName(load.load);
}

export function activeLayers(config: HarmonicsConfig): HarmonicsLayer[] {
  return (graphOrder(config) ?? []).flatMap((device) =>
    device.kind === "amplifier" && device.active_model === "approximation" ? device.approximation?.layers ?? [] : []);
}

export function networkStage(network: HarmonicsOutputNetwork, source_ohm: number): OutputStage {
  return { ...network, enabled: true, source_ohm };
}

export function stageNetwork(stage: OutputStage): HarmonicsOutputNetwork {
  const { enabled: _enabled, source_ohm: _source, load: _load, ...network } = stage;
  return network;
}

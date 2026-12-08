// The Harmonics signal path: one strip in signal order (Recording, the
// virtual DAC, preamps, the power amp, the load) with the volume shown where
// it sits, and a wide panel below for the selected slot, its parts in
// columns. All edits go through the path model (harmonicsDevices.ts).

import { Fragment, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type {
  AmpGain, AmpProtection, CircuitModel, HarmonicsPotTaper, CircuitPreset, CircuitSolverRate, HarmonicsConfig,
  HarmonicsLayer, HarmonicsPreset, HarmonicsVolumePosition, LoadRef, SeInputNetwork,
} from "../api/generated";
import { Knob, Plus } from "../components/Icons";
import { FineSlider } from "../components/FineSlider";
import { NumberInput } from "../components/NumberInput";
import { InlineError } from "../components/StageParts";
import { Seg } from "../components/Seg";
import { harmonicsDeviceName } from "../lib/effects";
import { fmtDb } from "../lib/format";
import { volumeTaper } from "../lib/taper";
import {
  circuitFamilies, circuitFieldProblem, coupledInputCapacitance, coupledInputFields, electrodeFields, referenceCircuitDevice,
  type CircuitFamily, type CircuitField as Field,
} from "../lib/harmonicsCircuitAssembly";
import {
  amplifierInputImpedance, canCouple, circuitLevel, configFromPath, DEFAULT_LINE_LOAD, deviceIdProblem, finalLoadName, networkStage, newAmplifier,
  knobIndex, pathFromConfig, playingInputGainDb, renamePathDevice, stageNetwork, terminalLoad, wiringProblem, withEdgeGain, type Amplifier, type HarmonicsPath,
} from "../lib/harmonicsDevices";
import { fitterLoadName, loadGroups, loadName, loadPreset, validateOutputStage } from "../lib/outputStage";
import {
  clipPointText, driveFollows, positionText, potDevices, potOf, potPosition, POT_OHM_MAX, POT_OHM_MIN, ROLE_NAME, slotRole, stripGroups,
  volumePosition, withDevicePot, withVolumePosition, type Pot, type SlotRole,
} from "../lib/signalPath";
import { store, useApp } from "../store/store";
import type { AppState } from "../store/types";
import { ApproximationHeader, ApproximationPicker, fitRowTitle, HarmonicsApproximation, manuallyEdited, VOLUME_CHECK_HINT, volumeChecks } from "./HarmonicsApproximation";
import { CircuitFitAccuracy, CircuitFitControls, fitStale, useCircuitFit } from "./HarmonicsCircuitFit";
import { rateForCircuit, SolverRateRow } from "./HarmonicsCircuit";
import { CircuitField, HarmonicsCircuitAssembly } from "./HarmonicsCircuitAssembly";
import type { Edit } from "./HarmonicsEdit";
import { HarmonicsNumber } from "./HarmonicsNumber";
import { Row } from "./HarmonicsCircuitParts";
import { fmtCircuitResistor, fmtOhm as fmtNominal, LoadPicker, useImportCurve } from "./HarmonicsOutputStage";
import { HarmonicsPicker, pickerMatches } from "./HarmonicsPickers";
import { HarmonicsStageOverlap } from "./HarmonicsStageOverlap";

type Device = HarmonicsPath["devices"][number];
type Mode = "drag" | "commit";

/** The selected slot: a fixed one, a device by id, or an empty slot to fill. */
export type Sel = "source" | "volume" | "load" | `dev:${string}` | "add:rec" | "add:pre" | "add:power";

const TRIM_MIN_DB = -60;
const defaultInput: SeInputNetwork = { source_ohm: 1000, cap_uf: 1, leak_kohm: 100 };

// ---------------------------------------------------------------- device helpers

function withCircuit(device: Amplifier, model: CircuitModel): Amplifier {
  const level = circuitLevel(model);
  const output = device.approximation ? device.output : { ...device.output, level };
  const circuit = { ...device.circuit, model };
  if (!device.circuit) {
    const rate = referenceCircuitDevice(model.kind, level === "speaker").circuit.solver_rate;
    if (rate) circuit.solver_rate = rate;
  }
  if (circuit.solver_rate) circuit.solver_rate = rateForCircuit(model.kind, circuit.solver_rate);
  return { ...device, output, circuit };
}

function circuitDevice(model: CircuitModel): Amplifier {
  const level = circuitLevel(model);
  const reference = referenceCircuitDevice(model.kind, level === "speaker");
  const { impedance, ...input } = reference.inputs[0];
  return {
    ...withCircuit(newAmplifier(level), model), active_model: "circuit",
    circuit: { model, ...(reference.circuit.solver_rate ? { solver_rate: reference.circuit.solver_rate } : {}) },
    input: { ...input, impedance_ohm: impedance.kind === "resistor" ? impedance.ohm : DEFAULT_LINE_LOAD },
    output: { ...reference.outputs[0] },
  };
}

function fittedDevice(level: "line" | "speaker", layer: HarmonicsLayer): Amplifier {
  return {
    ...newAmplifier(level),
    approximation: { layers: [layer], ...(level === "speaker" ? { output_network: { nominal_ohm: 8 } } : {}) },
  };
}

function withDevice(devices: readonly Device[], index: number, device: Device) {
  return devices.map((current, at) => at === index ? device : current);
}

function coupledIndex(devices: readonly Device[], index: number, position: HarmonicsVolumePosition | undefined): number {
  const knob = knobIndex(devices, position);
  return canCouple(devices, index - 1, knob) ? index - 1
    : canCouple(devices, index, knob) ? index + 1 : -1;
}

function restoreDevice(path: HarmonicsPath, index: number, original: Device, position: HarmonicsVolumePosition | undefined): Device {
  const { id, incomingOhm } = path.devices[index];
  const restored = { ...original, id, incomingOhm };
  if (restored.kind !== "amplifier" || !restored.circuit) return restored;
  const devices = withDevice(path.devices, index, restored);
  const partner = devices[coupledIndex(devices, index, position)];
  if (partner?.kind !== "amplifier") return restored;
  // The two circuits share a solver. Keep its current rate while restoring parts.
  const { solver_rate: _rate, ...circuit } = restored.circuit;
  const rate = partner.circuit?.solver_rate;
  return { ...restored, circuit: rate === undefined ? circuit : { ...circuit, solver_rate: rate } };
}

function moved(devices: readonly Device[], from: number, to: number): Device[] {
  const copy = [...devices];
  const [device] = copy.splice(from, 1);
  copy.splice(to, 0, device);
  return copy;
}

/** A device id not in use (the path's own scheme). */
function freshId(devices: readonly Device[]): string {
  const used = new Set(["source", "load", ...devices.flatMap(({ id }) => id ? [id] : [])]);
  let n = 1;
  while (used.has(`device-${n}`)) n += 1;
  return `device-${n}`;
}

/** Where the amp's Gain switch and protection show: the power amp, else the last gain device. */
function ampIndex(path: HarmonicsPath): number {
  const roles = path.devices.map(slotRole);
  const power = roles.lastIndexOf("power");
  return power >= 0 ? power : roles.lastIndexOf("preamp");
}

function loadTitle(path: HarmonicsPath): string {
  const t = path.termination;
  if (t.kind === "line") return `Line input, ${fmtCircuitResistor(t.impedance_ohm)}`;
  return loadName(t.load);
}

function loadFacts(path: HarmonicsPath): string {
  const t = path.termination;
  if (t.kind === "line") return "Line level";
  if (t.load.kind === "resistor") return "Same at every frequency";
  if (t.load.kind === "curve") return `Imported, ${t.load.points.length} points`;
  const p = loadPreset(t.load.id);
  return p ? `${fmtNominal(p.nominal_ohm)} nominal` : "";
}

// ---------------------------------------------------------------- the editor

export function SignalPath({ stage, path, origin, reidentify, presets, circuitPresets, solverRateHz, disabled, edit, end, sel, setSel, systemName, edited, clipDb, fromDb, measured }: {
  stage: HarmonicsConfig;
  path: HarmonicsPath;
  origin: AppState["harmonicsEditorOrigin"];
  reidentify: (original: string, id: string | null) => void;
  presets: HarmonicsPreset[] | null;
  circuitPresets: readonly CircuitPreset[];
  solverRateHz?: number;
  disabled: boolean;
  edit: Edit;
  end: () => void;
  sel: Sel;
  setSel: (sel: Sel) => void;
  systemName: string;
  edited: boolean;
  clipDb: number | null | undefined;
  fromDb: number | null | undefined;
  measured: boolean;
}) {
  const [error, setError] = useState<string>();
  const [resetVersion, setResetVersion] = useState(0);
  // Clicking the selected slot again folds its panel away; another slot opens it.
  const [collapsed, setCollapsed] = useState(false);
  const choose = (next: Sel) => {
    setCollapsed(false);
    setSel(next);
  };
  const toggle = (key: Sel) => (key === sel && !collapsed ? setCollapsed(true) : choose(key));
  const isOpen = (key: Sel) => key === sel && !collapsed;
  const circuitFit = useCircuitFit(stage);
  const originalConfig = origin?.config;
  const originDevices = useMemo(() => originalConfig ? pathFromConfig(originalConfig)?.devices : undefined, [originalConfig]);
  const { devices } = path;
  const layers = presets ?? [];
  const names = devices.map((device) => harmonicsDeviceName(device, layers, circuitPresets));
  const position = volumePosition(stage);
  const groups = stripGroups(path);

  const editPath = (change: (path: HarmonicsPath) => HarmonicsPath, mode?: Mode) => edit((current) => {
    const path = pathFromConfig(current);
    if (!path) return current;
    const next = change(path);
    if (next.termination.kind === "speaker" && next.terminalOhm) return current;
    return wiringProblem(next.devices, knobIndex(next.devices, current.volume_position)) ? current : configFromPath(next, current);
  }, mode);
  const updateAt = (index: number, fn: (device: Device) => Device, mode?: Mode) =>
    editPath((current) => {
      const devices = withDevice(current.devices, index, fn(current.devices[index]));
      return { ...current, devices, termination: terminalLoad(devices, current.termination) };
    }, mode);
  const setRateAt = (index: number, rate: CircuitSolverRate) => editPath((current) => {
    const coupled = coupledIndex(current.devices, index, stage.volume_position);
    const devices = current.devices.map((device, at) => {
      if ((at !== index && at !== coupled) || device.kind !== "amplifier" || !device.circuit) return device;
      const { solver_rate: _rate, ...rest } = device.circuit;
      const own = rateForCircuit(device.circuit.model.kind, rate);
      return { ...device, circuit: own === "standard" ? rest : { ...rest, solver_rate: own } };
    });
    return { ...current, devices };
  });
  /** Why a device list cannot play with the volume where it is (a knob between coupled circuits separates them). */
  const knobProblem = (next: readonly Device[], at: HarmonicsVolumePosition | undefined = stage.volume_position) => wiringProblem(next, knobIndex(next, at));
  const routeProblem = (next: Device[]) => knobProblem(next) ??
    (next.at(-1)?.output.level === "speaker" && path.terminalOhm ? "Remove the final line resistor before connecting a speaker load." : undefined);
  const applyOrder = (next: Device[]) => {
    const problem = routeProblem(next);
    setError(problem);
    if (problem) return false;
    editPath((current) => ({ ...current, devices: next, termination: terminalLoad(next, current.termination) }));
    return true;
  };
  /** Insert a device at `at`, keeping a coupled neighbour's solver rate, and select it. */
  const insertAt = (at: number, device: Device) => {
    const placed = { ...device, id: freshId(devices) };
    let next = [...devices.slice(0, at), placed, ...devices.slice(at)];
    const adjacent = next[coupledIndex(next, at, stage.volume_position)];
    if (placed.kind === "amplifier" && placed.circuit && adjacent?.kind === "amplifier") {
      const solver_rate = adjacent.circuit?.solver_rate;
      next = withDevice(next, at, { ...placed, circuit: { ...placed.circuit, ...(solver_rate ? { solver_rate } : {}) } });
    }
    if (applyOrder(next)) choose(`dev:${placed.id}`);
  };
  // Moving the knob between two coupled circuits separates them: refuse a move that leaves the path unplayable.
  const setPosition = (next: HarmonicsVolumePosition) => {
    const problem = knobProblem(devices, next);
    setError(problem);
    if (!problem) edit((c) => withVolumePosition(c, next));
  };

  // ------------------------------------------------------------ strip
  const volumeSelected = isOpen("volume");
  const volDb = useApp((s) => s.status?.volume?.volume_db ?? null);
  const volText = volDb === null ? "-" : fmtDb(volDb, 1);
  const volumeNode = (compact = false) => (
    <button type="button" className={"vnode" + (compact ? " compact" : "")} aria-pressed={volumeSelected} onClick={() => toggle("volume")}
      title={`Volume: ${positionText(position).toLowerCase()}. Select to move it.`}>
      <Knob className="knob" />
      {!compact && <span className="vl">Volume</span>}
      {!compact && <span className="vv mono">{volText}</span>}
    </button>
  );
  // Every place the volume can go keeps its room in the strip, shown or not, so selecting a slot never moves the boxes.
  const spot = (to: HarmonicsVolumePosition, title: string) => volumeSelected ? (
    <button type="button" className="vspot" title={title} aria-label={title} disabled={disabled} onClick={() => setPosition(to)}>
      <Knob className="knob" />
    </button>
  ) : <span className="vspot idle" aria-hidden="true" />;
  // An empty place on the strip reads as wire; the one after the load (nothing follows it) stays blank.
  const afterIdle = position.kind !== "after_harmonics" && !volumeSelected;
  const socket = (kind: "digital" | "pot" | "after_harmonics", title: string): ReactNode =>
    position.kind === kind ? volumeNode() : spot({ kind }, title);

  const ampAt = ampIndex(path);
  const factsOf = (index: number): { text: string; tone?: "vol" | "flag" }[] => {
    const device = devices[index];
    if (device.kind === "load_box") return [{ text: `Pad ${fmtDb(-device.pad_db, 0)} dB` }];
    const role = slotRole(device);
    const facts: { text: string; tone?: "vol" | "flag" }[] = [{
      text: device.active_model === "circuit" ? `Circuit, ${({ auto: "Auto", low: "Low", standard: "Standard", high: "High", highest: "Highest", output: "at output rate" } as const)[device.circuit?.solver_rate ?? "standard"]}` : "Approximation",
    }];
    if (role === "recording") {
      facts.push({ text: "Fixed drive" });
      return facts;
    }
    const extra: string[] = [];
    if (index === ampAt && stage.amp_gain && stage.amp_gain !== "unity") extra.push(`Gain ${stage.amp_gain === "plus3" ? "+3" : "+6"} dB`);
    if (index === ampAt && stage.amp_protection === "limiter") extra.push("Limiter");
    const isVolume = position.kind === "device" && position.device === device.id;
    if (!isVolume && device.trim_db) extra.push(`Trim ${fmtDb(device.trim_db, 1)} dB`);
    if (extra.length) facts.push({ text: extra.join(", ") });
    if (isVolume) facts.push({ text: `Volume pot, ${volText} dB`, tone: "vol" });
    return facts;
  };
  const slot = (index: number) => {
    const device = devices[index];
    const role = slotRole(device);
    const key: Sel = `dev:${device.id}`;
    const isVolume = position.kind === "device" && position.device === device.id;
    const canPot = (role === "preamp" || role === "power") && !!device.id;
    const pot = isVolume ? volumeNode(true) : canPot
      ? spot({ kind: "device", device: device.id! }, `Use the ${names[index]}'s own pot as the volume`) : null;
    return (
      <div className={"sp-slot-wrap" + (pot ? " with-pot" : "")}>
        {pot && <span className="pot-in">{pot}</span>}
        <button type="button" className={"sp-slot" + (pot ? " has-pot" : "")} aria-pressed={isOpen(key)} onClick={() => toggle(key)}
          data-slot-role={role}>
          <span className="role">{ROLE_NAME[role]}</span>
          <span className="name">{names[index]}</span>
          {factsOf(index).map((f, i) => <span key={i} className={"facts" + (f.tone ? " " + f.tone : "")}>{f.text}</span>)}
        </button>
      </div>
    );
  };
  const empty = (key: Sel, label: string, what?: string, title?: string) => (
    <button type="button" className={"sp-slot empty" + (what ? "" : " small")} aria-pressed={isOpen(key)} title={title ?? `Add a ${label.toLowerCase()}`}
      aria-label={title ?? `Add a ${label.toLowerCase()}`} disabled={disabled} onClick={() => toggle(key)}>
      <span className="plus"><Plus />{what ? label : null}</span>
      {what && <span className="what">{what}</span>}
    </button>
  );

  type Item = { kind: string; node: ReactNode; w: string; foot?: string };
  const items: Item[] = [];
  const wire = (digital = false) => items.push({ kind: "wire", node: <div className={"wire" + (digital ? " digital" : "")} />, w: "minmax(var(--wmin), 36px)" });
  const SLOT_W = "minmax(var(--smin), 1fr)";
  const SOCK_W = "var(--sock)";
  for (const index of groups.recording) {
    items.push({ kind: "rec", node: slot(index), w: SLOT_W });
    wire();
  }
  items.push({ kind: "addrec", node: groups.recording.length ? empty("add:rec", "Recording", undefined, "Add another recording device")
    : empty("add:rec", "Recording", "tape, optional", "Add a recording device (tape): part of the record, at a fixed drive"), w: "auto" });
  wire();
  items.push({ kind: "sock", node: socket("digital", "Digital volume before Harmonics"), w: SOCK_W });
  wire(true);
  items.push({ kind: "source", node: (
    <button type="button" className="sp-slot" aria-pressed={isOpen("source")} onClick={() => toggle("source")} data-slot-role="source">
      <span className="role">Source (DAC)</span>
      <span className="name">Virtual DAC</span>
      <span className="facts">{path.source.peak_v.toFixed(2)} V peak, {fmtCircuitResistor(path.source.impedance_ohm)}</span>
    </button>
  ), w: SLOT_W });
  wire();
  items.push({ kind: "sock", node: socket("pot", "A passive pot before the first gain device"), w: SOCK_W });
  wire();
  groups.chain.forEach((index) => {
    if (index === groups.addPreAt) {
      items.push({ kind: "addpre", node: groups.chain.some((i) => slotRole(devices[i]) === "preamp") ? empty("add:pre", "Preamp", undefined, "Add another preamp")
        : empty("add:pre", "Preamp", "optional", "Add a preamp or line stage"), w: "auto" });
      wire();
    }
    const role = slotRole(devices[index]);
    items.push({ kind: role, node: slot(index), w: role === "power" ? "minmax(calc(var(--smin) + 16px), 1.3fr)" : SLOT_W });
    wire();
  });
  if (groups.addPreAt === devices.length) {
    items.push({ kind: "addpre", node: groups.chain.length ? empty("add:pre", "Preamp", undefined, "Add another preamp or line stage")
      : empty("add:pre", "Preamp", "optional", "Add a preamp or line stage"), w: "auto" });
    wire();
  }
  if (!groups.hasPower) {
    items.push({ kind: "addpower", node: empty("add:power", "Power amp", "optional", "Add a power or headphone amp"), w: "auto" });
    wire();
  }
  items.push({ kind: "load", node: (
    <button type="button" className="sp-slot load" aria-pressed={isOpen("load")} onClick={() => toggle("load")} data-slot-role="load">
      <span className="role">Load</span>
      <span className="name">{loadTitle(path)}</span>
      <span className="facts">{loadFacts(path)}</span>
    </button>
  ), w: "minmax(calc(var(--smin) + 24px), 1.2fr)" });
  items.push({ kind: "wire", node: <div className={"wire digital" + (afterIdle ? " idle" : "")} />, w: "minmax(var(--wmin), 36px)" });
  items.push({ kind: "sock", node: socket("after_harmonics", "Volume after Harmonics"), w: SOCK_W });
  const col = (kind: string) => items.findIndex((x) => x.kind === kind) + 1;
  const loadCol = col("load");
  const sysEnd = loadCol - 1;

  // Keep the selected slot in view when the strip scrolls sideways.
  const scroller = useRef<HTMLDivElement>(null);
  const [fade, setFade] = useState({ l: false, r: false });
  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const update = () => setFade({ l: el.scrollLeft > 2, r: el.scrollLeft + el.clientWidth < el.scrollWidth - 2 });
    update();
    el.addEventListener("scroll", update, { passive: true });
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => {
      el.removeEventListener("scroll", update);
      ro.disconnect();
    };
  }, []);
  useEffect(() => {
    scroller.current?.querySelector<HTMLElement>('.sp-grid [aria-pressed="true"]')?.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [sel]);

  const strip = (
    <div ref={scroller} className={"sp-scroll" + (fade.l ? " more-l" : "") + (fade.r ? " more-r" : "")}>
      <div className="sp-grid" role="group" aria-label="Signal path" style={{ gridTemplateColumns: items.map((x) => x.w).join(" ") }}>
        <div className="sp-bracket" style={{ gridColumn: `1 / ${sysEnd}` }}>
          <span>From the system <b>{systemName}</b>{edited && <span className="edited">, edited</span>}</span>
        </div>
        <div className="sp-bracket kept" style={{ gridColumn: `${loadCol} / ${loadCol + 1}` }} title="The load is set once and kept when you load another system"><span>Kept across systems</span></div>
        {items.map((x, i) => <div key={i} className={"sp-cell" + (x.kind === "sock" ? " vsock" + (i === items.length - 1 && afterIdle ? " end" : "") : "")} style={{ gridColumn: i + 1 }}>{x.node}</div>)}
      </div>
    </div>
  );

  // ------------------------------------------------------------ panels
  let panel: ReactNode;
  if (sel === "source") panel = <SourcePanel stage={stage} path={path} disabled={disabled} edit={edit} editPath={editPath} />;
  else if (sel === "volume") {
    panel = <VolumePanel path={path} names={names} position={position} disabled={disabled} setPosition={setPosition} clipDb={clipDb} measured={measured}
      setDevicePot={(index, pot) => updateAt(index, (current) => current.kind === "amplifier" ? withDevicePot(current, pot) : current)} />;
  } else if (sel === "load") panel = <LoadPanel path={path} disabled={disabled} editPath={editPath} />;
  else if (sel.startsWith("add:")) {
    const kind = sel.slice(4) as "rec" | "pre" | "power";
    const at = kind === "rec" ? groups.recording.length : kind === "pre" ? groups.addPreAt : devices.length;
    panel = <AddPanel kind={kind} presets={layers} disabled={disabled} calibrate={(device) => withEdgeGain(path, at, device)}
      blocked={(device) => routeProblem([...devices.slice(0, at), device, ...devices.slice(at)])}
      onAdd={(device) => insertAt(at, device)} onCancel={() => choose("source")} />;
  } else {
    const id = sel.slice(4);
    const index = devices.findIndex((device) => device.id === id);
    const device = devices[index];
    if (!device) panel = <p className="stage-note pn-pad">Select a slot in the strip.</p>;
    else {
      const name = names[index];
      const role = slotRole(device);
      const removed = devices.filter((_, at) => at !== index);
      const removeReason = knobProblem(removed);
      const canMove = role === "preamp";
      const left = canMove && index > 0 && slotRole(devices[index - 1]) === "preamp" ? knobProblem(moved(devices, index, index - 1)) ?? null : undefined;
      const right = canMove && index + 1 < devices.length && slotRole(devices[index + 1]) === "preamp" ? knobProblem(moved(devices, index, index + 1)) ?? null : undefined;
      const original = originDevices?.find(({ id }) => {
        if (!id || !device.id || !origin) return false;
        return (Object.hasOwn(origin.deviceIds, id) ? origin.deviceIds[id] : id) === device.id;
      });
      const restored = original && restoreDevice(path, index, original, stage.volume_position);
      const resetReason = restored ? routeProblem(withDevice(devices, index, restored)) : undefined;
      const rename = (next: string) => {
        if (original?.id) reidentify(original.id, next);
        edit((current) => renamePathDevice(current, index, next));
        choose(`dev:${next}`);
      };
      const next = devices[index + 1];
      const loadDescription = next?.kind === "load_box" ? loadName(next.load)
        : next?.kind === "amplifier" ? fmtCircuitResistor(amplifierInputImpedance(next)) : finalLoadName(path.termination);
      const series = next ? next.incomingOhm ?? 0 : path.terminalOhm ?? 0;
      const feeds = `${names[index + 1] ?? "the load"}: ${series ? `${loadDescription} through ${fmtCircuitResistor(series)} series` : loadDescription}`;
      // The fitter's name for this load, to tell a load change from other edits.
      const fitLoad = next?.kind === "load_box" && !series ? fitterLoadName(next.load) : undefined;
      const previousLine = (devices[index - 1]?.output.level ?? "line") === "line";
      const actions = (
        <span className="pn-actions">
          {original && <button type="button" className="btn small" disabled={disabled || !!resetReason} title={resetReason ?? "Restore this device's parts from the system"} onClick={() => {
            editPath((current) => {
              const next = withDevice(current.devices, index, restoreDevice(current, index, original, stage.volume_position));
              return { ...current, devices: next, termination: terminalLoad(next, current.termination) };
            });
            setResetVersion((v) => v + 1);
          }}>Reset to system</button>}
          {left !== undefined && <button type="button" className="btn small" disabled={disabled || left !== null} title={left ?? undefined} aria-label={`Move ${name} earlier`}
            onClick={() => applyOrder(moved(devices, index, index - 1))}>Move earlier</button>}
          {right !== undefined && <button type="button" className="btn small" disabled={disabled || right !== null} title={right ?? undefined} aria-label={`Move ${name} later`}
            onClick={() => applyOrder(moved(devices, index, index + 1))}>Move later</button>}
          <button type="button" className="btn small danger" disabled={disabled || !!removeReason} title={removeReason} aria-label={`Remove ${name}`} onClick={() => {
            if (applyOrder(removed)) {
              if (original?.id) reidentify(original.id, null);
              choose("source");
            }
          }}>Remove</button>
        </span>
      );
      const connection = previousLine && (
        <SeriesResistor ohm={device.incomingOhm} disabled={disabled} from={names[index - 1] ?? "the Source"}
          set={(incomingOhm) => updateAt(index, (current) => ({ ...current, incomingOhm }))} />
      );
      panel = device.kind === "load_box" ? (
        <>
          <PanelHead role={ROLE_NAME.loadbox} name={name}>{actions}</PanelHead>
          <div className="pn-body">
            <div className="pn-col"><h3>Termination</h3>
              <LoadPicker label="Load" load={device.load} disabled={disabled} setLoad={(load) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, load } : current)} />
            </div>
            <div className="pn-col"><h3>Pad</h3>
              <HarmonicsNumber label="Attenuation (dB)" value={device.pad_db} min={0} max={120} step={1} disabled={disabled}
                onCommit={(pad_db) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, pad_db } : current)} />
              <p>Feeds {feeds}.</p>
            </div>
            <div className="pn-col"><h3>Device</h3>
              <DeviceId value={device.id ?? ""} disabled={disabled} blocked={(id) => deviceIdProblem(devices, index, id)} onCommit={rename} />
            </div>
          </div>
          <InlineError slot="harmonics" />
        </>
      ) : (
        <Fragment key={`${device.id}-${resetVersion}`}>
          <DevicePanel device={device} index={index} role={role} name={name} stage={stage} path={path} position={position} presets={layers}
            isAmp={index === ampAt} disabled={disabled} end={end} edit={edit} circuitFit={circuitFit} solverRateHz={solverRateHz}
            isolatedFit={coupledIndex(withDevice(devices, index, { ...device, active_model: "circuit" }), index, stage.volume_position) >= 0}
            blocked={(candidate) => routeProblem(withDevice(devices, index, candidate))}
            idBlocked={(id) => deviceIdProblem(devices, index, id)} rename={rename} setRate={(rate) => setRateAt(index, rate)}
            setPosition={setPosition} actions={actions} connection={connection} feeds={feeds} fitLoad={fitLoad} clipDb={clipDb} fromDb={fromDb} measured={measured}
            set={(fn, mode) => updateAt(index, (current) => current.kind === "amplifier" ? fn(current) : current, mode)} />
        </Fragment>
      );
    }
  }

  return (
    <>
      {strip}
      {error && <p className="stage-note" role="status">{error}</p>}
      {!collapsed && <section className="sp-panel" aria-label="Selected slot">{panel}</section>}
    </>
  );
}

/** A series resistor on a device's input (a line connection only). */
function SeriesResistor({ ohm, from, disabled, set }: { ohm?: number; from: string; disabled: boolean; set: (ohm: number | undefined) => void }) {
  return ohm === undefined ? <>
    <p>From {from}, connected directly.</p>
    <button type="button" className="btn small" disabled={disabled} onClick={() => set(1_000)}>Add a series resistor</button>
  </> : <>
    <HarmonicsNumber label="Series resistor (Ω)" value={ohm} min={0} max={1_000_000} disabled={disabled} onCommit={set} />
    <button type="button" className="link-btn" disabled={disabled} onClick={() => set(undefined)}>Remove the series resistor</button>
  </>;
}

/** A volume-bar style slider for the device trim's -60..0 dB, fine near 0 dB, its readout typable. */
const TRIM_TAPER = volumeTaper(TRIM_MIN_DB, 0, -20, 0.3);

function DbTrim({ id, label, value, disabled, end, onChange }: {
  id: string;
  label: string;
  value: number;
  disabled: boolean;
  end: () => void;
  onChange: (db: number, mode: "drag" | "commit") => void;
}) {
  return (
    <span className="val db-trim">
      <FineSlider id={id} label={label} value={value} taper={TRIM_TAPER} disabled={disabled} text={`${fmtDb(value, 1)} dB`} commitOnUnmount
        title={`${label}: ${TRIM_MIN_DB} to 0 dB. Drag, use the arrow keys or the wheel (Shift: fine), double-click to open it fully, or click the number to type.`}
        onChange={(db, mode) => {
          onChange(db, mode);
          if (mode === "commit") end();
        }}
        onReset={() => {
          onChange(0, "commit");
          end();
        }} />
    </span>
  );
}

const TAPER_TITLE = "How the pot's attenuation follows its rotation. It moves where the knob points, not the sound: a log pot is at 15 % of its track at half rotation.";
const POT_TITLE = "The pot's track resistance. Part way down, its output resistance and the next input's capacitance lose a little treble, most near -6 dB.";

/** A real pot's value and taper (the passive pot or a device's own). */
/** Common pot values, kΩ: the wheel and arrow keys walk them (Shift: fine steps); typing stays free. */
const POT_LADDER_K = [10, 20, 25, 50, 100, 250, 500, 1000] as const;

function PotFields({ id, pot, disabled, onChange }: { id: string; pot: Pot; disabled: boolean; onChange: (pot: Pot) => void }) {
  return <>
    <div className="pn-f">
      <label className="k" htmlFor={`${id}-ohm`} title={POT_TITLE}>Value</label>
      <span className="val">
        <NumberInput id={`${id}-ohm`} className="num-input" value={pot.ohm / 1000} min={POT_OHM_MIN / 1000} max={POT_OHM_MAX / 1000} ladder={POT_LADDER_K} disabled={disabled}
          format={(v) => String(Number(v.toPrecision(4)))} onCommit={(k) => onChange({ ...pot, ohm: Math.round(k * 1000) })} />
        <span className="unit">kΩ</span>
      </span>
    </div>
    <div className="pn-f">
      <span className="k" title={TAPER_TITLE}>Taper</span>
      <span className="val">
        <Seg<HarmonicsPotTaper> label="Pot taper" value={pot.taper} disabled={disabled} onChange={(taper) => onChange({ ...pot, taper })} options={[
          ["log", "Log", "Audio taper, as on most volume knobs."],
          ["linear", "Linear", "Attenuation spread evenly over the rotation."],
        ]} />
      </span>
    </div>
  </>;
}

function PanelHead({ role, name, children }: { role: string; name: string; children?: ReactNode }) {
  return (
    <div className="pn-head">
      <div className="pn-title"><span className="role">{role}</span><h2>{name}</h2></div>
      {children}
    </div>
  );
}

// ---------------------------------------------------------------- device panel

const GAIN_TITLE = "The amp's gain switch. Higher gain: louder at the same knob position, and the amp clips earlier on the knob.";
const PROTECTION_TITLE =
  "Keeps the simulated amp out of clipping. With it on, a clean limiter's compression replaces the amp's own clipping (tube amps lose the soft clipping some listeners want). The volume bar marks where the amp starts to clip either way.";

/** What protection does at the volume now, in words. */
export function protectionText(mode: AmpProtection, fromDb: number | null | undefined, volume: number | null): string | null {
  if (mode === "off") return null;
  if (fromDb == null) return "This amp does not reach its limits with the volume up to 0 dB: protection does nothing.";
  const at = fmtDb(fromDb, 1);
  return volume !== null && volume > fromDb ? `Above ${at} dB the limiter keeps the amp below its limits.` : `From ${at} dB up a limiter keeps the amp below its limits.`;
}

function DevicePanel({ device, index, role, name, stage, path, position, presets, isAmp, disabled, end, edit, circuitFit, solverRateHz, isolatedFit, blocked, idBlocked, rename, setRate, setPosition, actions, connection, feeds, fitLoad, clipDb, fromDb, measured, set }: {
  device: Amplifier;
  index: number;
  role: SlotRole;
  name: string;
  stage: HarmonicsConfig;
  path: HarmonicsPath;
  position: HarmonicsVolumePosition;
  presets: HarmonicsPreset[];
  isAmp: boolean;
  disabled: boolean;
  end: () => void;
  edit: Edit;
  circuitFit: ReturnType<typeof useCircuitFit>;
  solverRateHz?: number;
  isolatedFit: boolean;
  blocked: (device: Amplifier) => string | undefined;
  idBlocked: (id: string) => string | undefined;
  rename: (id: string) => void;
  setRate: (rate: CircuitSolverRate) => void;
  setPosition: (p: HarmonicsVolumePosition) => void;
  actions: ReactNode;
  connection: ReactNode;
  feeds: string;
  fitLoad?: string;
  clipDb: number | null | undefined;
  fromDb: number | null | undefined;
  measured: boolean;
  set: (fn: (device: Amplifier) => Amplifier, mode?: Mode) => void;
}) {
  const [adding, setAdding] = useState<"approximation" | "circuit" | CircuitFamily | null>(null);
  const volume = useApp((s) => s.status?.volume?.volume_db ?? null);
  const { circuit, approximation, active_model } = device;
  const staleFit = fitStale(circuitFit, device.id, approximation);
  const sourceOhm = approximation?.circuit_fit?.source_ohm ?? device.output.impedance_ohm;
  const os = approximation?.output_network && networkStage(approximation.output_network, sourceOhm);
  const circuitReason = blocked({ ...device, active_model: "circuit" });
  const approxReason = blocked({ ...device, active_model: "approximation" });
  const recording = role === "recording";
  const isVolume = position.kind === "device" && position.device === device.id;
  const follows = driveFollows(path, position, index);
  const pot = potOf(device.pot);
  const setPot = (next: Pot) => set((current) => withDevicePot(current, next));
  const mode = stage.amp_protection ?? "off";
  const gain = stage.amp_gain ?? "unity";
  const setConfig = <K extends "amp_gain" | "amp_protection">(key: K, value: HarmonicsConfig[K], none: HarmonicsConfig[K]) => edit((c) => {
    const { [key]: _old, ...rest } = c;
    void _old;
    return (value === none ? rest : { ...rest, [key]: value }) as HarmonicsConfig;
  });
  const protection = isAmp ? protectionText(mode, fromDb, volume) : null;
  const clip = isAmp ? clipPointText(clipDb, position, measured) : null;
  return (
    <>
      <PanelHead role={ROLE_NAME[role]} name={name}>
        <span className="pn-ctl">
          <span className="k">Model</span>
          <Seg<Amplifier["active_model"]> label={`Model for ${name}`} value={active_model} disabled={disabled} onChange={(active_model) => {
            set((current) => ({ ...current, active_model }));
            setAdding(null);
          }} options={[
            ["circuit", "Circuit", circuitReason ?? (circuit ? undefined : "No circuit model for this device yet: build one below."), !!circuitReason || !circuit],
            ["approximation", "Approximation", approxReason ?? (approximation ? undefined : "No approximation yet: build one below."), !!approxReason || !approximation],
          ]} />
        </span>
        {isAmp && <span className="pn-ctl">
          <span className="k" title={GAIN_TITLE}>Gain</span>
          <Seg<AmpGain> label="Amp gain" value={gain} disabled={disabled} onChange={(v) => setConfig("amp_gain", v, "unity")} options={[
            ["unity", "0 dB", "The amp's own gain."],
            ["plus3", "+3 dB", GAIN_TITLE],
            ["plus6", "+6 dB", GAIN_TITLE],
          ]} />
        </span>}
        {isAmp && <span className="pn-ctl">
          <span className="k" title={PROTECTION_TITLE}>Amp protection</span>
          <Seg<AmpProtection> label="Amp protection" value={mode} disabled={disabled} onChange={(v) => setConfig("amp_protection", v, "off")} options={[
            ["off", "Off", "The amp clips like the real circuit at high volume."],
            ["limiter", "Limiter", "A clean limiter before the amp at its clip point, as in powered speakers. The trade is the limiter's compression instead of the amp's clipping."],
          ]} />
        </span>}
        {actions}
      </PanelHead>
      {active_model === "circuit" && circuit && (
        <div className="pn-sub">
          <SolverRateRow rate={circuit.solver_rate ?? "standard"} kind={circuit.model.kind} targetHz={solverRateHz} disabled={disabled} onChange={setRate} />
        </div>
      )}
      {protection && <div className="pn-note" role="status">{protection}</div>}
      <div className="pn-body">
        {!recording && (
          <div className="pn-col">
            <h3>Own pot <span className="hint">at its input</span></h3>
            {isVolume ? <>
              <div className="pn-f"><span className="k">Role</span><span className="val vol-role">Volume</span></div>
              <PotFields id={`pot-${device.id}`} pot={pot} disabled={disabled} onChange={setPot} />
              <p>The volume bar drives this pot. The other devices' pots are fixed trims.</p>
              <button type="button" className="link-btn" disabled={disabled} onClick={() => setPosition({ kind: "digital" })}>Back to digital volume</button>
            </> : <>
              <div className="pn-f trim-row">
                <span className="k">Trim</span>
                <DbTrim id={`trim-${device.id}`} label={`Trim of ${name}`} value={device.trim_db ?? 0} disabled={disabled} end={end}
                  onChange={(v, mode) => set((current) => {
                    const { trim_db: _t, ...rest } = current;
                    void _t;
                    return v === 0 ? rest : { ...rest, trim_db: v };
                  }, mode)} />
              </div>
              <PotFields id={`pot-${device.id}`} pot={pot} disabled={disabled} onChange={setPot} />
              <p>Fully open (0 dB) by default: a fixed cut for gain staging.</p>
              {device.id && <button type="button" className="link-btn" disabled={disabled} onClick={() => setPosition({ kind: "device", device: device.id! })}>Use as the volume</button>}
            </>}
          </div>
        )}
        <div className="pn-col">
          <h3>This device</h3>
          <div className="kv">
            <span className="k">Drive</span><span className="v txt">{recording ? "Fixed: part of the record" : follows ? "Follows the volume" : "Fixed"}</span>
            {!recording && <>
              <span className="k" title="The device's sensitivity, a fixed gain at its input that puts it at the drive it was designed for. Set by the system.">Input sensitivity</span>
              <span className="v">{fmtDb(playingInputGainDb(device), 1)} dB</span>
            </>}
            <span className="k">Input</span><span className="v">{fmtCircuitResistor(amplifierInputImpedance(device))}</span>
            {active_model === "approximation" && <><span className="k">Output impedance</span><span className="v">{fmtCircuitResistor(sourceOhm)}</span></>}
            {clip && <><span className="k">Clips from</span><span className={"v" + (clip.value.endsWith("dB") ? " warn-t" : " txt")} title="Where a full-scale recording reaches the amp's clip, on the volume">
              {clip.value === "-" ? "not measured" : clip.value.endsWith("dB") ? `${clip.value} on the volume` : `${clip.value}, ${clip.sub}`}
            </span></>}
          </div>
          <p>Feeds {feeds}.</p>
        </div>
        <div className="pn-col">
          <h3>Connections</h3>
          {connection || <p>Fed from a power output through its load box.</p>}
          <details className="harm-advanced">
            <summary>Jacks and ID</summary>
            <JackEditor device={device} disabled={disabled} set={set} sourceOhm={sourceOhm} />
            <DeviceId value={device.id ?? ""} disabled={disabled} blocked={idBlocked} onCommit={rename} />
          </details>
        </div>
        {circuit && device.id && active_model === "circuit" && (
          <div className="pn-col">
            <h3>Approximation fit{staleFit && <span className="hint">from the last fit</span>}</h3>
            {approximation?.circuit_fit?.accuracy && (
              <div className={"pn-f" + (staleFit ? " stale" : "")}><span className="k">Accuracy</span><span className="val"><CircuitFitAccuracy fit={approximation.circuit_fit} source={circuitFit.sources?.[device.id]} /></span></div>
            )}
            {approximation?.circuit_fit && volumeChecks(approximation.circuit_fit).map((c) => (
              <div key={c.label} className={"pn-f" + (staleFit ? " stale" : "")} title={fitRowTitle(`${VOLUME_CHECK_HINT} ${c.hint}`, staleFit)}>
                <span className="k">{c.label}</span>
                {c.ok && <span className="val">Within target</span>}
                {c.detail && <span className="pn-f-detail">{c.detail}</span>}
              </div>
            ))}
            <CircuitFitControls device={device.id} approximation={approximation} controller={circuitFit} disabled={disabled || !!adding} isolated={isolatedFit}
              label={approximation?.circuit_fit ? "Refit from circuit" : "Fit from circuit"} />
          </div>
        )}
        {((!circuit && !recording) || !approximation) && (
          <div className="pn-col">
            <h3>Models</h3>
            {!circuit && !recording && <button type="button" className="btn small" disabled={disabled} onClick={() => setAdding("circuit")}>Build a circuit model</button>}
            {!approximation && <button type="button" className="btn small" disabled={disabled} onClick={() => setAdding("approximation")}>Build an approximation</button>}
          </div>
        )}
      </div>
      {adding && <div className="pn-wide">
        {adding === "approximation" && <ApproximationPicker presets={presets} onCancel={() => setAdding(null)} onPick={(layer) => {
          const { approximation } = fittedDevice(device.output.level, layer);
          set((current) => withEdgeGain(path, index, { ...current, approximation, active_model: "approximation" }));
          setAdding(null);
        }} />}
        {adding === "circuit" && <HarmonicsPicker title="Build circuit model" searchLabel="Search layouts" onCancel={() => setAdding(null)}>
          {(query) => circuitFamilies.filter((family) => pickerMatches(query, family.label)).map(({ id, label }) =>
            <button type="button" key={id} data-device-id={`build:${id}`} className="harm-system" onClick={() => setAdding(id)}>{label}</button>)}
        </HarmonicsPicker>}
        {adding !== "approximation" && adding !== "circuit" && <HarmonicsCircuitAssembly family={adding} disabled={disabled}
          blocked={(model) => blocked({ ...withCircuit(device, model), active_model: "circuit" })}
          onApply={(model) => {
            set((current) => ({ ...withCircuit(current, model), active_model: "circuit" }));
            setAdding(null);
          }} onCancel={() => setAdding(null)} />}
      </div>}
      {!adding && active_model === "circuit" && circuit && (
        <div className="pn-parts">
          <HarmonicsCircuitAssembly model={circuit.model} disabled={disabled}
            blocked={(model) => blocked(withCircuit(device, model))}
            end={end} onApply={(model, m) => set((current) => withCircuit(current, model), m)} />
          {circuit.model.kind === "se_triode" && <details className="harm-output-network pn-pad">
            <summary>Coupled input parts</summary>
            <label className="check">
              <input type="checkbox" checked={!!circuit.input_network} disabled={disabled} onChange={(event) => {
                const checked = event.target.checked;
                set((current) => {
                  if (!current.circuit) return current;
                  const { input_network: _network, ...next } = current.circuit;
                  return { ...current, circuit: checked ? { ...next, input_network: { ...defaultInput, leak_kohm: current.input.impedance_ohm / 1000 || DEFAULT_LINE_LOAD / 1000 } } : next };
                });
              }} />
              <span>Use custom coupled input parts</span>
            </label>
            {circuit.input_network && <CoupledInputFields value={circuit.input_network} disabled={disabled} end={end}
              set={(fn, m) => set((current) => current.circuit?.input_network
                ? { ...current, circuit: { ...current.circuit, input_network: fn(current.circuit.input_network) } } : current, m)} />}
          </details>}
        </div>
      )}
      {!adding && active_model === "approximation" && approximation && (
        <div className="pn-wide">
          <HarmonicsApproximation approximation={approximation} os={os} dcBlock={stage.dc_block} presets={presets} disabled={disabled}
            header={<ApproximationHeader device={device.id} approximation={approximation} hasCircuit={!!circuit} into={feeds.slice(feeds.indexOf(": ") + 2)} fitLoad={fitLoad}
              controller={circuitFit} disabled={disabled || !!adding} isolated={isolatedFit} presets={presets} />}
            end={end} set={(fn, m) => set((current) => current.approximation ? { ...current, approximation: manuallyEdited(fn(current.approximation)) } : current, m)}
            setOs={(fn, m) => set((current) => {
              if (!current.approximation?.output_network) return current;
              const fit = current.approximation.circuit_fit;
              const next = fn(networkStage(current.approximation.output_network, fit?.source_ohm ?? current.output.impedance_ohm));
              const approximation = { ...current.approximation, output_network: stageNetwork(next) };
              if (fit) return { ...current, approximation: manuallyEdited({ ...approximation, circuit_fit: { ...fit, source_ohm: next.source_ohm } }) };
              return { ...current, output: { ...current.output, impedance_ohm: next.source_ohm }, approximation };
            }, m)} />
        </div>
      )}
      <InlineError slot="harmonics" />
    </>
  );
}

function JackEditor({ device, disabled, set, sourceOhm }: { device: Amplifier; disabled: boolean; sourceOhm: number; set: (fn: (device: Amplifier) => Amplifier) => void }) {
  if (device.active_model === "circuit" && device.circuit?.model.kind === "ss_feedback") {
    return <div className="row"><span className="k">Input impedance</span><output aria-label="Input impedance">{fmtCircuitResistor(amplifierInputImpedance(device))}</output></div>;
  }
  if (device.active_model === "circuit") {
    return <HarmonicsNumber label="Input impedance (Ω)" value={device.input.impedance_ohm} min={50} max={1_000_000} disabled={disabled}
      onCommit={(impedance_ohm) => set((current) => ({ ...current, input: { ...current.input, impedance_ohm } }))} />;
  }
  return <>
    <JackFields direction="Input" jack={device.input} disabled={disabled} onChange={(input) => set((current) => ({ ...current, input }))} />
    <JackFields direction="Output" jack={{ ...device.output, impedance_ohm: sourceOhm }} disabled={disabled} onChange={(output) => set((current) => {
      const approximation = current.approximation;
      const network = approximation?.output_network;
      if (network && validateOutputStage(networkStage(network, output.impedance_ohm))) return current;
      const fit = approximation?.circuit_fit;
      if (approximation && fit) {
        return {
          ...current,
          output: { ...output, impedance_ohm: current.output.impedance_ohm },
          approximation: fit.source_ohm === output.impedance_ohm ? approximation
            : manuallyEdited({ ...approximation, circuit_fit: { ...fit, source_ohm: output.impedance_ohm } }),
        };
      }
      return { ...current, output };
    })} />
  </>;
}

function JackFields<T extends Amplifier["output"]>({ direction, jack, disabled, onChange }: {
  direction: "Input" | "Output";
  jack: T;
  disabled: boolean;
  onChange: (jack: T) => void;
}) {
  return <>
    <HarmonicsNumber label={`${direction} nominal peak (V)`} value={jack.nominal_peak_v} min={0.01} max={1000} disabled={disabled}
      onCommit={(nominal_peak_v) => onChange({ ...jack, nominal_peak_v })} />
    <HarmonicsNumber label={`${direction} impedance (Ω)`} value={jack.impedance_ohm} min={direction === "Input" ? 50 : 0} max={1_000_000} disabled={disabled}
      onCommit={(impedance_ohm) => onChange({ ...jack, impedance_ohm })} />
  </>;
}

function DeviceId({ value, disabled, blocked, onCommit }: {
  value: string;
  disabled: boolean;
  blocked: (id: string) => string | undefined;
  onCommit: (id: string) => void;
}) {
  const id = useId();
  const [error, setError] = useState<string>();
  return (
    <Row id={id} label="Device ID" title="Identifies this device in its connections and analysis traces.">
      <input id={id} className="text-input" defaultValue={value} disabled={disabled} maxLength={64}
        autoComplete="off" spellCheck={false} aria-invalid={!!error} aria-describedby={error ? `${id}-error` : undefined}
        onChange={() => setError(undefined)}
        onBlur={(event) => {
          const next = event.currentTarget.value;
          const problem = blocked(next);
          setError(problem);
          if (!problem && next !== value) onCommit(next);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") event.currentTarget.value = value;
          if (event.key === "Enter" || event.key === "Escape") event.currentTarget.blur();
        }} />
      {error && <span className="hint" id={`${id}-error`} role="status">{error}</span>}
    </Row>
  );
}

function CoupledInputFields({ value, disabled, end, set }: {
  value: SeInputNetwork;
  disabled: boolean;
  end: () => void;
  set: (fn: (value: SeInputNetwork) => SeInputNetwork, mode?: Mode) => void;
}) {
  const [invalid, setInvalid] = useState<Record<string, number>>({});
  const renderField = (field: Field, key: string, current: number, update: (value: number, mode?: Mode) => void) => (
    <CircuitField key={key} field={field} value={invalid[key] ?? current} disabled={disabled} end={end}
      onChange={(next, mode) => {
        if (typeof next !== "number") return;
        if (circuitFieldProblem(field, next)) {
          setInvalid((fields) => ({ ...fields, [key]: next }));
          return;
        }
        setInvalid(({ [key]: _invalid, ...fields }) => fields);
        update(next, mode);
      }} />
  );
  return <>
    {coupledInputFields.map((field) => {
      const key = field.id as "source_ohm" | "cap_uf";
      return renderField(field, key, value[key], (number, mode) => set((current) => ({ ...current, [key]: number }), mode));
    })}
    {coupledInputCapacitance.map(({ id, label }) => {
      const caps = value[id];
      if (!caps) return null;
      return <details key={id} className="harm-advanced">
        <summary>{label}</summary>
        {electrodeFields.map((field) => {
          const key = field.id as keyof typeof caps;
          return renderField(field, `${id}.${key}`, caps[key], (number, mode) =>
            set((current) => ({ ...current, [id]: { ...current[id] ?? caps, [key]: number } }), mode));
        })}
      </details>;
    })}
  </>;
}

// ---------------------------------------------------------------- add panel

function AddPanel({ kind, presets, disabled, calibrate, blocked, onAdd, onCancel }: {
  kind: "rec" | "pre" | "power";
  presets: HarmonicsPreset[];
  disabled: boolean;
  /** A new approximation amp set to play its curve's edge for a full-scale Source. */
  calibrate: (device: Amplifier) => Amplifier;
  blocked: (device: Device) => string | undefined;
  onAdd: (device: Device) => void;
  onCancel: () => void;
}) {
  const [family, setFamily] = useState<CircuitFamily | "fitted" | null>(null);
  useEffect(() => setFamily(null), [kind]);
  const level = kind === "power" ? "speaker" : "line";
  const title = kind === "rec" ? "Add a recording device" : kind === "pre" ? "Add a preamp" : "Add a power amp";
  if (kind === "rec") {
    const tapes = presets.filter((p) => p.layer.kind === "hysteresis");
    return <>
      <PanelHead role="Recording" name={title} />
      <div className="pn-wide">
        <p className="stage-note">Tape is part of the record: it plays before the Source at a fixed drive and never follows the volume.</p>
        <ApproximationPicker presets={tapes} onCancel={onCancel} blocked={(layer) => blocked(fittedDevice("line", layer))}
          onPick={(layer) => onAdd(fittedDevice("line", layer))} />
      </div>
    </>;
  }
  const fitted = kind === "pre" ? "Line approximation" : "Power approximation";
  return <>
    <PanelHead role={kind === "pre" ? "Preamp" : "Power amp"} name={title} />
    <div className="pn-wide">
      {family === null ? (
        <HarmonicsPicker title="Choose a device" searchLabel="Search devices" onCancel={onCancel}>
          {(query) => {
            const choices = [
              ...circuitFamilies.filter(({ id }) => kind === "power" ? true : id === "line_stage").map(({ id, label }) => ({ id: id as CircuitFamily | "fitted", name: label, group: "Build a circuit" })),
              { id: "fitted" as const, name: fitted, group: "Build an approximation" },
            ].filter((c) => pickerMatches(query, c.name));
            if (!choices.length) return <p className="stage-note">No matching devices.</p>;
            return ["Build a circuit", "Build an approximation"].map((group) => {
              const list = choices.filter((c) => c.group === group);
              return list.length > 0 && <div key={group} className="harm-picker-group" role="group" aria-label={group}>
                <div className="side-label" aria-hidden="true">{group}</div>
                {list.map((c) => <button type="button" key={c.id} className="harm-system" disabled={disabled} onClick={() => setFamily(c.id)}>{c.name}</button>)}
              </div>;
            });
          }}
        </HarmonicsPicker>
      ) : family === "fitted" ? (
        <ApproximationPicker presets={presets.filter((p) => p.layer.kind !== "hysteresis")} onCancel={() => setFamily(null)}
          blocked={(layer) => blocked(calibrate(fittedDevice(level, layer)))} onPick={(layer) => onAdd(calibrate(fittedDevice(level, layer)))} />
      ) : (
        <HarmonicsCircuitAssembly family={family} disabled={disabled} blocked={(model) => blocked(circuitDevice(model))}
          onApply={(model) => onAdd(circuitDevice(model))} onCancel={() => setFamily(null)} />
      )}
    </div>
  </>;
}

// ---------------------------------------------------------------- source, volume, load

function SourcePanel({ stage, path, disabled, edit, editPath }: {
  stage: HarmonicsConfig;
  path: HarmonicsPath;
  disabled: boolean;
  edit: Edit;
  editPath: (change: (path: HarmonicsPath) => HarmonicsPath) => void;
}) {
  const st = store();
  const mode = useApp((s) => s.config?.chain.limiter?.mode ?? "auto_headroom");
  const held = useApp((s) => s.status?.limiter_held_db ?? 0);
  return <>
    <PanelHead role="Source (DAC)" name="Virtual DAC">
      <span className="hint">Room correction, EQ and upsampling run before this point.</span>
    </PanelHead>
    <div className="pn-body">
      <div className="pn-col">
        <h3>Output</h3>
        <HarmonicsNumber label="Full-scale output (V peak)" value={path.source.peak_v} min={0.01} max={1000} disabled={disabled}
          onCommit={(peak_v) => editPath((p) => ({ ...p, source: { ...p.source, peak_v } }))} />
        <HarmonicsNumber label="Output impedance (Ω)" value={path.source.impedance_ohm} min={0} max={1_000_000} disabled={disabled}
          onCommit={(impedance_ohm) => editPath((p) => ({ ...p, source: { ...p.source, impedance_ohm } }))} />
      </div>
      <div className="pn-col">
        <h3>Headroom</h3>
        <div className="kv">
          <span className="k">Virtual DAC headroom</span><span className="v txt">{mode === "auto_headroom" ? "Auto" : "Off"}</span>
          <span className="k">Cut now</span><span className="v">{fmtDb(-held, 1)} dB</span>
        </div>
        <p>Turns the signal down here when room correction or EQ push peaks over full scale; the volume gives it back. Set on the{" "}
          <button type="button" className="link-btn inline" onClick={() => st.setView("limiter")}>Limiter page</button>.</p>
      </div>
      <div className="pn-col">
        <h3>Path</h3>
        <label className="check harm-dc">
          <input type="checkbox" checked={stage.dc_block} disabled={disabled} onChange={(event) => edit((c) => ({ ...c, dc_block: event.target.checked }))} />
          <span>Remove DC from even orders</span>
        </label>
        <HarmonicsStageOverlap />
      </div>
    </div>
  </>;
}

const HEADROOM_CUT = "The virtual DAC headroom stays a cut: hot tracks play quieter.";

const POSITIONS: [HarmonicsVolumePosition["kind"], string, string][] = [
  ["digital", "Digital, before Harmonics", "Clean digital attenuation before the virtual DAC. The amp's drive follows the volume, and turning down gives back the virtual DAC headroom (room for EQ and room-correction peaks)."],
  ["pot", "Passive pot", `A pot right after the virtual DAC, before the first gain device. ${HEADROOM_CUT}`],
  ["device", "A device's own pot", `Where that model's topology puts it, at its input. Devices before it hold their drive; the other devices' pots stay fixed trims. ${HEADROOM_CUT}`],
  ["after_harmonics", "After Harmonics", `The devices run at a fixed drive (the Source at full scale and their trims); the volume turns down after the path. ${HEADROOM_CUT}`],
];

function VolumePanel({ path, names, position, disabled, setPosition, setDevicePot, clipDb, measured }: {
  path: HarmonicsPath;
  names: string[];
  position: HarmonicsVolumePosition;
  disabled: boolean;
  setPosition: (p: HarmonicsVolumePosition) => void;
  setDevicePot: (index: number, pot: Pot) => void;
  clipDb: number | null | undefined;
  measured: boolean;
}) {
  const pots = potDevices(path);
  const firstPot = pots[0] !== undefined ? path.devices[pots[0]].id : undefined;
  const nameOf = (id: string) => names[path.devices.findIndex((d) => d.id === id)];
  const clip = clipPointText(clipDb, position, measured);
  const pick = (kind: HarmonicsVolumePosition["kind"]) => {
    if (kind === position.kind) return;
    if (kind === "device") {
      if (firstPot) setPosition({ kind: "device", device: position.kind === "device" ? position.device : firstPot });
    } else setPosition({ kind });
  };
  const detail = position.kind === "digital" ? <p>Nothing to set. Without Harmonics every position works like this one.</p>
    : position.kind === "pot" ? <>
      <PotFields id="vol-pot" pot={potOf(position)} disabled={disabled} onChange={(pot) => setPosition(potPosition(pot))} />
      <p>Right after the virtual DAC, loaded by the first device's input.</p>
    </>
      : position.kind === "device" ? <>
        <div className="pn-f">
          <label className="k" htmlFor="vol-pot-of">Pot of</label>
          <span className="val">
            <select id="vol-pot-of" className="plain" value={position.device} disabled={disabled} onChange={(e) => setPosition({ kind: "device", device: e.target.value })}>
              {pots.map((i) => <option key={path.devices[i].id} value={path.devices[i].id}>{names[i]}</option>)}
            </select>
          </span>
        </div>
        {(() => {
          const at = path.devices.findIndex((d) => d.id === position.device);
          const device = path.devices[at];
          return device?.kind === "amplifier" && <PotFields id="vol-dev-pot" pot={potOf(device.pot)} disabled={disabled} onChange={(pot) => setDevicePot(at, pot)} />;
        })()}
        <p>Presets for specific gear name the pot they use.</p>
      </> : <p>The amp's drive is fixed: set it with the devices' trims. Distortion does not change with the volume.</p>;
  return <>
    <PanelHead role="Volume" name={positionText(position, position.kind === "device" ? nameOf(position.device) : undefined)}>
      <span className="hint">Pick a position here or on a dashed spot in the strip.</span>
    </PanelHead>
    <div className="pn-body vol-cols">
      <div className="pn-col">
        <h3>Where the volume sits</h3>
        <div className="pos-list" role="radiogroup" aria-label="Volume position">
          {POSITIONS.map(([kind, title, text]) => {
            const none = kind === "device" && !firstPot;
            return <button key={kind} type="button" role="radio" className="pos" aria-checked={position.kind === kind} disabled={disabled || none}
              title={none ? "No gain device in the path" : undefined} onClick={() => pick(kind)}>
              <i className="dot" /><span className="t">{title}{kind === "digital" && <span className="hint">default</span>}</span><span className="d">{text}</span>
            </button>;
          })}
        </div>
      </div>
      <div className="pn-col">
        <h3>{({ digital: "Digital", pot: "Pot", device: "Which pot", after_harmonics: "Amp drive" } as const)[position.kind]}</h3>
        {detail}
      </div>
      <div className="pn-col">
        <h3>Clip point</h3>
        <div className="pn-big c">{clip.value}</div>
        <p>{position.kind === "after_harmonics" ? "The volume is after the amp; its drive is fixed."
          : clip.value === "-" ? "Measured by the engine once the path is built."
            : clip.value === "Above the top" ? "A full-scale recording does not clip the amp, even with the volume at the top."
              : `A full-scale recording clips the amp from ${clip.value} on the volume. Moves with Gain, the A/B side's level and learned DAC headroom.`}</p>
      </div>
    </div>
  </>;
}

/** Choose a load: flat resistor first, then the headphone and speaker archetypes, or an imported curve. */
function LoadChoice({ load, disabled, setLoad }: { load: LoadRef; disabled: boolean; setLoad: (load: LoadRef) => void }) {
  const { busy, importCurve } = useImportCurve(setLoad);
  const flat = load.kind === "resistor";
  const [ohm, setOhm] = useState(flat ? load.ohm : 32);
  useEffect(() => { if (load.kind === "resistor") setOhm(load.ohm); }, [load]);
  const opt = (id: string, name: string, nominal: number, description: string) => (
    <button key={id} type="button" className="load-opt" role="radio" aria-checked={load.kind === "archetype" && load.id === id} disabled={disabled}
      title={description} onClick={() => setLoad({ kind: "archetype", id })}>
      <i className="dot" /><span>{name}</span><span className="z">{fmtNominal(nominal)}</span>
    </button>
  );
  return <div className="load-choice">
    <div className="pn-col">
      <h3>Flat</h3>
      <div className={"flat-row" + (flat ? " on" : "")}>
        <button type="button" role="radio" aria-checked={flat} disabled={disabled} onClick={() => setLoad({ kind: "resistor", ohm })}><i className="dot" />Flat (resistor), ohms</button>
        <NumberInput className="num-input" aria-label="Flat load in ohms" value={ohm} min={0.1} max={100_000} disabled={disabled}
          onCommit={(v) => { setOhm(v); setLoad({ kind: "resistor", ohm: v }); }} />
        <span className="unit">Ω</span>
      </div>
      <p>A plain resistor: no frequency-dependent load.</p>
    </div>
    {loadGroups().map((g) => (
      <div key={g.label} className="pn-col">
        <h3>{g.label}</h3>
        <div className="load-list" role="radiogroup" aria-label={g.label}>{g.loads.map((l) => opt(l.id, l.name, l.nominal_ohm, l.description))}</div>
      </div>
    ))}
    <div className="pn-col">
      <h3>Measured</h3>
      {load.kind === "curve" && <div className="load-opt" aria-checked role="radio"><i className="dot" /><span>{load.name || "Imported curve"}</span><span className="z">{load.points.length} points</span></div>}
      <button type="button" className="btn small" disabled={disabled || busy} title="Choose an impedance export in ZMA, CSV or plain text" onClick={() => void importCurve()}>
        {busy ? "Importing…" : "Import a curve…"}
      </button>
    </div>
  </div>;
}

function LoadPanel({ path, disabled, editPath }: { path: HarmonicsPath; disabled: boolean; editPath: (change: (path: HarmonicsPath) => HarmonicsPath) => void }) {
  const t = path.termination;
  return <>
    <PanelHead role="Load" name={loadTitle(path)}>
      <span className="hint">Your headphones or speakers, remembered for each jack level (line, speaker) and kept when you change the system, unless that system brings its own. Level and clip point are measured for it.</span>
    </PanelHead>
    {t.kind === "speaker" ? (
      <div className="pn-body"><LoadChoice load={t.load} disabled={disabled} setLoad={(load) => editPath((p) => ({ ...p, termination: { kind: "speaker", load } }))} /></div>
    ) : (
      <div className="pn-body">
        <div className="pn-col">
          <h3>Line input</h3>
          <HarmonicsNumber label="Termination (Ω)" value={t.impedance_ohm} min={50} max={1_000_000} disabled={disabled}
            onCommit={(impedance_ohm) => editPath((p) => ({ ...p, termination: { kind: "line", impedance_ohm } }))} />
          <p>This path ends at line level (no power amp): the load is the next input.</p>
        </div>
      </div>
    )}
    <div className="pn-wide">
      <details className="harm-advanced">
        <summary>Load jack calibration</summary>
        <HarmonicsNumber label="Load nominal peak (V)" value={path.terminalPeak} min={0.01} max={1000} disabled={disabled}
          onCommit={(terminalPeak) => editPath((p) => ({ ...p, terminalPeak }))} />
      </details>
    </div>
    <InlineError slot="harmonics" />
  </>;
}


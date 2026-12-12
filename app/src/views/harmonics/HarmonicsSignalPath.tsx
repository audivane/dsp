// The Harmonics signal path: one strip in signal order (Recording, the
// virtual DAC, preamps, the power amp, the load) with the volume shown where
// it sits, and a wide panel below for the selected slot, its parts in
// columns. All edits go through the path model (harmonicsDevices.ts).

import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { CircuitPreset, CircuitSolverRate, HarmonicsConfig, HarmonicsPreset, HarmonicsVolumePosition } from "../../api/generated";
import { deepEqual } from "../../lib/chain";
import { harmonicsDeviceName } from "../../lib/effects";
import {
  amplifierInputImpedance, configFromPath, coupledIndex, deviceIdProblem, finalLoadName, fittedDevice, freshId, knobIndex, movePathDevice,
  pathFromConfig, renamePathDevice, replacePathDevice, restoreDevice, terminalLoad, wiringProblem, type HarmonicsPath, type PathDevice,
} from "../../lib/harmonics/harmonicsDevices";
import { fitterLoadName, loadName } from "../../lib/harmonics/outputStage";
import { driveFollows, slotRole, stripGroups, volumePosition, withDevicePot } from "../../lib/harmonics/signalPath";
import { store } from "../../store/store";
import type { AppState } from "../../store/types";
import { rateForCircuit } from "./HarmonicsCircuit";
import { useCircuitFit } from "./HarmonicsCircuitFit";
import type { Edit } from "./HarmonicsEdit";
import { fmtCircuitResistor } from "./HarmonicsOutputStage";
import { AddPanel } from "./HarmonicsPathAddPanel";
import { DeviceActions, DevicePanel, LoadBoxPanel } from "./HarmonicsPathDevicePanel";
import { LoadPanel } from "./HarmonicsPathLoadPanel";
import { SourcePanel } from "./HarmonicsPathSourcePanel";
import { VolumePanel } from "./HarmonicsPathVolumePanel";
import { SignalStrip, type Sel } from "./HarmonicsSignalStrip";
import { PlacementNotice, type Placement } from "./HarmonicsPlacement";

export { protectionText } from "./HarmonicsPathDevicePanel";
export type { Sel } from "./HarmonicsSignalStrip";

type Mode = "drag" | "commit";

/** Where the amp's Gain switch and protection show: the power amp, else the last gain device. */
function ampIndex(path: HarmonicsPath): number {
  const roles = path.devices.map(slotRole);
  const power = roles.lastIndexOf("power");
  return power >= 0 ? power : roles.lastIndexOf("preamp");
}

export function SignalPath({ placement, stage, path, origin, reidentify, presets, circuitPresets, solverRateHz, disabled, edit, end, sel, setSel, systemName, edited, clipDb, fromDb, measured }: {
  /** The volume placement shared with Listen (its guards and its level note). */
  placement: Placement;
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
  const curveRequest = useRef<symbol | null>(null);
  const cancelCurve = () => { curveRequest.current = null; };
  useEffect(() => () => { curveRequest.current = null; }, [sel]);
  const [resetVersion, setResetVersion] = useState(0);
  // Clicking the selected slot again folds its panel away; another slot opens it.
  const [collapsed, setCollapsed] = useState(false);
  const choose = (next: Sel) => {
    cancelCurve();
    setCollapsed(false);
    setSel(next);
  };
  const toggle = (key: Sel) => {
    if (key === sel && !collapsed) {
      cancelCurve();
      setCollapsed(true);
    } else choose(key);
  };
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
  const updateAt = (index: number, fn: (device: PathDevice) => PathDevice, mode?: Mode) =>
    editPath((current) => {
      const devices = replacePathDevice(current.devices, index, fn(current.devices[index]));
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
  const knobProblem = (next: readonly PathDevice[], at: HarmonicsVolumePosition | undefined = stage.volume_position) => wiringProblem(next, knobIndex(next, at));
  const routeProblem = (next: PathDevice[]) => knobProblem(next) ??
    (next.at(-1)?.output.level === "speaker" && path.terminalOhm ? "Remove the final line resistor before connecting a speaker load." : undefined);
  const applyOrder = (next: PathDevice[]) => {
    const problem = routeProblem(next);
    setError(problem);
    if (problem) return false;
    editPath((current) => ({ ...current, devices: next, termination: terminalLoad(next, current.termination) }));
    return true;
  };
  const applyStockCurve = async (next: PathDevice[], id: string) => {
    const problem = routeProblem(next);
    setError(problem);
    if (problem) return false;
    const st = store();
    const before = st.stage("harmonics");
    const base = before ?? { ...stage, enabled: false };
    const candidate = configFromPath({
      ...path, enabled: base.enabled, devices: next, termination: terminalLoad(next, path.termination),
    }, base);
    const amp = candidate.devices.find((d) => d.id === id);
    if (amp?.kind !== "amplifier" || !amp.approximation) return false;
    const request = Symbol();
    curveRequest.current = request;
    let gain: number;
    try {
      gain = await st.call<number>("harmonics_stock_curve_gain", { config: candidate, device_id: id });
    } catch (err) {
      if (curveRequest.current === request) setError(err instanceof Error ? err.message : String(err));
      return false;
    }
    if (curveRequest.current !== request) return false;
    if (!deepEqual(st.stage("harmonics"), before)) {
      setError("The signal path changed while calculating the stock curve gain. Pick the curve again.");
      return false;
    }
    amp.approximation.input_gain_db = gain;
    edit((current) => deepEqual(current, base) ? candidate : current);
    return true;
  };
  /** Insert a device at `at`, keeping a coupled neighbour's solver rate, and select it. */
  const insertAt = (at: number, device: PathDevice) => {
    const placed = { ...device, id: freshId(devices) };
    let next = [...devices.slice(0, at), placed, ...devices.slice(at)];
    const adjacent = next[coupledIndex(next, at, stage.volume_position)];
    if (placed.kind === "amplifier" && placed.circuit && adjacent?.kind === "amplifier") {
      const solver_rate = adjacent.circuit?.solver_rate;
      next = replacePathDevice(next, at, { ...placed, circuit: { ...placed.circuit, ...(solver_rate ? { solver_rate } : {}) } });
    }
    if (placed.kind === "amplifier" && placed.approximation?.layers[0]?.kind === "chebyshev") {
      void applyStockCurve(next, placed.id).then((applied) => {
        if (applied) choose(`dev:${placed.id}`);
      });
    } else if (applyOrder(next)) choose(`dev:${placed.id}`);
  };
  // Moving the knob between two coupled circuits separates them: the shared placement refuses a move that leaves the path unplayable.
  const setPosition = (next: HarmonicsVolumePosition) => setError(placement.move(next));

  const setAmpSetting = <K extends "amp_gain" | "amp_protection">(key: K, value: HarmonicsConfig[K], none: HarmonicsConfig[K]) => edit((c) => {
    const { [key]: _old, ...rest } = c;
    void _old;
    return (value === none ? rest : { ...rest, [key]: value }) as HarmonicsConfig;
  });
  const ampAt = ampIndex(path);

  let panel: ReactNode;
  if (sel === "source") panel = <SourcePanel source={path.source} dcBlock={stage.dc_block} disabled={disabled}
    setPeak={(peak_v) => editPath((p) => ({ ...p, source: { ...p.source, peak_v } }))}
    setImpedance={(impedance_ohm) => editPath((p) => ({ ...p, source: { ...p.source, impedance_ohm } }))}
    setDcBlock={(dc_block) => edit((c) => ({ ...c, dc_block }))} />;
  else if (sel === "volume") {
    panel = <VolumePanel path={path} names={names} position={position} disabled={disabled} setPosition={setPosition} clipDb={clipDb} measured={measured}
      setDevicePot={(index, pot) => updateAt(index, (current) => current.kind === "amplifier" ? withDevicePot(current, pot) : current)} />;
  } else if (sel === "load") panel = <LoadPanel termination={path.termination} terminalPeak={path.terminalPeak} disabled={disabled}
    setTermination={(termination) => editPath((p) => ({ ...p, termination }))}
    setPeak={(terminalPeak) => editPath((p) => ({ ...p, terminalPeak }))} />;
  else if (sel.startsWith("add:")) {
    const kind = sel.slice(4) as "rec" | "pre" | "power";
    const at = kind === "rec" ? groups.recording.length : kind === "pre" ? groups.addPreAt : devices.length;
    panel = <AddPanel kind={kind} presets={layers} disabled={disabled}
      blocked={(device) => routeProblem([...devices.slice(0, at), device, ...devices.slice(at)])}
      onAdd={(device) => insertAt(at, device)} onCancel={() => choose("source")} cancelCurve={cancelCurve} />;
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
      const move = (to: number) => {
        if (!canMove || !devices[to] || slotRole(devices[to]) !== "preamp") return;
        const next = movePathDevice(devices, index, to);
        return { reason: knobProblem(next), run: () => applyOrder(next) };
      };
      const original = originDevices?.find(({ id }) => {
        if (!id || !device.id || !origin) return false;
        return (Object.hasOwn(origin.deviceIds, id) ? origin.deviceIds[id] : id) === device.id;
      });
      const restored = original && restoreDevice(path, index, original, stage.volume_position);
      const resetReason = restored ? routeProblem(replacePathDevice(devices, index, restored)) : undefined;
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
      const reset = original && (() => {
        editPath((current) => {
          const next = replacePathDevice(current.devices, index, restoreDevice(current, index, original, stage.volume_position));
          return { ...current, devices: next, termination: terminalLoad(next, current.termination) };
        });
        setResetVersion((v) => v + 1);
      });
      const remove = () => {
        if (applyOrder(removed)) {
          if (original?.id) reidentify(original.id, null);
          choose("source");
        }
      };
      const actions = <DeviceActions name={name} disabled={disabled}
        reset={reset && { reason: resetReason, run: reset }}
        earlier={move(index - 1)} later={move(index + 1)}
        remove={{ reason: removeReason, run: remove }} />;
      const idBlocked = (id: string) => deviceIdProblem(devices, index, id);
      panel = device.kind === "load_box" ? (
        <LoadBoxPanel device={device} name={name} disabled={disabled} actions={actions} feeds={feeds} idBlocked={idBlocked} rename={rename}
          setLoad={(load) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, load } : current)}
          setPad={(pad_db) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, pad_db } : current)} />
      ) : (
        <Fragment key={`${device.id}-${resetVersion}`}>
          <DevicePanel device={device} name={name} dcBlock={stage.dc_block} position={position} presets={layers}
            follows={driveFollows(path, position, index)} disabled={disabled} end={end}
            amp={index === ampAt ? {
              gain: stage.amp_gain ?? "unity", protection: stage.amp_protection ?? "off", clipDb, fromDb, measured,
              setGain: (gain) => setAmpSetting("amp_gain", gain, "unity"),
              setProtection: (protection) => setAmpSetting("amp_protection", protection, "off"),
            } : undefined}
            fit={{
              controller: circuitFit, solverRateHz, load: fitLoad,
              isolated: coupledIndex(replacePathDevice(devices, index, { ...device, active_model: "circuit" }), index, stage.volume_position) >= 0,
            }}
            blocked={(candidate) => routeProblem(replacePathDevice(devices, index, candidate))}
            cancelCurve={cancelCurve}
            pickCurve={(layer) => {
              const { approximation } = fittedDevice(device.output.level, layer);
              const next = { ...device, approximation, active_model: "approximation" as const };
              if (layer.kind === "chebyshev" && device.id) {
                return applyStockCurve(replacePathDevice(devices, index, next), device.id);
              }
              updateAt(index, () => next);
              return Promise.resolve(true);
            }}
            idBlocked={idBlocked} rename={rename} setRate={(rate) => setRateAt(index, rate)}
            setPosition={setPosition} actions={actions} feeds={feeds}
            connection={previousLine ? {
              ohm: device.incomingOhm, disabled, from: names[index - 1] ?? "the Source",
              set: (incomingOhm) => updateAt(index, (current) => ({ ...current, incomingOhm })),
            } : undefined}
            set={(fn, mode) => updateAt(index, (current) => current.kind === "amplifier" ? fn(current) : current, mode)} />
        </Fragment>
      );
    }
  }

  return (
    <>
      <SignalStrip path={path} names={names} groups={groups} position={position}
        ampGain={stage.amp_gain} ampProtection={stage.amp_protection} ampAt={ampAt}
        disabled={disabled} sel={sel} collapsed={collapsed} toggle={toggle} setPosition={setPosition}
        systemName={systemName} edited={edited} />
      {error && <p className="stage-note" role="status">{error}</p>}
      <PlacementNotice placement={placement} />
      {!collapsed && <section className="sp-panel" aria-label="Selected slot">{panel}</section>}
    </>
  );
}

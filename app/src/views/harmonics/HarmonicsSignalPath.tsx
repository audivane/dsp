// The Harmonics signal path: one strip in signal order (Recording, the
// virtual DAC, preamps, the power amp, the load) with the volume shown where
// it sits, and a wide panel below for the selected slot, its parts in
// columns. All edits go through the path model (harmonicsDevices.ts).

import { useGainStaging } from "./GainStaging";
import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { CircuitPreset, CircuitSolverRate, HarmonicsClipDevice, HarmonicsConfig, HarmonicsPreset, HarmonicsVolumePosition } from "../../api/generated";
import { deepEqual } from "../../lib/chain";
import { defaultHarmonics, harmonicsDeviceName } from "../../lib/effects";
import {
  amplifierInputImpedance, configFromPath, coupledIndex, deviceIdProblem, finalLoadName, fittedDevice, freshId, knobIndex, movePathDevice,
  pathFromConfig, renamePathDevice, replacePathDevice, restoreDevice, terminalLoad, wiringProblem, type Amplifier, type HarmonicsPath, type PathDevice,
} from "../../lib/harmonics/harmonicsDevices";
import { deviceOwner } from "../../lib/harmonics/listen";
import { fitterLoadName, loadName } from "../../lib/harmonics/outputStage";
import { type clipPointText, driveFollows, slotRole, stripGroups, volumePosition, withDevicePot } from "../../lib/harmonics/signalPath";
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
import { SignalList } from "./HarmonicsSignalList";
import { Chevron } from "../../components/Icons";
import type { LayoutClass } from "../../lib/layoutClass";
import { PlacementNotice, type Placement } from "./HarmonicsPlacement";
import { rememberedLoads } from "../../lib/harmonics/harmonicsEffects";
import { DEFAULT_LINE_LOAD, DEFAULT_POWER_LOAD } from "../../lib/harmonics/harmonicsDevices";
import { pathLoads } from "../../lib/harmonics/customCircuit";

export { protectionText } from "./HarmonicsPathDevicePanel";
export type { Sel } from "./HarmonicsSignalStrip";

type Mode = "drag" | "commit";

/** Where the amp's Gain switch and protection show: the power amp, else the last gain device. */
function ampIndex(path: HarmonicsPath): number {
  const roles = path.devices.map(slotRole);
  const power = roles.lastIndexOf("power");
  return power >= 0 ? power : roles.lastIndexOf("preamp");
}

/** A temporary line-only path must not discard the listener's speaker load. */
function reconnect(path: HarmonicsPath, devices: PathDevice[]): HarmonicsPath {
  const termination = terminalLoad(devices, path.termination);
  if (termination.kind === path.termination.kind) return { ...path, devices };
  const saved = rememberedLoads()[termination.kind];
  if (saved?.sections?.length === 1 && saved.impedance) {
    if (termination.kind === "speaker") termination.load = saved.impedance;
    else if (saved.impedance.kind === "resistor") termination.impedance_ohm = saved.impedance.ohm;
    return { ...path, devices, termination, terminalPeak: saved.peak ?? path.terminalPeak,
      terminalTransfer: saved.sections[0].transfer };
  }
  return { ...path, devices, termination, terminalTransfer: { kind: "flat" } };
}

function importLoads(next: PathDevice | undefined, path: HarmonicsPath) {
  if (next) return pathLoads(next, path);
  const saved = rememberedLoads();
  return {
    line: saved.line?.impedance ?? { kind: "resistor" as const, ohm: DEFAULT_LINE_LOAD },
    speaker: saved.speaker?.impedance ?? DEFAULT_POWER_LOAD,
    ...pathLoads(undefined, path),
  };
}

/** Who the slot indices belong to: the system and the device ids and kinds in order. */
function slotsOwner(config: HarmonicsConfig, path: HarmonicsPath | undefined): string | null {
  return path ? JSON.stringify([config.system ?? null, path.devices.map((d) => [d.id ?? null, d.kind])]) : null;
}

export function SignalPath({ placement, stage, path, origin, reidentify, presets, circuitPresets, solverRateHz, disabled, edit: commit, end, sel, setSel, systemName, edited, clip, probeInfo, measurements, firstCompression, fromDb, measured, generation, layout = "wide" }: {
  /** Volume placement guards and level note. */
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
  clip: ReturnType<typeof clipPointText>;
  probeInfo: string;
  measurements?: HarmonicsClipDevice[];
  firstCompression?: string;
  fromDb: number | null | undefined;
  measured: boolean;
  /** Counts system loads and resets in this page. */
  generation: { readonly current: number };
  /** Compact: the slots as a list, a slot's panel as a detail. Medium: the strip while it fits, else the list. */
  layout?: LayoutClass;
}) {
  const { edit, controls, outputControl, notice } = useGainStaging(stage, path, commit, generation, disabled);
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
  // The list: the strip's width when it last overflowed, the list's width now.
  const [stripNeeds, setStripNeeds] = useState<number | null>(null);
  const [listWidth, setListWidth] = useState(0);
  const onListWidth = useCallback((w: number) => setListWidth(w), []);
  // The strip reports the room it has too: the list's width is only known
  // while the list shows, and would be stale after the window narrowed again.
  const onStripOverflow = useCallback((need: number, available: number) => {
    setStripNeeds(need);
    setListWidth(available - 4);
  }, []);
  // The strip box is 4 px wider than the list (its negative margins for the selected slot's ring).
  const listMode = layout === "compact" || (layout === "medium" && stripNeeds !== null && listWidth + 4 < stripNeeds);
  const [detail, setDetail] = useState(false);
  // Preserve the open editor and its local state across width breakpoints.
  const [previousList, setPreviousList] = useState(listMode);
  if (previousList !== listMode) {
    setPreviousList(listMode);
    if (listMode) setDetail(!collapsed);
  }
  const showDetail = listMode && detail;
  // Back returns focus to the row the detail was opened from (or the slot shown, after an add or a remove).
  const refocus = useRef<Sel | null>(null);
  const listRoot = useRef<HTMLDivElement>(null);
  const detailHead = useRef<HTMLButtonElement>(null);
  const openDetail = (key: Sel) => {
    choose(key);
    setDetail(true);
  };
  const back = (to: Sel = sel) => {
    cancelCurve();
    if (to !== sel) setSel(to);
    refocus.current = to;
    setDetail(false);
  };
  useLayoutEffect(() => {
    if (!listMode) return;
    if (showDetail) {
      // The row tapped is gone: focus goes to Back, at the top of the detail.
      const b = detailHead.current;
      b?.focus({ preventScroll: true });
      if (b && b.getBoundingClientRect().top < 0) b.scrollIntoView({ block: "start" });
      return;
    }
    const to = refocus.current;
    if (to === null) return;
    refocus.current = null;
    const row = listRoot.current?.querySelector<HTMLElement>(`[data-sel="${CSS.escape(to)}"]`);
    row?.focus({ preventScroll: true });
    row?.scrollIntoView({ block: "nearest" });
  }, [listMode, showDetail]);
  const circuitFit = useCircuitFit(stage);
  const originalConfig = origin?.config;
  const originDevices = useMemo(() => originalConfig ? pathFromConfig(originalConfig)?.devices : undefined, [originalConfig]);
  const { devices } = path;
  const layers = presets ?? [];
  const names = devices.map((device) => harmonicsDeviceName(device, layers, circuitPresets));
  const position = volumePosition(stage);
  const groups = stripGroups(path);

  // Path writes go by slot index. Each carries the page generation and the slots (system, device ids and kinds in
  // order) this render shows, and lands only while both still hold, so a write still settling (a field committing on
  // blur, a curve import) never lands on a system or preset loaded meanwhile, from this page or elsewhere.
  const shownGeneration = generation.current;
  const shownSlots = slotsOwner(stage, path);
  const sameGeneration = () => generation.current === shownGeneration;
  /** Whether the store still shows this render's slots: for side effects that must match a queued write. */
  const live = () => {
    // As the view and its edits: no stage yet edits the defaults.
    const now = store().stage("harmonics") ?? defaultHarmonics();
    return sameGeneration() && slotsOwner(now, pathFromConfig(now)) === shownSlots;
  };
  const editSlots = (change: (config: HarmonicsConfig, path: HarmonicsPath) => HarmonicsConfig, mode?: Mode) => {
    if (!sameGeneration()) return;
    edit((current) => {
      const path = pathFromConfig(current);
      if (!path || !sameGeneration() || slotsOwner(current, path) !== shownSlots) return current;
      return change(current, path);
    }, mode);
  };
  const editPath = (change: (path: HarmonicsPath) => HarmonicsPath, mode?: Mode) => editSlots((current, path) => {
    const next = change(path);
    if (next.termination.kind === "speaker" && next.terminalOhm) return current;
    return wiringProblem(next.devices, knobIndex(next.devices, current.volume_position)) ? current : configFromPath(next, current);
  }, mode);
  const updateAt = (index: number, fn: (device: PathDevice) => PathDevice, mode?: Mode) =>
    editPath((current) => {
      const devices = replacePathDevice(current.devices, index, fn(current.devices[index]));
      return reconnect(current, devices);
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
  /** Reorder, insert or remove: checked on the devices shown, applied to the devices current when it lands. */
  const applyOrder = (change: (devices: readonly PathDevice[]) => PathDevice[]) => {
    if (!live()) return false;
    const problem = routeProblem(change(devices));
    setError(problem);
    if (problem) return false;
    editPath((current) => {
      const next = change(current.devices);
      return reconnect(current, next);
    });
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
      ...reconnect(path, next), enabled: base.enabled,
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
    const insert = (devices: readonly PathDevice[]) => {
      const next = [...devices.slice(0, at), placed, ...devices.slice(at)];
      const adjacent = next[coupledIndex(next, at, stage.volume_position)];
      if (placed.kind !== "amplifier" || !placed.circuit || adjacent?.kind !== "amplifier") return next;
      const solver_rate = adjacent.circuit?.solver_rate;
      return replacePathDevice(next, at, { ...placed, circuit: { ...placed.circuit, ...(solver_rate ? { solver_rate } : {}) } });
    };
    if (placed.kind === "amplifier" && placed.approximation?.layers[0]?.kind === "chebyshev" && !placed.approximation.circuit_fit) {
      void applyStockCurve(insert(devices), placed.id).then((applied) => {
        if (applied) choose(`dev:${placed.id}`);
      });
    } else if (applyOrder(insert)) choose(`dev:${placed.id}`);
  };
  // Moving the knob between two coupled circuits separates them: the shared placement refuses a move that leaves the path unplayable.
  const setPosition = (next: HarmonicsVolumePosition) => setError(placement.move(next));

  const setAmpSetting = <K extends "amp_gain" | "amp_protection">(key: K, value: HarmonicsConfig[K], none: HarmonicsConfig[K]) => edit((c) => {
    const { [key]: _old, ...rest } = c;
    void _old;
    return (value === none ? rest : { ...rest, [key]: value }) as HarmonicsConfig;
  });
  const ampAt = ampIndex(path);
  const beforeVolume = devices.some((d, i) => d.kind === "amplifier" && d.active_model === "circuit" && d.circuit?.model.kind === "custom" && !driveFollows(path, position, i));
  const limiterReason = position.kind === "after_harmonics"
    ? "Move volume before the amp to enable protection."
    : beforeVolume
      ? "Move volume before the custom circuit."
      : undefined;

  let panel: ReactNode;
  if (sel === "source") panel = <SourcePanel source={path.source} dcBlock={stage.dc_block} disabled={disabled}
    setPeak={(peak_v) => editPath((p) => ({ ...p, source: { ...p.source, peak_v } }))}
    setImpedance={(impedance_ohm) => editPath((p) => ({ ...p, source: { ...p.source, impedance_ohm } }))}
    setDcBlock={(dc_block) => edit((c) => ({ ...c, dc_block }))} />;
  else if (sel === "volume") {
    panel = <VolumePanel path={path} names={names} position={position} disabled={disabled} setPosition={setPosition} clip={clip} probeInfo={probeInfo} firstCompression={firstCompression}
      setDevicePot={(index, pot) => updateAt(index, (current) => current.kind === "amplifier" ? withDevicePot(current, pot) : current)} />;
  } else if (sel === "load") panel = <LoadPanel outputControl={outputControl} termination={path.termination} terminalPeak={path.terminalPeak} disabled={disabled}
    setTermination={(termination) => editPath((p) => ({ ...p, termination }))}
    setPeak={(terminalPeak) => editPath((p) => ({ ...p, terminalPeak }))} />;
  else if (sel.startsWith("add:")) {
    const kind = sel.slice(4) as "rec" | "pre" | "power";
    const at = kind === "rec" ? groups.recording.length : kind === "pre" ? groups.addPreAt : devices.length;
    panel = <AddPanel kind={kind} presets={layers} disabled={disabled} loads={importLoads(devices[at], path)}
      blocked={(device) => routeProblem([...devices.slice(0, at), device, ...devices.slice(at)])}
      onAdd={(device) => insertAt(at, device)} onCancel={() => (listMode ? back() : choose("source"))} cancelCurve={cancelCurve} />;
  } else {
    const id = sel.slice(4);
    const index = devices.findIndex((device) => device.id === id);
    const device = devices[index];
    if (!device) panel = <p className="stage-note pn-pad">{listMode ? "Select a slot in the list." : "Select a slot in the strip."}</p>;
    else {
      const name = names[index];
      const role = slotRole(device);
      const removed = devices.filter((_, at) => at !== index);
      const removeReason = knobProblem(removed);
      const canMove = role === "preamp";
      const move = (to: number) => {
        if (!canMove || !devices[to] || slotRole(devices[to]) !== "preamp") return;
        return { reason: knobProblem(movePathDevice(devices, index, to)), run: () => applyOrder((current) => movePathDevice(current, index, to)) };
      };
      const original = originDevices?.find(({ id }) => {
        if (!id || !device.id || !origin) return false;
        return (Object.hasOwn(origin.deviceIds, id) ? origin.deviceIds[id] : id) === device.id;
      });
      const restored = original && restoreDevice(path, index, original, stage.volume_position);
      const resetReason = restored ? routeProblem(replacePathDevice(devices, index, restored)) : undefined;
      const rename = (next: string) => {
        if (!live()) return;
        if (original?.id) reidentify(original.id, next);
        editSlots((current) => renamePathDevice(current, index, next));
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
          return reconnect(current, next);
        });
        setResetVersion((v) => v + 1);
      });
      const remove = () => {
        if (applyOrder((current) => current.filter((_, at) => at !== index))) {
          if (original?.id) reidentify(original.id, null);
          if (listMode) back("source");
          else choose("source");
        }
      };
      const actions = <DeviceActions name={name} disabled={disabled}
        reset={reset && { reason: resetReason, run: reset }}
        earlier={move(index - 1)} later={move(index + 1)}
        remove={{ reason: removeReason, run: remove }} />;
      const idBlocked = (id: string) => deviceIdProblem(devices, index, id);
      // A device edit reaches the device it began on or nothing: by id, with the owner and generation this render
      // shows, so a write still settling (a throttled drag step, a wheel pause, an unmount commit) never lands on a
      // system or preset loaded meanwhile, from this page or elsewhere.
      const owner = device.id ? deviceOwner(stage, path, device.id) : null;
      const setDevice = (fn: (device: Amplifier) => Amplifier, mode?: Mode) => {
        if (device.id && owner !== null && sameGeneration()) editDeviceById(edit, device.id, fn, mode, { owner, generation: sameGeneration });
      };
      panel = device.kind === "load_box" ? (
        <LoadBoxPanel device={device} name={name} disabled={disabled} actions={actions} feeds={feeds} idBlocked={idBlocked} rename={rename}
          setLoad={(load) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, load } : current)}
          setPad={(pad_db) => updateAt(index, (current) => current.kind === "load_box" ? { ...current, pad_db } : current)} />
      ) : (
        <Fragment key={`${device.id}-${resetVersion}`}>
          <DevicePanel device={device} name={name} measurement={measurements?.find(m => m.device === device.id)}
            probeInfo={probeInfo} firstCompression={firstCompression} dcBlock={stage.dc_block} position={position} presets={layers}
            follows={driveFollows(path, position, index)} disabled={disabled} end={end}
            amp={index === ampAt ? {
              controls, limiterReason, gain: stage.amp_gain ?? "unity", protection: stage.amp_protection ?? "off", fromDb, measured,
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
              setDevice(() => next);
              return Promise.resolve(true);
            }}
            idBlocked={idBlocked} rename={rename} setRate={(rate) => setRateAt(index, rate)}
            setPosition={setPosition} actions={actions} feeds={feeds} loads={importLoads(next, path)}
            connection={previousLine ? {
              ohm: device.incomingOhm, disabled, from: names[index - 1] ?? "the Source",
              set: (incomingOhm) => setDevice((current) => ({ ...current, incomingOhm })),
            } : undefined}
            set={setDevice} />
        </Fragment>
      );
    }
  }

  const slotName = sel === "source" ? "Virtual DAC" : sel === "volume" ? "Volume" : sel === "load" ? "Load" : sel.startsWith("add:") ? "Add a device"
      : names[devices.findIndex((d) => d.id === sel.slice(4))] ?? "Slot";
  return (
    <div className={listMode ? "sp-list-mode" : "sp-strip-mode"} ref={listRoot}>
      {listMode ? (
        showDetail ? (
          <div className="sp-detail-bar">
            <button type="button" ref={detailHead} className="btn small sp-back" onClick={() => back()} aria-label={`Back to the signal path (from ${slotName})`}>
              <Chevron className="flip" />
              Signal path
            </button>
            <span className="sp-detail-name">{slotName}</span>
          </div>
        ) : (
          <SignalList path={path} names={names} groups={groups} position={position}
            ampGain={stage.amp_gain} ampProtection={stage.amp_protection} ampAt={ampAt}
            disabled={disabled} sel={sel} open={openDetail} systemName={systemName} edited={edited}
            onWidth={layout === "medium" ? onListWidth : undefined} />
        )
      ) : (
        <SignalStrip path={path} names={names} groups={groups} position={position}
          ampGain={stage.amp_gain} ampProtection={stage.amp_protection} ampAt={ampAt}
          disabled={disabled} sel={sel} collapsed={collapsed} toggle={toggle} setPosition={setPosition}
          systemName={systemName} edited={edited} onOverflow={layout === "medium" ? onStripOverflow : undefined} />
      )}
      {notice}
      {error && <p className="stage-note" role="status">{error}</p>}
      <PlacementNotice placement={placement} />
      {(listMode ? showDetail : !collapsed) && <section className="sp-panel" aria-label="Selected slot">{panel}</section>}
    </div>
  );
}

/** Edit one device by its id inside the queued edit (never by a slot index that may have moved), keeping every wiring guard. */
function editDeviceById(edit: Edit, id: string, fn: (device: Amplifier) => Amplifier, mode: Mode | undefined, guard: { owner: string; generation: () => boolean }): void {
  edit((current) => {
    const p = pathFromConfig(current);
    const index = p ? p.devices.findIndex((d) => d.id === id) : -1;
    const device = p?.devices[index];
    if (!p || device?.kind !== "amplifier") return current;
    if (!guard.generation() || deviceOwner(current, p, id) !== guard.owner) return current;
    const next = fn(device);
    if (next === device) return current;
    const devices = replacePathDevice(p.devices, index, next);
    const updated = reconnect(p, devices);
    if (updated.termination.kind === "speaker" && p.terminalOhm) return current;
    if (wiringProblem(devices, knobIndex(devices, current.volume_position))) return current;
    return configFromPath(updated, current);
  }, mode);
}

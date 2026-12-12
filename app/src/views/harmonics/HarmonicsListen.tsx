// Harmonics Listen: Main volume, where it sits and the amp's gain above the
// devices in signal order, each with its control offset on one signed
// scale, and an inspector for the selected device. Edit holds the parts and
// the wiring; both edit the same config through the same guards.

import "../../styles/harmonics-listen.css";
import { createElement, useRef, useState, type KeyboardEvent } from "react";
import type { AmpGain, CircuitPreset, HarmonicsConfig, HarmonicsPreset, HarmonicsVolumePosition } from "../../api/generated";
import { FineSlider } from "../../components/FineSlider";
import { Seg } from "../../components/Seg";
import { InlineError } from "../../components/StageParts";
import { useVolumeModel } from "../../components/TopBar";
import { harmonicsDeviceName } from "../../lib/effects";
import { fmtDb, fmtLevelDb } from "../../lib/format";
import {
  configFromPath, finalLoadName, knobIndex, pathFromConfig, replacePathDevice, terminalLoad, wiringProblem,
  type Amplifier, type HarmonicsPath, type PathDevice,
} from "../../lib/harmonics/harmonicsDevices";
import {
  AMP_GAIN_DB, capturePin, controlOffsets, deviceOwner, shortHash, isPlaybackAmp, livePin, offsetScale, pinBlocked, pinMatches, placementProblem, scalePct, sumDb,
  type Drive, type ListenPin, type OffsetRow, type TrimState,
} from "../../lib/harmonics/listen";
import { loadName } from "../../lib/harmonics/outputStage";
import { positionText, potDevices, ROLE_NAME, volumePosition } from "../../lib/harmonics/signalPath";
import { clipMarks } from "../../lib/volume/volumeSettings";
import { useApp } from "../../store/store";
import type { VolumeGesture } from "../../store/store";
import { editedFromFit } from "./HarmonicsApproximation";
import { CircuitFitAccuracy, useCircuitFit } from "./HarmonicsCircuitFit";
import type { Edit } from "./HarmonicsEdit";
import { listenPin, useListenPin } from "./HarmonicsListenPin";
import { DbTrim } from "./HarmonicsPathDevicePanel";
import { PlacementNotice, type Placement } from "./HarmonicsPlacement";
import type { Sel } from "./HarmonicsSignalStrip";

type Mode = "drag" | "commit";

/**
 * What a queued device edit must still find when it lands: the same owner
 * (`deviceOwner`), and for a trim step the value the step replaces (a
 * compare-and-set: a step already applied is a no-op, a trim someone else
 * set is never overwritten).
 */
export type DeviceGuard = { owner: string; trim?: { from: number; to: number }; generation?: () => boolean };

/** Edit one device by its id inside the queued edit (never by a slot index that may have moved), keeping every wiring guard. */
export function editDeviceById(edit: Edit, id: string, fn: (device: Amplifier) => Amplifier, mode?: Mode, guard?: DeviceGuard): void {
  edit((current) => {
    const p = pathFromConfig(current);
    const index = p ? p.devices.findIndex((d) => d.id === id) : -1;
    const device = p?.devices[index];
    if (!p || device?.kind !== "amplifier") return current;
    if (guard) {
      if (guard.generation && !guard.generation()) return current;
      if (deviceOwner(current, p, id) !== guard.owner) return current;
      const at = device.trim_db ?? 0;
      if (guard.trim && at !== guard.trim.from && at !== guard.trim.to) return current;
    }
    const next = fn(device);
    if (next === device) return current;
    const devices = replacePathDevice(p.devices, index, next);
    const termination = terminalLoad(devices, p.termination);
    if (termination.kind === "speaker" && p.terminalOhm) return current;
    if (wiringProblem(devices, knobIndex(devices, current.volume_position))) return current;
    return configFromPath({ ...p, devices, termination }, current);
  }, mode);
}

/** The trim edit for one device: 0 dB leaves the field out. */
export const withTrim = (db: number) => (device: Amplifier): Amplifier => {
  const { trim_db: _t, ...rest } = device;
  void _t;
  return db === 0 ? rest : { ...rest, trim_db: db };
};

/**
 * The inspector for path device `index`, keyed by that device's owner
 * (editor generation, system, topology, loads, the device itself) and with
 * every callback bound to it. Selecting another device, or another system
 * with a device of the same id, mounts a new inspector. A gesture still
 * settling (a wheel burst's pause, a held drag, the unmount's last commit)
 * reaches the device it began on or nothing: each callback checks the owner
 * is still current before it queues, and each queued edit checks it again
 * where it lands.
 */
export function inspectorElement({ stage, path, position, index, generation, generationNow, ownerNow, edit, editParts, ...rest }: {
  stage: HarmonicsConfig;
  path: HarmonicsPath;
  position: HarmonicsVolumePosition;
  index: number;
  /** The editor generation this render belongs to (system loads and resets). */
  generation: number;
  /** The generation now: read when a callback fires or a queued edit lands. */
  generationNow: () => number;
  /** The device's owner in the newest config (drafts included). */
  ownerNow: (id: string) => string | null;
  name: string;
  row: OffsetRow;
  master: number | null;
  pin: ListenPin | null;
  disabled: boolean;
  end: () => void;
  fit: ReturnType<typeof useCircuitFit>;
  next: string;
  edit: Edit;
  editParts: (sel: Sel) => void;
}) {
  const device = path.devices[index];
  const id = device.id;
  const owner = id ? deviceOwner(stage, path, id) : null;
  const sameGeneration = () => generationNow() === generation;
  const live = () => !!id && owner !== null && sameGeneration() && ownerNow(id) === owner;
  return createElement(Inspector, {
    ...rest,
    key: `${generation}:${id ?? `at-${index}`}:${owner === null ? "-" : shortHash(owner)}`,
    device,
    modelReason: (model: Amplifier["active_model"]) => {
      const candidate = device.kind === "amplifier" ? { ...device, active_model: model } : device;
      const devices = replacePathDevice(path.devices, index, candidate);
      return wiringProblem(devices, knobIndex(devices, position));
    },
    setModel: (model: Amplifier["active_model"]) => {
      if (live()) editDeviceById(edit, id!, (d) => d.active_model === model ? d : { ...d, active_model: model }, "commit", { owner: owner!, generation: sameGeneration });
    },
    setTrim: (db: number, mode: Mode, from: number) => {
      if (live()) editDeviceById(edit, id!, withTrim(db), mode, { owner: owner!, trim: { from, to: db }, generation: sameGeneration });
    },
    editParts: () => {
      if (id) editParts(`dev:${id}`);
    },
  });
}

const DRIVE_TEXT: Record<Drive, string> = {
  recording: "Fixed, part of the record",
  holds: "Holds its drive",
  volume: "Volume pot here",
  follows: "Follows the volume",
};

const GAIN_OPTIONS: [AmpGain, string, string][] = [
  ["unity", "0 dB", "The amp's own gain."],
  ["plus3", "+3 dB", "Louder at the same volume; the amp clips earlier on the volume."],
  ["plus6", "+6 dB", "Louder at the same volume; the amp clips earlier on the volume."],
];

/** The option value of a volume position in the select. */
const positionKey = (p: HarmonicsVolumePosition) => p.kind === "device" ? `device:${p.device}` : p.kind;

/** The device the Listen inspector shows: the selected one, else the final amplifier, else the last device. */
export function listenSelection(path: HarmonicsPath, sel: Sel): number {
  const id = sel.startsWith("dev:") ? sel.slice(4) : undefined;
  const at = id === undefined ? -1 : path.devices.findIndex((d) => d.id === id);
  if (at >= 0) return at;
  const amp = [...path.devices.keys()].reverse().find((i) => isPlaybackAmp(path.devices[i]));
  return amp ?? path.devices.length - 1;
}

/** The playback state that keeps Harmonics out of what is heard, in words (null: it plays, or a blind test hides it). */
export function playbackNote(s: { on: boolean; direct: boolean; dspOff: boolean; bPlaying: boolean; blind: boolean }): string | null {
  if (!s.on) return "Harmonics is off. These offsets apply once it is on.";
  if (s.blind) return null;
  if (s.dspOff) return "DSP is off: Harmonics is not in playback.";
  if (s.direct) return "Playing on Direct: Harmonics is not in playback.";
  if (s.bPlaying) return "Side B is playing. Listen shows side A.";
  return null;
}

export function HarmonicsListen({ stage, path, presets, circuitPresets, disabled, pending, blind, edit, end, sel, setSel, placement, editParts, generation, latest }: {
  /** Counts system loads and resets (read when a callback fires, so a late one sees a newer load). */
  generation: { readonly current: number };
  /** The newest config, drafts included. */
  latest: () => HarmonicsConfig;
  stage: HarmonicsConfig;
  path: HarmonicsPath;
  presets: readonly HarmonicsPreset[];
  circuitPresets: readonly CircuitPreset[];
  disabled: boolean;
  /** A change is still on its way to the engine. */
  pending: boolean;
  blind: boolean;
  edit: Edit;
  end: () => void;
  sel: Sel;
  setSel: (sel: Sel) => void;
  placement: Placement;
  editParts: (sel: Sel) => void;
}) {
  const { st, vs, v, epoch, begin, off, title, volTaper, volText } = useVolumeModel();
  const fresh = useApp((s) => s.volumeFresh);
  const settled = useApp((s) => s.volumeDraft === null);
  const direct = useApp((s) => s.status?.active_sink === "direct");
  const dspOff = useApp((s) => s.status ? !s.status.dsp_enabled : s.config ? !s.config.dsp_enabled : false);
  const bPlaying = useApp((s) => !!s.status?.ab?.enabled && s.status.ab.current === "b");
  const storedPin = useListenPin();
  const fit = useCircuitFit(stage);
  const rowRefs = useRef(new Map<number, HTMLButtonElement>());

  const master = fresh && v && vs ? v.volume_db : null;
  const muted = !!v?.muted;
  const position = volumePosition(stage);
  const gain = stage.amp_gain ?? "unity";
  const offsets = controlOffsets(path, position, gain);
  const names = path.devices.map((device) => harmonicsDeviceName(device, presets, circuitPresets));
  // HarmonicsView clears a pin that no longer compares; until then it is not shown.
  const pin = livePin(storedPin, stage, path, epoch);
  const selected = listenSelection(path, sel);
  const blocked = disabled ? "Harmonics is unavailable in this engine." : pinBlocked({ master, settled, draft: pending, path: true });
  const same = pin ? pinMatches(pin, stage, path, master) : false;
  const playback = playbackNote({ on: stage.enabled, direct, dspOff, bPlaying, blind });
  const hasAmp = path.devices.some(isPlaybackAmp);
  const knobMissing = offsets.knob === "missing";

  const values = [offsets.source, ...offsets.rows.map((r) => r.sum), offsets.load].map((s) => sumDb(s, master));
  const pinValues = pin ? [pin.source, pin.load, ...Object.values(pin.devices).map((d) => d.sum)] : [];
  const scale = offsetScale([...values, ...pinValues]);

  const setGain = (next: AmpGain) => edit((c) => {
    const { amp_gain: _old, ...rest } = c;
    void _old;
    return next === "unity" ? rest : { ...rest, amp_gain: next };
  });
  const [problem, setProblem] = useState<string>();
  const move = (to: HarmonicsVolumePosition) => setProblem(placement.move(to));

  type PositionOption = { key: string; to: HarmonicsVolumePosition; label: string; problem?: string };
  const options: PositionOption[] = [
    { key: "digital", to: { kind: "digital" }, label: positionText({ kind: "digital" }) },
    { key: "pot", to: position.kind === "pot" ? position : { kind: "pot" }, label: positionText({ kind: "pot" }) },
    ...potDevices(path).map((i): PositionOption => {
      const to: HarmonicsVolumePosition = { kind: "device", device: path.devices[i].id! };
      return { key: positionKey(to), to, label: `${names[i]} pot` };
    }),
    { key: "after_harmonics", to: { kind: "after_harmonics" }, label: positionText({ kind: "after_harmonics" }) },
  ];
  const positions = options.map((option) => ({ ...option, problem: placementProblem(path.devices, option.to) }));
  const currentKey = positionKey(position);
  if (!positions.some((p) => p.key === currentKey)) positions.push({ key: currentKey, to: position, label: "Unavailable position", problem: "Not in the path" });

  const focusRow = (index: number) => {
    const device = path.devices[index];
    if (!device?.id) return;
    setSel(`dev:${device.id}`);
    rowRefs.current.get(index)?.focus();
  };
  const onRowKey = (event: KeyboardEvent<HTMLDivElement>) => {
    const ids = path.devices.flatMap((d, i) => d.id ? [i] : []);
    const at = ids.indexOf(selected);
    const to = event.key === "ArrowDown" ? ids[Math.min(ids.length - 1, at + 1)]
      : event.key === "ArrowUp" ? ids[Math.max(0, at - 1)]
        : event.key === "Home" ? ids[0] : event.key === "End" ? ids.at(-1) : undefined;
    if (to === undefined) return;
    event.preventDefault();
    focusRow(to);
  };

  const recordingRows = offsets.rows.filter((r) => r.role === "recording");
  const playRows = offsets.rows.filter((r) => r.role !== "recording");
  const device = path.devices[selected];
  const selectedRow = offsets.rows[selected];

  return (
    <div className="hl" aria-label="Listen">
      <section className="hl-deck" aria-label="Listening controls">
        <div className="hl-ctl hl-master" title={off ? title : undefined}>
          <span className="hl-label">
            <label htmlFor="harm-listen-vol">Main volume</label>
            {muted && <span className="tag warn">Muted</span>}
            {master !== null && !settled && <span className="tag" title="The engine has not confirmed this level yet.">Pending</span>}
          </span>
          <FineSlider key={`harm-vol-${epoch}`} id="harm-listen-vol" label="Main volume" value={master} taper={volTaper}
            disabled={off} text={master === null ? "-" : volText} title={off ? title : "Main volume, the same control as the top bar's."}
            marks={blind ? undefined : clipMarks(vs)} onBegin={begin}
            onChange={(db, mode, g) => st.setVolume({ volume_db: db }, mode, g as VolumeGesture | null)} />
        </div>
        <div className="hl-ctl">
          <label className="hl-label" htmlFor="harm-listen-pos">Volume position</label>
          <select id="harm-listen-pos" className="plain" value={currentKey} disabled={disabled} onChange={(e) => {
            const option = positions.find((p) => p.key === e.target.value);
            if (option) move(option.to);
          }}>
            {positions.map((p) => <option key={p.key} value={p.key} disabled={!!p.problem && p.key !== currentKey} title={p.problem}>{p.label}</option>)}
          </select>
        </div>
        {hasAmp && <div className="hl-ctl">
          <span className="hl-label" id="harm-listen-gain">Amp gain</span>
          <Seg<AmpGain> label="Amp gain" value={gain} disabled={disabled} onChange={setGain} options={GAIN_OPTIONS} />
        </div>}
      </section>
      {problem && <p className="stage-note hl-problem" role="status">{problem}</p>}
      <PlacementNotice placement={placement} />
      {playback && <p className="notice hl-playback" role="status">{playback}</p>}

      <div className="hl-grid">
        <section className="hl-offsets" aria-labelledby="hl-offsets-title">
          <div className="hl-head">
            <h2 id="hl-offsets-title">Control offsets</h2>
            {pending && <span className="tag">Not yet applied</span>}
            <span className="hl-keys" aria-hidden="true"><span><i className="cur" />Current</span>{pin && <span><i className="pin" />Pinned</span>}<span>dB</span></span>
            <span className="hl-pin-ctl">
              {pin ? <>
                <button type="button" className="btn small" disabled={!!blocked || same} title={blocked ?? (same ? "Nothing changed since the pin." : "Pin the current controls instead")}
                  onClick={() => master !== null && listenPin.set(capturePin(stage, path, master, muted, epoch))}>Replace pin</button>
                <button type="button" className="btn small" onClick={() => listenPin.set(null)}>Clear pin</button>
              </> : (
                <button type="button" className="btn small" disabled={!!blocked} title={blocked ?? "Keep these values as markers to compare with. Pinning changes nothing."}
                  onClick={() => master !== null && listenPin.set(capturePin(stage, path, master, muted, epoch))}>Pin for comparison</button>
              )}
            </span>
          </div>
          {pin && <p className="hl-pinned" role="status">
            Pinned: Main {fmtLevelDb(pin.master, true)} dB{pin.muted ? " (muted)" : ""}, {positionLabel(pin.position, path, names)}, gain {fmtDb(AMP_GAIN_DB[pin.gain], 0)} dB
          </p>}
          <div className="hl-chart">
            <div className="hl-axis" aria-hidden="true">
              <span className="hl-axis-k">Device</span>
              <span className="hl-ticks">{scale.ticks.map((t) => <span key={t} style={{ left: `${scalePct(scale, t)}%` }}>{t === 0 ? "0" : fmtDb(t, 0)}</span>)}</span>
              <span className="hl-axis-k r">Now{pin ? " / pin" : ""}</span>
            </div>
            <div className="hl-rows" role="group" aria-label="Devices in signal order" onKeyDown={onRowKey}>
              {recordingRows.map((row) => rowNode(row))}
              <Point label="Source" detail={knobMissing ? "Volume position unavailable" : sourceDetail(position)} sum={values[0]} pin={pin?.source} scale={scale} />
              {playRows.map((row) => rowNode(row))}
              <Point label="Load" detail={loadDetail(path, offsets.after, master)} sum={values.at(-1) ?? null} pin={pin?.load} scale={scale} />
            </div>
          </div>
          <p className="hl-foot">
            {master === null ? "Main volume is unknown, so offsets that include it are blank. "
              : !settled ? "Main volume change pending: offsets that include it use the requested level. " : ""}
            Sums of Main, gain and trims relative to open trims, Main at 0 dB and unity gain. Actual loudness, loading, circuit gain, sensitivity, pads, matching and headroom are not counted.
          </p>
        </section>

        {device && selectedRow && inspectorElement({
          stage, path, position, index: selected, generation: generation.current, generationNow: () => generation.current,
          ownerNow: (id) => {
            const now = latest();
            return deviceOwner(now, pathFromConfig(now), id);
          }, name: names[selected], row: selectedRow, master, pin, disabled, end, fit, edit, editParts,
          next: names[selected + 1] ?? finalLoadName(path.termination),
        })}
      </div>
      <InlineError slot="harmonics" />
    </div>
  );

  function rowNode(row: OffsetRow) {
    const d = path.devices[row.index];
    const name = names[row.index];
    const now = sumDb(row.sum, master);
    const pinned = row.id ? pin?.devices[row.id] : undefined;
    const model = d.kind === "amplifier" ? (d.active_model === "circuit" ? "Circuit" : "Approximation") : `Pad ${fmtDb(-d.pad_db, 0)} dB, not counted`;
    const trim = trimText(row.trim);
    const label = [
      name, ROLE_NAME[row.role], model, DRIVE_TEXT[row.drive], trim,
      `offset ${now === null ? "unknown" : `${fmtDb(now, 1)} dB`}`,
      pin ? (pinned ? `pinned ${fmtDb(pinned.sum, 1)} dB` : "not in pin") : null,
    ].filter(Boolean).join(", ");
    return (
      <button key={row.id ?? row.index} ref={(el) => { if (el) rowRefs.current.set(row.index, el); else rowRefs.current.delete(row.index); }}
        type="button" className={"hl-row" + (row.drive === "volume" ? " vol" : "")} data-role={row.role}
        aria-pressed={row.index === selected} aria-label={label} tabIndex={row.index === selected ? 0 : -1}
        onClick={() => d.id && setSel(`dev:${d.id}`)}>
        <span className="hl-name">
          <span className="hl-role">{ROLE_NAME[row.role]}</span>
          <b>{name}</b>
          <small>{model}</small>
          <small className={"hl-tag " + row.drive}>{DRIVE_TEXT[row.drive]}{trim ? `, ${trim.toLowerCase()}` : ""}</small>
        </span>
        <Bar now={now} pin={pinned?.sum} scale={scale} />
        <span className="hl-val">
          <span className="now">{now === null ? "-" : fmtDb(now, 1)}</span>
          {pin && <small>{pinned ? fmtDb(pinned.sum, 1) : "Not in pin"}</small>}
          {pinned && d.kind === "amplifier" && pinned.model !== d.active_model && <small className="hl-diff">{pinned.model === "circuit" ? "Circuit" : "Approximation"} at pin</small>}
        </span>
      </button>
    );
  }
}

function positionLabel(position: HarmonicsVolumePosition, path: HarmonicsPath, names: string[]): string {
  if (position.kind !== "device") return positionText(position);
  const at = path.devices.findIndex((d) => d.id === position.device);
  return at >= 0 ? `${names[at]} pot` : positionText(position);
}

function sourceDetail(position: HarmonicsVolumePosition): string {
  switch (position.kind) {
    case "digital": return "Virtual DAC, Main and gain here";
    case "pot": return "Virtual DAC, then the passive pot";
    case "device": return "Virtual DAC";
    case "after_harmonics": return "Virtual DAC, gain here";
  }
}

function loadDetail(path: HarmonicsPath, after: boolean, master: number | null): string {
  const load = finalLoadName(path.termination);
  if (!after) return load;
  return `${load}, Main ${master === null ? "unknown" : `${fmtLevelDb(master, true)} dB`} after the path`;
}

/** A trim that does not apply, in words. */
export function trimText(trim: TrimState): string | null {
  if (trim.kind !== "skipped" || trim.db === 0) return null;
  return `Trim ${fmtDb(trim.db, 1)} dB inactive`;
}

function Bar({ now, pin, scale }: { now: number | null; pin?: number; scale: { min: number; max: number; ticks: number[] } }) {
  const zero = scalePct(scale, 0);
  const at = now === null ? null : scalePct(scale, now);
  return (
    <span className="hl-bar" aria-hidden="true">
      {scale.ticks.map((t) => <i key={t} className={"grid" + (t === 0 ? " zero" : "")} style={{ left: `${scalePct(scale, t)}%` }} />)}
      <span className="track">
        {at !== null && <b className={now! >= 0 ? "pos" : "neg"} style={{ left: `${Math.min(zero, at)}%`, width: `${Math.max(Math.abs(at - zero), 0.6)}%` }} />}
        {pin !== undefined && <em style={{ left: `${scalePct(scale, pin)}%` }} />}
      </span>
    </span>
  );
}

function Point({ label, detail, sum, pin, scale }: { label: string; detail: string; sum: number | null; pin?: number; scale: { min: number; max: number; ticks: number[] } }) {
  return (
    <div className="hl-point" role="note" aria-label={`${label}: ${detail}, offset ${sum === null ? "unknown" : `${fmtDb(sum, 1)} dB`}${pin === undefined ? "" : `, pinned ${fmtDb(pin, 1)} dB`}`}>
      <span className="hl-name"><b>{label}</b><small>{detail}</small></span>
      <Bar now={sum} pin={pin} scale={scale} />
      <span className="hl-val"><span className="now">{sum === null ? "-" : fmtDb(sum, 1)}</span>{pin !== undefined && <small>{fmtDb(pin, 1)}</small>}</span>
    </div>
  );
}

/** The stored fit's accuracy describes the current circuit and load: its hash is known now and matches, and the curve was not edited since. */
export function fitVerified(device: Amplifier, source: string | undefined): boolean {
  const fit = device.approximation?.circuit_fit;
  return !!fit?.accuracy && !!source && source === fit.source_hash && !editedFromFit(device.approximation);
}

/** What the fit says about the selected model, in words (selected: Direct, bypass, idle or side B may be what plays). */
export function fitText(device: Amplifier, source: string | undefined): string {
  const fit = device.approximation?.circuit_fit;
  const stale = !!fit && !!source && source !== fit.source_hash;
  if (device.active_model === "circuit") {
    if (!fit) return "Circuit model selected. No fitted approximation yet.";
    if (stale) return "Circuit model selected. The stored fit is from an earlier circuit or load.";
    return source ? "Circuit model selected. The stored fit matches this circuit." : "Circuit model selected. The stored fit is not verified yet.";
  }
  if (!fit) return device.circuit ? "Approximation selected, not fitted from the circuit." : "Approximation selected. No circuit model.";
  if (editedFromFit(device.approximation)) return "Approximation selected, edited after its fit. Fit accuracy no longer applies.";
  if (stale) return "Approximation selected, fitted to an earlier circuit or load.";
  return source ? "Approximation selected, fitted from this circuit." : "Approximation selected, fitted from the circuit, not verified yet.";
}

function Inspector({ device, name, row, master, pin, disabled, end, fit, next, modelReason, setModel, setTrim, editParts }: {
  device: PathDevice;
  name: string;
  row: OffsetRow;
  master: number | null;
  pin: ListenPin | null;
  disabled: boolean;
  end: () => void;
  fit: ReturnType<typeof useCircuitFit>;
  next: string;
  modelReason: (model: Amplifier["active_model"]) => string | undefined;
  setModel: (model: Amplifier["active_model"]) => void;
  /** `from`: the trim this step replaces (what the gesture showed or last sent). */
  setTrim: (db: number, mode: Mode, from: number) => void;
  editParts: () => void;
}) {
  const now = sumDb(row.sum, master);
  // The trim this gesture last sent (null between gestures).
  const sent = useRef<number | null>(null);
  const pinned = row.id ? pin?.devices[row.id] : undefined;
  const amp = device.kind === "amplifier" ? device : null;
  const source = amp?.id ? fit.sources?.[amp.id] : undefined;
  const circuitReason = amp ? modelReason("circuit") ?? (amp.circuit ? undefined : "No circuit model for this device yet. Build one in Edit.") : undefined;
  const approxReason = amp ? modelReason("approximation") ?? (amp.approximation ? undefined : "No approximation yet. Build one in Edit.") : undefined;
  return (
    <section className="hl-inspector" aria-labelledby="hl-insp-title">
      <div className="hl-insp-head">
        <div className="hl-insp-title">
          <span className="hl-role">{ROLE_NAME[row.role]}</span>
          <h2 id="hl-insp-title">{name}</h2>
        </div>
        {amp && <Seg<Amplifier["active_model"]> label={`Model for ${name}`} value={amp.active_model} disabled={disabled} onChange={setModel} options={[
          ["circuit", "Circuit", circuitReason, !!circuitReason],
          ["approximation", "Approximation", approxReason, !!approxReason],
        ]} />}
      </div>
      <dl className="hl-kv">
        <dt>Drive</dt><dd>{DRIVE_TEXT[row.drive]}</dd>
        <dt>Control offset</dt>
        <dd className="mono">{now === null ? "Unknown" : `${fmtDb(now, 1)} dB`}{pin && <span className="hl-pinv">{pinned ? `pin ${fmtDb(pinned.sum, 1)} dB` : "not in pin"}</span>}</dd>
        {pinned && amp && pinned.model !== amp.active_model && <><dt>Pinned model</dt><dd>{pinned.model === "circuit" ? "Circuit" : "Approximation"}</dd></>}
        <dt>Feeds</dt><dd>{next}</dd>
        {device.kind === "load_box" && <><dt>Load</dt><dd>{loadName(device.load)}</dd><dt>Pad</dt><dd className="mono">{fmtDb(-device.pad_db, 1)} dB, not counted</dd></>}
      </dl>
      {amp && row.trim.kind === "active" && (
        <div className="hl-trim">
          <span className="hl-label">Trim</span>
          <DbTrim id={`hl-trim-${amp.id}`} label={`Trim of ${name}`} value={row.trim.db} disabled={disabled} end={end} onChange={(db, mode) => {
            // Each step replaces what the gesture last sent, or what was shown when it began.
            const from = sent.current ?? (row.trim.kind === "active" ? row.trim.db : 0);
            sent.current = mode === "commit" ? null : db;
            setTrim(db, mode, from);
          }} />
        </div>
      )}
      <div className="hl-notes">
        {row.trim.kind === "skipped" && <p>{row.trim.by === "pot"
          ? `The passive pot sits at this input, so its stored trim (${fmtDb(row.trim.db, 1)} dB) does not apply. It applies again when the volume moves.`
          : `The volume turns this pot, so its stored trim (${fmtDb(row.trim.db, 1)} dB) does not apply. It applies again when the volume moves.`}</p>}
        {row.role === "recording" && <p>Recording devices play at the record's level, before the Source. Main, gain and trims do not reach them.</p>}
        {amp && <p className="hl-fit">
          {fitText(amp, source)}
          {fitVerified(amp, source) && <> <CircuitFitAccuracy fit={amp.approximation!.circuit_fit} source={source} /></>}
        </p>}
      </div>
      <div className="hl-insp-foot">
        <button type="button" className="link-btn" disabled={!device.id} onClick={editParts}>Edit parts and wiring</button>
      </div>
    </section>
  );
}

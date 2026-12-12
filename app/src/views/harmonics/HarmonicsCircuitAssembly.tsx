import { useId, useMemo, useRef, useState } from "react";
import type { CircuitModel } from "../../api/generated";
import { Plus } from "../../components/Icons";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { deepEqual } from "../../lib/chain";
import { parseNumber } from "../../lib/format";
import {
  assembleCircuit, circuitFamilies, circuitParts, circuitTopology, DEFAULT_CIRCUIT_LINE_LOAD, defaultCircuitPart, splitCircuit,
  circuitFieldProblem, circuitValue, optionalCircuitValue, ppSupplyProblem, referenceCircuitDevice, withTube,
  type CircuitAssembly, type CircuitFamily, type CircuitWire,
} from "../../lib/harmonics/harmonicsCircuitAssembly";
import { Row } from "./HarmonicsCircuitParts";

type Part = ReturnType<typeof circuitParts>[number];
type PartValues = CircuitAssembly["parts"][string];
type Field = Part["fieldDefinitions"][number];

const availableLayouts: Record<CircuitFamily, string> = {
  se_triode: "One driver, a single power triode and a gapped output transformer. Capacitor or direct grid coupling.",
  pp_triode: "A phase splitter driving two power triodes and a center-tapped output transformer.",
  pp_pentode: "A phase splitter driving two power pentodes, a center-tapped transformer and the global feedback loop.",
  ss_feedback: "A bipolar Class AB power amplifier with global feedback and a shared split-rail supply.",
  mosfet_follower: "A JFET input and a Class A MOSFET output, with a DC servo or an output coupling capacitor.",
  line_stage: "One gain triode, with an optional cathode bypass and cathode follower. A speaker or headphone output requires the follower.",
};

const terminals = new Map([["input", "Input"], ["output", "Output"]]);
const wireId = ({ kind, from, to }: CircuitWire) => `${kind}:${from}:${to}`;

const biasParts = ["driver_cathode", "driver_bypass", "power_cathode", "power_bypass"];

/** Parts a listener adds or removes; everything else comes with the circuit. Part to the parts that come and go with it. */
const OPTIONAL_PARTS: Partial<Record<CircuitFamily, Record<string, readonly string[]>>> = {
  line_stage: { bypass: ["bypass"], follower: ["follower", "follower_cathode"] },
};

/**
 * The assembly with every part its variant needs (defaults for any missing),
 * none it does not, and the variant's wires: a circuit is always fully
 * wired. The SE cathode set follows the power triode's Stage bias.
 */
function withParts(assembly: CircuitAssembly, given: CircuitAssembly["parts"]): CircuitAssembly {
  const { family } = assembly;
  const speaker = assembly.lineLoad?.kind === "output_stage";
  const parts = { ...given };
  if (family === "se_triode") {
    // Older cathode-biased SETs store their operating point as bias voltages.
    // Add physical parts when the user switches to cathode bias.
    const hasCathodeParts = biasParts.some((id) => Object.hasOwn(parts, id));
    const switchedToCathode = assembly.parts.power?.bias !== "cathode" && parts.power?.bias === "cathode";
    for (const id of biasParts) {
      if (parts.power?.bias !== "cathode") delete parts[id];
      else if (hasCathodeParts || switchedToCathode) parts[id] ??= defaultCircuitPart(family, id, speaker);
    }
  }
  if (family === "line_stage") {
    if (!parts.follower) delete parts.follower_cathode;
    else parts.follower_cathode ??= defaultCircuitPart(family, "follower_cathode", speaker);
  }
  const topology = circuitTopology(family, parts);
  for (const part of topology.parts) parts[part.id] ??= defaultCircuitPart(family, part.id, speaker);
  const used = new Set(topology.parts.map((part) => part.id));
  for (const id of Object.keys(parts)) if (!used.has(id)) delete parts[id];
  return { ...assembly, parts, wires: [...topology.wires] };
}

/** The signal flows down the page. Power and auxiliary parts sit to its side. */
export function CircuitDiagram({ assembly, parts, wires, names, selected, setSelected,
  flow, alignBranches, label = "Circuit diagram" }: {
  assembly: CircuitAssembly;
  parts: readonly Part[];
  wires: readonly CircuitWire[];
  names: ReadonlyMap<string, string>;
  selected: string | null;
  setSelected: (id: string | null) => void;
  flow?: (wire: CircuitWire) => boolean;
  alignBranches?: boolean;
  label?: string;
}) {
  const feedback = assembly.family === "mosfet_follower" && assembly.parts.coupling?.output_coupling !== "capacitor" ? "coupling" : "feedback";
  const shunts = assembly.family === "ss_feedback" ? [feedback, "input_bias", "miller", "zobel"] : [feedback];
  const isForward = flow ?? ((wire: CircuitWire) => wire.kind === "signal" && !shunts.includes(wire.from) && !shunts.includes(wire.to));
  const signal = wires.filter(isForward);
  const levels = new Map([["input", 0]]);
  for (let i = 0; i <= parts.length; i++) {
    for (const { from, to } of signal) {
      const previous = levels.get(from);
      if (previous !== undefined && !levels.has(to)) levels.set(to, previous + 1);
    }
  }
  const rows: string[][] = [];
  const side: string[] = [];
  for (const id of ["input", ...parts.map((part) => part.id), "output"]) {
    const level = levels.get(id);
    if (level === undefined) side.push(id);
    else (rows[level] ??= []).push(id);
  }
  const coordinates = new Map<string, { x: number; y: number }>();
  rows.forEach((row, level) => row.forEach((id, lane) => {
    const span = side.length > 0 ? 65 : 100;
    coordinates.set(id, { x: (lane + 0.5) * span / row.length, y: 24 + level * 52 });
  }));
  const sideIds = [...side.filter((id) => id.includes("supply")), ...side.filter((id) => !id.includes("supply"))];
  sideIds.forEach((id, index) => {
    const incoming = alignBranches ? wires.find((wire) => wire.to === id && !isForward(wire)) : undefined;
    const y = (incoming && coordinates.get(incoming.from)?.y) ?? 24 + index * 52;
    coordinates.set(id, { x: 83, y });
  });
  const height = Math.max(rows.length, side.length) * 52;
  return (
    <div className="harm-circuit-board" role="group" aria-label={label} tabIndex={0}>
      <div className="harm-circuit-board-inner" style={{ height }}>
        <svg aria-hidden="true" viewBox={`0 0 100 ${height}`} preserveAspectRatio="none">
          {assembly.wires.map((wire) => {
            const from = coordinates.get(wire.from);
            const to = coordinates.get(wire.to);
            if (!from || !to) return null;
            const middle = (from.y + to.y) / 2;
            const bus = wire.kind === "signal" ? 64 : 69 + (sideIds.indexOf(wire.from) + 1) % 3 * 3;
            const d = from.x === to.x
              ? `M${from.x} ${from.y} V${to.y}`
              : isForward(wire)
              ? `M${from.x} ${from.y} V${middle} H${to.x} V${to.y}`
              : `M${from.x} ${from.y} H${bus} V${to.y} H${to.x}`;
            return <path key={wireId(wire)} d={d} className={wire.kind} vectorEffect="non-scaling-stroke" />;
          })}
        </svg>
        {Array.from(coordinates, ([id, { x, y }]) => {
          const position = { left: `${x}%`, top: y };
          const name = names.get(id);
          return terminals.has(id) ? (
            <span key={id} className="harm-circuit-terminal" style={position}>{name}</span>
          ) : id in assembly.parts ? (
            <button key={id} type="button" className="harm-circuit-node" style={position}
              aria-label={`Edit ${name}`} aria-pressed={selected === id}
              onClick={() => setSelected(id)}>{name}</button>
          ) : (
            <span key={id} className="harm-circuit-node vacant" style={position} title={`Add ${name} from the component picker`}>{name}</span>
          );
        })}
      </div>
    </div>
  );
}

type Mode = "drag" | "commit";

export function CircuitField({ field, value, fallback, disabled, onChange, end }: {
  field: Field;
  value: unknown;
  fallback?: unknown;
  disabled: boolean;
  onChange: (value: unknown, mode?: Mode) => void;
  end?: () => void;
}) {
  const id = useId();
  const { min, max, label } = field;
  if (field.options) return (
    <div className="row" data-circuit-field={field.id}>
      <span className="k">{label}</span>
      <Seg label={label} value={typeof value === "string" ? value : null} disabled={disabled}
        options={field.options.map(({ value, label }) => [value, label])} onChange={(value) => onChange(value)} />
    </div>
  );
  if (min === undefined || max === undefined) return (
    <label className="check" data-circuit-field={field.id}>
      <input type="checkbox" checked={value === true} disabled={disabled} onChange={(event) => onChange(event.target.checked)} />
      <span>{label}</span>
    </label>
  );

  const numeric = typeof value === "number" && Number.isFinite(value) ? value : undefined;
  const log = min > 0 && max / min >= 100;
  const step = 10 ** Math.floor(Math.log10(log ? min / 5 : (max - min) / 200));
  const problem = circuitFieldProblem(field, value);
  return (
    <div className="harm-part-field" data-circuit-field={field.id}>
      {field.optional && fallback !== undefined && (
        <label className="check">
          <input type="checkbox" checked={value !== undefined} disabled={disabled}
            onChange={(event) => onChange(event.target.checked ? fallback : undefined)} />
          <span>Set {label.toLowerCase()}</span>
        </label>
      )}
      {(!field.optional || value !== undefined) && (
        <Row id={id} label={label} title={`${circuitValue(field, min)} to ${circuitValue(field, max)}`}>
          <ValueSlider id={id} label={label} value={numeric ?? min} min={min} max={max} step={step} log={log} disabled={disabled}
            format={(v) => circuitValue({ ...field, unit: undefined }, numeric === undefined ? value : v)}
            onChange={onChange} onEnd={end}
            onType={(raw) => {
              const next = parseNumber(raw) ?? NaN;
              if (!Object.is(next, value)) onChange(next, "commit");
            }} />
          {/* The unit in a fixed column, so the values right-align across a part's rows. */}
          <span className="unit unit-col">{field.unit}</span>
        </Row>
      )}
      {problem && <p className="harm-part-error" role="alert">{problem}</p>}
    </div>
  );
}

function partSummary(part: Part, values: PartValues): string {
  const keyFields = part.id === "driver" || part.id === "power" ? ["tube", "bias_v", "drive_v"] :
    part.id === "transformer" ? ["primary_h", "nominal_ohm"] : part.fields;
  return keyFields.flatMap((id) => {
    const field = part.fieldDefinitions.find((field) => field.id === id);
    if (!field || values[id] === undefined) return [];
    const text = circuitValue(field, values[id]);
    return [id === "bias_v" ? `${text} bias` : text];
  }).slice(0, 2).join(", ") || "Fixed components";
}

/**
 * A circuit's parts, always fully wired from its topology: a new circuit
 * starts as the reference device; optional parts (a line stage's cathode
 * bypass and follower) come and go with buttons, switching the variant;
 * the SE cathode set follows the power triode's Stage bias. The diagram
 * shows the wiring and jumps to a part's card.
 */
export function HarmonicsCircuitAssembly({ family, model, disabled, blocked, onApply, onCancel, end }: {
  family?: CircuitFamily;
  model?: CircuitModel;
  disabled: boolean;
  blocked: (model: CircuitModel) => string | undefined;
  onApply: (model: CircuitModel, mode?: Mode) => void;
  onCancel?: () => void;
  end?: () => void;
}) {
  const [pending, setPending] = useState<{ assembly: CircuitAssembly; base: CircuitModel | undefined } | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [tubeNotice, setTubeNotice] = useState<{ model: CircuitModel; text: string }>();
  const id = useId();
  const sections = useRef(new Map<string, HTMLDetailsElement>());
  const editedFields = useRef(new Map<string, Set<string>>());
  // The store can refresh equivalent models during playback. Keep drafts only
  // while their starting model still represents the circuit on the device.
  const currentDraft = pending && deepEqual(pending.base, model) ? pending : null;
  if (pending && !currentDraft) setPending(null);
  const draft = currentDraft?.assembly;
  const activeFamily = model?.kind ?? family;
  const base = useMemo(() => {
    if (model) return splitCircuit(model);
    if (!activeFamily) return undefined;
    const reference = splitCircuit(referenceCircuitDevice(activeFamily).circuit.model);
    return withParts(reference, reference.parts);
  }, [model, activeFamily]);
  if (!activeFamily || !base) return null;
  const assembly = draft ?? base;
  const allParts = circuitParts(activeFamily);
  const topology = circuitTopology(activeFamily, assembly.parts);
  const names = new Map([...terminals, ...allParts.map((part) => {
    const values = assembly.parts[part.id];
    const variant = part.id === "supply" && values && "kind" in values
      ? ({ regulated: "Regulated B+ supply", tube_rectifier: "Tube rectifier supply", silicon_rectifier: "Silicon rectifier supply" } as Record<string, string>)[String(values.kind)]
      : part.id === "coupling" && activeFamily === "mosfet_follower" && values
        ? values.output_coupling === "capacitor" ? "Output coupling capacitor" : "DC servo"
        : undefined;
    return [part.id, variant ?? part.label] as const;
  })]);
  const speakerOutput = assembly.lineLoad?.kind === "output_stage";
  const candidate = (draft || !model) ? assembleCircuit(assembly) : undefined;
  const reason = candidate ? blocked(candidate) : undefined;
  const transformer = assembly.parts.transformer;
  const primaryTooHigh = activeFamily === "se_triode" && transformer &&
    Number(transformer.primary_ohm) > Number(transformer.plate_load_ohm) / 2;
  const componentProblem = primaryTooHigh ? "Primary resistance must be at most half the plate load."
    : activeFamily === "pp_triode" || activeFamily === "pp_pentode" ? ppSupplyProblem({
      ...assembly.parts.mains_transformer, ...assembly.parts.rectifier, ...assembly.parts.reservoir,
      ...assembly.parts.choke, ...assembly.parts.filter,
    }) : undefined;
  const followerNeeded = speakerOutput && !assembly.parts.follower;
  const optional = Object.entries(OPTIONAL_PARTS[activeFamily] ?? {});
  const optionalOf = (part: string) => optional.find(([, ids]) => ids[0] === part);
  const label = circuitFamilies.find((item) => item.id === activeFamily)?.label;
  const jumpToPart = (part: string | null) => {
    setSelected(part);
    if (!part) return;
    const section = sections.current.get(part);
    if (!section) return;
    section.open = true;
    section.querySelector("summary")?.focus({ preventScroll: true });
    section.scrollIntoView({ block: "nearest" });
  };
  /** A change to the circuit: applied at once when it leaves a playable circuit, else kept as a draft with its reason. */
  const stage = (next: CircuitAssembly, mode?: Mode, tubeChange?: string) => {
    const valid = assembleCircuit(next);
    setTubeNotice(valid && tubeChange ? { model: valid, text: tubeChange } : undefined);
    if (!model) {
      setPending({ assembly: next, base: model });
      return;
    }
    if (valid && !blocked(valid)) {
      onApply(valid, mode);
      setPending(null);
    } else {
      end?.();
      setPending({ assembly: next, base: model });
    }
  };
  const toggleOptional = (ids: readonly string[], on: boolean) => {
    const parts = { ...assembly.parts };
    for (const part of ids) {
      if (on) parts[part] = defaultCircuitPart(activeFamily, part, speakerOutput);
      else {
        delete parts[part];
        editedFields.current.delete(part);
      }
    }
    stage(withParts(assembly, parts));
    if (on) setSelected(ids[0]);
  };
  const changePart = (part: Part, field: Field, value: unknown, mode?: Mode) => {
    if (!model && activeFamily === "line_stage") {
      const edited = editedFields.current.get(part.id) ?? new Set<string>();
      edited.add(field.id);
      editedFields.current.set(part.id, edited);
    }
    const values = { ...assembly.parts[part.id] };
    if (value === undefined) delete values[field.id];
    else values[field.id] = value;
    if (part.id === "driver_load" && field.id === "kind" && value === "resistor") {
      values.ohm ??= optionalCircuitValue(activeFamily, part.id, "ohm");
      values.rail_v ??= optionalCircuitValue(activeFamily, part.id, "rail_v");
    }
    const swap = field.id === "tube" && typeof value === "string" && value !== assembly.parts[part.id]?.tube;
    const parts = swap ? withTube(activeFamily, assembly.parts, part.id, value)
      : { ...assembly.parts, [part.id]: values };
    const next = withParts(assembly, parts);
    let tubeChange: string | undefined;
    if (swap && activeFamily === "se_triode") {
      const changes = part.fieldDefinitions.flatMap((field) => {
        const value = parts[part.id][field.id];
        return field.id !== "tube" && value !== assembly.parts[part.id][field.id]
          ? [`${field.label.toLowerCase()} to ${circuitValue(field, value)}`]
          : [];
      });
      const cathode = `${part.id}_cathode`;
      const resistance = `${part.id}_ohm`;
      if (parts[cathode] && parts[cathode][resistance] !== assembly.parts[cathode]?.[resistance]) {
        changes.push(`cathode resistance to ${parts[cathode][resistance]} Ω`);
      }
      if (changes.length) tubeChange = `${part.label} swap adjusted ${changes.join(", ")}.`;
    }
    stage(next, mode, tubeChange);
  };
  const changeOutput = (speaker: boolean) => {
    const parts = model ? assembly.parts : Object.fromEntries(Object.entries(assembly.parts).map(([id, values]) => {
      const edited = editedFields.current.get(id);
      const defaults = defaultCircuitPart(activeFamily, id, speaker);
      for (const field of edited ?? []) {
        if (Object.hasOwn(values, field)) defaults[field] = values[field];
        else delete defaults[field];
      }
      return [id, defaults];
    }));
    const lineLoad = speaker ? { kind: "output_stage" } as const
      : base.lineLoad?.kind === "resistor" ? base.lineLoad : DEFAULT_CIRCUIT_LINE_LOAD;
    const next = { ...assembly, lineLoad };
    stage(withParts(next, parts));
  };
  const reset = () => {
    setPending(null);
    setTubeNotice(undefined);
    editedFields.current.clear();
    setSelected(null);
  };
  const status = followerNeeded ? "A speaker or headphone output needs the cathode follower: add it or choose a line output."
    : reason ?? componentProblem ?? (candidate ? (model ? "" : "Ready to add.") : "Check the component values.");
  const shownModel = draft ? (reason ? undefined : candidate) : model;
  const notice = tubeNotice && deepEqual(tubeNotice.model, shownModel) ? tubeNotice.text : undefined;
  return (
    <section className="harm-circuit-assembly" aria-label="Circuit assembly" data-circuit-family={activeFamily}>
      <div className="harm-circuit-toolbar">
        <h3>{model ? `Circuit: ${label}` : label}</h3>
        <div className="row">
          {optional.map(([part, ids]) => {
            const on = Object.hasOwn(assembly.parts, part);
            return !on && <button type="button" key={part} className="btn small" disabled={disabled} data-circuit-part={part}
              onClick={() => toggleOptional(ids, true)}><Plus />{names.get(part)}</button>;
          })}
          {onCancel && <button type="button" className="btn small" onClick={onCancel}>Cancel circuit</button>}
        </div>
      </div>
      <p className="stage-note">{availableLayouts[activeFamily]}</p>
      {notice && <p className="stage-note" role="status">{notice}</p>}
      {activeFamily === "line_stage" && (
        <Row id={`${id}-output-jack`} label="Output jack" title="Choose the signal level of this circuit's output">
          <select className="plain" id={`${id}-output-jack`} disabled={disabled} value={speakerOutput ? "speaker" : "line"}
            onChange={(event) => changeOutput(event.target.value === "speaker")}>
            <option value="line">Line level</option>
            <option value="speaker">Speaker or headphone level</option>
          </select>
        </Row>
      )}
      <div className="circ-body">
        <div className="circ-diagram">
          <CircuitDiagram assembly={assembly} parts={topology.parts} wires={topology.wires} names={names} selected={selected} setSelected={jumpToPart} />
        </div>
        <div className="circ-cards">
          {allParts.filter((part) => Object.hasOwn(assembly.parts, part.id)).map((part) => {
            const values = assembly.parts[part.id];
            const fields = part.fieldDefinitions.filter((field) =>
              part.id !== "driver_load" || values.kind === "resistor" || field.id === "kind");
            const removable = optionalOf(part.id);
            return (
              <details key={part.id} className={"harm-part" + (selected === part.id ? " selected" : "")} open data-circuit-section={part.id}
                ref={(node) => { if (node) sections.current.set(part.id, node); else sections.current.delete(part.id); }}>
                <summary><strong>{part.label}</strong><span>{partSummary(part, values)}</span></summary>
                <div className="harm-part-settings" role="group" aria-label={`${part.label} settings`}>
                  {fields.map((field) => (
                    <CircuitField key={field.id} field={field.id === "ohm" || field.id === "rail_v" ? { ...field, optional: false } : field}
                      value={values[field.id]} disabled={disabled} end={end}
                      fallback={field.optional ? optionalCircuitValue(activeFamily, part.id, field.id) : undefined}
                      onChange={(value, mode) => changePart(part, field, value, mode)} />
                  ))}
                  {part.id === "transformer" && primaryTooHigh && (
                    <p className="harm-part-error" role="alert">{componentProblem}</p>
                  )}
                  {removable && <button type="button" className="btn small" disabled={disabled} onClick={() => toggleOptional(removable[1], false)}
                    aria-label={`Remove ${part.label}`}>Remove</button>}
                </div>
              </details>
            );
          })}
        </div>
      </div>
      {(!model || draft) && (
        <div className="harm-circuit-toolbar">
          <span className="hint" role="status" aria-label="Circuit status">{status}</span>
          <div className="row">
            {model && <button type="button" className="btn small" onClick={reset}>Discard changes</button>}
            {!model && <button type="button" className="btn small primary" disabled={disabled || !candidate || !!reason || followerNeeded} onClick={() => {
              if (!candidate || reason) return;
              onApply(candidate);
              reset();
            }}>Add circuit</button>}
          </div>
        </div>
      )}
    </section>
  );
}

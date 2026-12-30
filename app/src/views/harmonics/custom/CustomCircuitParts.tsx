// A custom circuit's parts: generated rows whose value edits apply through the
// normal config update, connectivity read-only, and reset to the imported
// values. Wiring, pins, jack levels and part count change only by importing
// again.

import { useId, useMemo, useState, type ReactNode } from "react";
import type { CustomCircuit } from "../../../api/generated";
import { customCircuitOf, customTopology, editedParts, partValues, withPartValues, type CustomCircuitModel } from "../../../lib/harmonics/customCircuit";
import { OVERRIDE_LIMITS, overrideKeys, overrideProblem } from "../../../lib/harmonics/customTuning";
import { circuitFieldProblem } from "../../../lib/harmonics/harmonicsCircuitAssembly";
import { CircuitField } from "../HarmonicsCircuitAssembly";
import {
  customPartDefinition, displayId, fieldValue, fixedModel, partSummary, pinList, siValue,
  type CustomField, type CustomPartDefinition,
} from "./customParts";

import { CircuitWorkspace, type WorkspacePart } from "../CircuitWorkspace";
import { CustomSchematic } from "./CustomSchematic";
import { CustomNetlist, type DeckJacks } from "./CustomNetlist";

type Mode = "drag" | "commit";

export function CustomCircuitParts({ model, jacks, imported, disabled, end, onChange, onReset, status, refusal }: {
  model: CustomCircuitModel;
  jacks?: DeckJacks;
  /** The last applied import of this deck, if this app applied it. */
  imported: CustomCircuit | undefined;
  disabled: boolean;
  end?: () => void;
  onChange: (model: CustomCircuitModel, mode?: Mode) => void;
  /** Restores `imported`; absent without one. */
  onReset?: () => void;
  /** Shown in the toolbar: a live edit in progress. */
  status?: ReactNode;
  refusal?: string;
}) {
  // Typed values outside a field's range: shown with their problem, not sent.
  const [lastEdit, setLastEdit] = useState<string>();
  const [invalid, setInvalid] = useState<Record<string, unknown>>({});
  const circuit = useMemo(() => customCircuitOf(model), [model]);
  const definitions = useMemo(() => {
    const before = new Map(imported?.parts.map((part) => [part.id, part]));
    return circuit.parts.map((part) => customPartDefinition(part, before.get(part.id)));
  }, [circuit, imported]);
  const edited = new Set(editedParts(circuit, imported));

  const change = (definition: CustomPartDefinition, field: CustomField, value: unknown, mode?: Mode) => {
    const key = `${definition.id}:${field.id}`;
    if (circuitFieldProblem(field, value)) {
      setInvalid((current) => ({ ...current, [key]: value }));
      return;
    }
    setInvalid(({ [key]: _old, ...rest }) => { void _old; return rest; });
    setLastEdit(key);
    onChange(withPartValues(model, definition.id, siValue(field, value)), mode);
  };
  const prefix = useId();
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const reset = () => {
    setDrafts({});
    setInvalid({});
    setLastEdit(undefined);
    onReset?.();
  };

  const parts: WorkspacePart[] = definitions.map((definition) => {
    const { part, id, label } = definition;
    const fixed = fixedModel(part);
    const original = imported?.parts.find((item) => item.id === id);
    const belongs = (key: string) => key.startsWith(id + ":");
    const resetPart = () => {
      setInvalid((old) => Object.fromEntries(Object.entries(old).filter(([key]) => !belongs(key))));
      setDrafts((old) => Object.fromEntries(Object.entries(old).filter(([key]) => !belongs(key))));
      if (original && edited.has(id)) {
        setLastEdit(undefined);
        onChange({ ...model, parts: model.parts.map((item) => item.id === id ? original : item) }, "commit");
      }
    };
    const fields = [
      ...definition.fieldDefinitions.map((field) => {
        const key = id + ":" + field.id;
        return {
          id: field.id, label: field.label, refusal: lastEdit === key ? refusal : undefined,
          control: <CircuitField field={field} disabled={disabled} end={end}
            value={Object.hasOwn(invalid, key) ? invalid[key] : fieldValue(part, field)}
            onChange={(value, mode) => change(definition, field, value, mode)} />,
        };
      }),
      ...overrideKeys(part.kind).map((name) => {
        const { label, min, max, unit } = OVERRIDE_LIMITS[name];
        const value = partValues(part).overrides?.[name];
        const key = `${part.id}:${name}`;
        const apply = (next?: number) => {
          setInvalid(({ [key]: _old, ...rest }) => { void _old; return rest; });
          setDrafts(({ [key]: _old, ...rest }) => { void _old; return rest; });
          if (next !== value) {
            setLastEdit(key);
            onChange(withPartValues(model, part.id, { overrides: { [name]: next } }), "commit");
          }
        };
        return { id: name, label, refusal: lastEdit === key ? refusal : undefined, control: (
          <div className="row cc-override" data-circuit-field={name} key={name}>
            <label className="k" htmlFor={prefix + key}>{label} {unit}</label>
            <input className="num-input" id={prefix + key} type="number" step="any" min={min} max={max}
              disabled={disabled} placeholder="Model default" value={drafts[key] ?? value ?? ""}
              onChange={({ currentTarget: input }) => {
                const text = input.value;
                setDrafts((old) => ({ ...old, [key]: text }));
              }}
              aria-invalid={Object.hasOwn(invalid, key)}
              onKeyDown={(event) => {
                if (event.key === "Enter") event.currentTarget.blur();
                if (event.key === "Escape") {
                  event.currentTarget.value = String(value ?? "");
                  event.currentTarget.blur();
                }
              }}
              onBlur={({ currentTarget: input }) => {
                const next = input.value === "" && !input.validity.badInput ? undefined : input.valueAsNumber;
                const problem = next === undefined ? undefined : overrideProblem(part.kind, name, next);
                if (problem) setInvalid((old) => ({ ...old, [key]: problem }));
                else apply(next);
              }} />
            <button type="button" className="btn small" disabled={disabled || (value === undefined && !invalid[key])}
              aria-label={`Reset ${label} to model default`} onClick={() => apply()}>Default</button>
            {Boolean(invalid[key]) && <span className="warn-t" role="alert">{String(invalid[key])}</span>}
          </div>
        ) };
      }),
    ];
    return {
      id, label, summary: partSummary(part), edited: edited.has(id), fields,
      extra: (
        <div className="cc-extra">
          <div className="row cc-connects">
            <span className="k">Connects</span>
            <span className="cc-pinlist">{pinList(part).map(({ label, node }) => `${label} ${node}`).join(", ")}</span>
          </div>
          {fixed && <div className="row"><span className="k">Model</span><span title="Change the model in the file and import it again.">{fixed}</span></div>}
          {!fields.length && !fixed && <p className="stage-note">No values to edit.</p>}
          {original && fields.length > 0 &&
            <button type="button" className="btn small" disabled={disabled || (!edited.has(id) && !Object.keys(invalid).some(belongs))}
              onClick={resetPart}>Reset {displayId(id)} to imported values</button>}
        </div>
      ),
    };
  });
  const drain = circuit.parts.some((part) => "model" in part && part.model === "j113_v1")
    ? parts.find(({ id }) => id.toLowerCase() === "rd")?.id : undefined;

  const initial = drain ?? circuit.parts.find(part => Object.values(part.pins).includes(circuit.ports.input.node))?.id;
  return (
    <CircuitWorkspace pending={!!status || !!Object.keys(invalid).length || !!Object.keys(drafts).length}
      title="Custom circuit" identity={customTopology(circuit)} initial={initial} parts={parts}
      diagram={(selected, select) => <CustomSchematic circuit={circuit} selected={selected} select={select} edited={edited} />}
      deck={<CustomNetlist circuit={circuit} jacks={jacks} />}
      toolbar={
        <div className="row cc-actions">
          {status}
          {edited.size > 0 && <span className="hint">{edited.size === 1 ? "1 part edited" : `${edited.size} parts edited`}</span>}
          <button type="button" className="btn small" disabled={disabled || !onReset || (!edited.size && !Object.keys(invalid).length)} onClick={reset}
            title={onReset ? "Every part back to its value in the last applied import" : "This app has not applied this deck. Import the file again to reset its values."}>
            Reset to imported values
          </button>
        </div>
      }
    />
  );
}

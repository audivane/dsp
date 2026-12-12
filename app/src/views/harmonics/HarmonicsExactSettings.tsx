import { useId, useState } from "react";
import { NumberInput } from "../../components/NumberInput";
import { exactFormat, exactLeaves, withExact, type ExactLeaf } from "../../lib/exactValues";

/** One column of exact values: a part's fields (`keys`: only these top-level fields of `value`). */
export type ExactGroup = {
  title: string;
  value: object;
  keys?: readonly string[];
  onChange: (change: (current: object) => object) => void;
};

/** A labelled number in the app's field: unit, rounded display (full precision kept until typed over), wheel and arrows. */
export function ExactField({ id, label, unit, value, disabled, onCommit }: {
  id: string;
  label: string;
  unit?: string;
  value: number;
  disabled: boolean;
  onCommit: (value: number) => void;
}) {
  return (
    <div className="exact-row">
      <label className="k" htmlFor={id}>{label}</label>
      <span className="numfield">
        <NumberInput id={id} className="num-input" value={value} disabled={disabled} format={exactFormat(unit ?? "")}
          step={unit === "dB" ? 0.1 : undefined} onCommit={onCommit} />
        <span className="unit">{unit}</span>
      </span>
    </div>
  );
}

function Leaves({ leaves, title, disabled, onChange }: { leaves: ExactLeaf[]; title: string; disabled: boolean; onChange: (leaf: ExactLeaf, next: number | boolean) => void }) {
  const id = useId();
  return leaves.map((leaf, index) => {
    const key = leaf.path.join(".");
    // The column's title already names the section ("Load law: exponent" under Load law).
    const bare = title.replace(/ \d+$/, "");
    const label = leaf.label.startsWith(`${bare}: `) ? leaf.label.slice(bare.length + 2).replace(/^./, (c) => c.toUpperCase()) : leaf.label;
    leaf = { ...leaf, label };
    return typeof leaf.value === "boolean" ? (
      <label className="check exact-check" key={key}>
        <input type="checkbox" checked={leaf.value} disabled={disabled} onChange={(event) => onChange(leaf, event.target.checked)} />
        <span>{leaf.label}</span>
      </label>
    ) : (
      <ExactField key={key} id={`${id}-${index}`} label={leaf.label} unit={leaf.unit} value={leaf.value} disabled={disabled}
        onCommit={(next) => onChange(leaf, next)} />
    );
  });
}

/** Exact values in columns, one per part, behind one fold. */
export function ExactValues({ groups, disabled, summary = "Exact component values" }: { groups: readonly ExactGroup[]; disabled: boolean; summary?: string }) {
  const [open, setOpen] = useState(false);
  const columns = groups.map((group) => ({ group, leaves: exactLeaves(group.value, group.keys) })).filter(({ leaves }) => leaves.length);
  if (!columns.length) return null;
  return (
    <details className="harm-advanced exact-values" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{summary}</summary>
      {open && <div className="exact-cols">
        {columns.map(({ group, leaves }) => (
          <div className="exact-col" key={group.title} role="group" aria-label={group.title}>
            {columns.length > 1 && <h4>{group.title}</h4>}
            <Leaves leaves={leaves} title={group.title} disabled={disabled} onChange={(leaf, next) => {
              if (leaf.value !== next) group.onChange((current) => withExact(current, leaf.path, next) as object);
            }} />
          </div>
        ))}
      </div>}
    </details>
  );
}

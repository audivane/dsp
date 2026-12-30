import { useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import { useEditorPending } from "./EditorPending";
import "./circuitWorkspace.css";

export interface WorkspaceField { id: string; label: string; control: ReactNode; refusal?: string }
export interface WorkspacePart {
  id: string;
  label: string;
  summary: string;
  edited?: boolean;
  fields: WorkspaceField[];
  extra?: ReactNode;
}

type RenderView = (selected: string, select: (id: string) => void) => ReactNode;
interface CircuitWorkspaceProps {
  parts: WorkspacePart[];
  diagram: RenderView;
  identity: string;
  initial?: string;
  title: string;
  toolbar?: ReactNode;
  pending?: boolean;
  deck?: ReactNode;
}

export function CircuitWorkspace(props: CircuitWorkspaceProps) {
  return <WorkspaceSession key={props.identity} {...props} />;
}

export function matchingParts(parts: WorkspacePart[], query: string) {
  const text = query.trim().toLowerCase();
  if (!text) return parts;
  const matches = parts.filter(p => [p.id, p.label, p.summary, ...p.fields.map(f => f.label)]
    .some(value => value.toLowerCase().includes(text)));
  // Enter on Q1 should find Q1 even if Q10 appears first in the deck.
  const exact = matches.findIndex(p => p.id.toLowerCase() === text);
  if (exact > 0) matches.unshift(...matches.splice(exact, 1));
  return matches;
}

function PartSearch({ parts, select }: { parts: WorkspacePart[]; select: (id: string) => void }) {
  const list = useId();
  const results = useRef<HTMLDivElement>(null);
  const [query, search] = useState("");
  const [cursor, move] = useState(-1);
  const matches = matchingParts(parts, query);
  const open = cursor >= 0;
  const active = Math.min(cursor, matches.length - 1);
  useLayoutEffect(() => {
    if (active >= 0) results.current?.children[active]?.scrollIntoView({ block: "nearest" });
  }, [active, query]);
  const close = () => { search(""); move(-1); };
  const choose = (id: string) => { select(id); close(); };
  return (
    <div className="cws-search">
      <input type="search" role="combobox" aria-label="Search parts" placeholder="Find part or parameter"
        autoComplete="off" aria-autocomplete="list" aria-expanded={open} aria-controls={open ? list : undefined}
        aria-activedescendant={active >= 0 ? list + active : undefined} value={query}
        onBlur={close} onChange={e => { search(e.target.value); move(e.target.value ? 0 : -1); }}
        onKeyDown={e => {
          if (e.nativeEvent.isComposing) return;
          if (e.key === "Escape" && open) {
            e.preventDefault();
            e.stopPropagation();
            close();
          } else if (e.key === "Enter") {
            e.preventDefault();
            if (active >= 0) choose(matches[active].id);
          } else if ((e.key === "ArrowUp" || e.key === "ArrowDown") && matches.length) {
            e.preventDefault();
            const delta = e.key === "ArrowUp" ? -1 : 1;
            const start = active < 0 && delta < 0 ? 0 : active;
            move((start + delta + matches.length) % matches.length);
          }
        }} />
      {open && <div className="cws-results" onMouseDown={e => e.preventDefault()}>
        <div ref={results} role="listbox" aria-label="Matching parts" id={list}>
          {matches.map((p, i) => (
            <div key={p.id} role="option" aria-selected={i === active} id={list + i} onClick={() => choose(p.id)}>
              <strong>{p.label}{p.edited && " / Edited"}</strong>
              <span>{p.summary}</span>
            </div>
          ))}
        </div>
        {!matches.length && <p role="status">No matching parts</p>}
      </div>}
    </div>
  );
}

function WorkspaceSession({ parts, diagram, initial, title, toolbar, pending, deck }: CircuitWorkspaceProps) {
  useEditorPending(!!pending);
  const [selected, select] = useState(initial ?? parts[0]?.id ?? "");
  const [netlistOpen, setNetlistOpen] = useState(false);
  const part = parts.find(p => p.id === selected) ?? parts[0];
  if (part && selected !== part.id) select(part.id);
  const index = parts.indexOf(part);
  const step = (delta: number) => select(parts[(index + delta + parts.length) % parts.length].id);

  return (
    <section className="cws" aria-label={title}>
      <div className="cws-bar">
        <PartSearch parts={parts} select={select} />
        {toolbar}
        {deck != null && (
          <button type="button" className="btn small" aria-expanded={netlistOpen} onClick={() => setNetlistOpen((open) => !open)}>
            Netlist
          </button>
        )}
      </div>
      <div className="cws-body">
        <div className="cws-map">
          <div className="cws-scroll">
            <div>{diagram(part?.id ?? "", select)}</div>
          </div>
        </div>
        <section className="cws-inspector" aria-label="Part inspector">
          {part ? <>
            <div aria-live="polite">
              <div className="cws-bar">
                <strong>{part.label}{part.edited && " / Edited"}</strong>
                <div className="cws-switch">
                  <button type="button" aria-label="Previous part" disabled={parts.length < 2} onClick={() => step(-1)}>‹</button>
                  <span>{index + 1} / {parts.length}</span>
                  <button type="button" aria-label="Next part" disabled={parts.length < 2} onClick={() => step(1)}>›</button>
                </div>
              </div>
              <span>{part.summary}</span>
            </div>
            {part.fields.map(field => (
              <div key={JSON.stringify([part.id, field.id])} className="cws-field">
                <div className="harm-part-settings">{field.control}</div>
                {field.refusal && <p role="alert" className="harm-part-error">Edit refused. {field.refusal}</p>}
              </div>
            ))}
            {part.extra}
          </> : <span>No parts available</span>}
        </section>
      </div>
      {deck != null && netlistOpen && <div className="cws-netlist">{deck}</div>}
    </section>
  );
}

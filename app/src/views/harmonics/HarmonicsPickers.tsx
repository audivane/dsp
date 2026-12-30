import { useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { HarmonicsPreset, HarmonicsSystem } from "../../api/types";
import { Info } from "../../components/Icons";
import { systemChain } from "../../lib/effects";

export function pickerMatches(query: string, label: string) {
  const words = query.toLowerCase().match(/[\p{L}\p{N}]+/gu) ?? [];
  const text = label.toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ");
  return words.every((word) => text.includes(word));
}

export function HarmonicsPicker({ title, searchLabel, onCancel, controls, children }: {
  title: string;
  searchLabel: string;
  onCancel: () => void;
  controls?: ReactNode;
  children: (query: string) => ReactNode;
}) {
  const [query, setQuery] = useState("");
  const search = useRef<HTMLInputElement>(null);
  const picker = useRef<HTMLElement>(null);
  useLayoutEffect(() => {
    const trigger = document.activeElement;
    const root = picker.current;
    search.current?.focus({ preventScroll: true });
    return () => {
      if (root?.contains(document.activeElement) && trigger instanceof HTMLElement && trigger.isConnected) {
        trigger.focus({ preventScroll: true });
      }
    };
  }, []);
  return (
    <section ref={picker} className="harm-picker" aria-label={title} onKeyDown={(event) => {
      if (event.key === "Escape") { event.stopPropagation(); onCancel(); }
    }}>
      <div className="harm-picker-head">
        <h2>{title}</h2>
        <button type="button" className="btn small" onClick={onCancel}>Cancel</button>
      </div>
      {controls}
      <input ref={search} type="search" className="plain harm-picker-search" aria-label={searchLabel}
        placeholder="Search…" value={query} onChange={(event) => setQuery(event.target.value)} />
      <div className="harm-picker-results">{children(query)}</div>
    </section>
  );
}

/**
 * Pick a system preset. Replacing existing devices asks first.
 */
export function SystemPicker({ systems, presets, loading, deviceCount, hasSettings, initialSystem, onPick, onCancel }: { systems: HarmonicsSystem[]; presets: HarmonicsPreset[]; loading: boolean; deviceCount: number; hasSettings: boolean; initialSystem: HarmonicsSystem | null; onPick: (system: HarmonicsSystem | null) => void; onCancel: () => void }) {
  const [pending, setPending] = useState<{ system: HarmonicsSystem | null } | null>(initialSystem ? { system: initialSystem } : null);
  const [details, setDetails] = useState<string | null>(null);
  const pick = (system: HarmonicsSystem | null) => hasSettings ? setPending({ system }) : onPick(system);
  return (
    <HarmonicsPicker title="Recommended systems" searchLabel="Search systems" onCancel={onCancel} controls={pending && (
        <div className="notice warn harm-system-confirm" role="alert">
          <span>
            {pending.system === null ? "Clear this Circuit Lab stack and its settings?" :
              `Replace ${deviceCount === 1 ? "the device" : deviceCount > 0 ? `the ${deviceCount} devices` : "the current settings"} with ${pending.system.name}?`}
          </span>
          <button type="button" className="btn small" onClick={() => onPick(pending.system)}>
            {pending.system === null ? "Clear stack" : "Replace"}
          </button>
          <button type="button" className="btn small" onClick={() => setPending(null)}>
            Keep mine
          </button>
        </div>
      )}>
      {(query) => <>
      {pickerMatches(query, "Blank stack") && <button type="button" className={"harm-system" + (pending?.system === null ? " on" : "")} aria-pressed={pending?.system === null} onClick={() => pick(null)}>
        Blank stack
      </button>}
      {loading && <p className="stage-note">Loading systems…</p>}
      {!loading && systems.length === 0 && <p className="stage-note">This engine lists no systems.</p>}
      {query.trim() && !pickerMatches(query, "Blank stack") && !systems.some((s) => pickerMatches(query, s.name)) && <p className="stage-note">No matching systems.</p>}
      {systems.filter((s) => pickerMatches(query, s.name)).map((s) => (
        <div key={s.id} className="harm-system-entry">
          <button type="button" className={"harm-system" + (pending?.system === s ? " on" : "")} aria-pressed={pending?.system === s} onClick={() => pick(s)}>
            {s.name}
          </button>
          <div className="harm-system-actions">
            <button
              type="button"
              className="icon-btn"
              aria-label={`About ${s.name}`}
              aria-expanded={details === s.id}
              aria-controls={`harm-system-info-${s.id}`}
              title={`About ${s.name}`}
              onClick={() => setDetails(details === s.id ? null : s.id)}
            >
              <Info />
            </button>
          </div>
          <div className="harm-system-info" id={`harm-system-info-${s.id}`} hidden={details !== s.id}>
            {s.config.devices.length > 3 && <p>{systemChain(s, presets)}</p>}
            <p>{s.gear}</p>
            <p>{s.sound}</p>
          </div>
        </div>
      ))}
      </>}
    </HarmonicsPicker>
  );
}

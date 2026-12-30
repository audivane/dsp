// The last applied import of each custom circuit, for "Reset to imported
// values". The config holds only the current values, so the app keeps the
// imported circuit itself, keyed by topology (wiring, IDs, pins and fixed
// models): a preset or reload of the same deck finds its import again.

import { useSyncExternalStore } from "react";
import type { CustomCircuit } from "../../../api/generated";
import { customTopology } from "../../../lib/harmonics/customCircuit";

const KEY = "audivane.customCircuitImports";
/** Imports kept, newest first. */
const KEEP = 32;

type Entry = { topology: string; circuit: CustomCircuit };

const listeners = new Set<() => void>();
let entries: Entry[] = load();

function load(): Entry[] {
  try {
    const raw = typeof localStorage !== "undefined" ? localStorage.getItem(KEY) : null;
    const parsed: unknown = raw ? JSON.parse(raw) : [];
    if (!Array.isArray(parsed)) return [];
    // Best effort: drop entries this version cannot read.
    return parsed.flatMap((entry: unknown) => {
      const circuit = (entry as { circuit?: CustomCircuit })?.circuit;
      if (!circuit || !Array.isArray(circuit.parts) || !Array.isArray(circuit.nodes) || !circuit.ports) return [];
      try {
        return [{ topology: customTopology(circuit), circuit }];
      } catch {
        return [];
      }
    });
  } catch {
    return [];
  }
}

function save() {
  try {
    localStorage.setItem(KEY, JSON.stringify(entries.map(({ circuit }) => ({ circuit }))));
  } catch {
    // Storage full or unavailable: Reset still works for this session.
  }
  for (const listener of listeners) listener();
}

/** Remember `circuit` as the import its topology resets to. */
export function rememberImport(circuit: CustomCircuit) {
  const topology = customTopology(circuit);
  entries = [{ topology, circuit }, ...entries.filter((entry) => entry.topology !== topology)].slice(0, KEEP);
  save();
}

/** The last applied import with `circuit`'s topology, if this app applied one. */
export function importedFor(circuit: CustomCircuit): CustomCircuit | undefined {
  const topology = customTopology(circuit);
  return entries.find((entry) => entry.topology === topology)?.circuit;
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** `importedFor`, updating when an import is applied. */
export function useImported(circuit: CustomCircuit): CustomCircuit | undefined {
  const list = useSyncExternalStore(subscribe, () => entries);
  const topology = customTopology(circuit);
  return list.find((entry) => entry.topology === topology)?.circuit;
}

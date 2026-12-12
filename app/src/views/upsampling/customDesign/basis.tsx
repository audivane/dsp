// Where the design in the editor comes from: the catalogue design it was
// based on (and a way back to that preset), and the Start from row.

import { useEffect, useId } from "react";
import type { FilterDesign, FilterPreset } from "../../../api/types";
import { whyFor } from "../../../components/Why";
import { PRESETS, presetEntry } from "../../../lib/upsampling/filterPresets";
import { ENGINE_UPDATE_TIP } from "../../../lib/upsampling/upsamplerLimits";
import { lowLatencyDesign, musicDesign, RECOMMENDED_PRESET, sameDesign } from "../../../lib/upsampling/filterDesign";
import { store, useApp } from "../../../store/store";
import { Row } from "./parts";
import type { Edit } from "./types";

/** The friendly name of a catalogue design. */
export function baseLabel(name: string): string {
  if (name === RECOMMENDED_PRESET) return "Recommended";
  return presetEntry(name as FilterPreset)?.label ?? name;
}

/** "Modified from X [Revert to preset]": shown on the Filter row. */
export function BasisNote({ design }: { design: FilterDesign }) {
  const st = store();
  const name = design.based_on;
  const base = useApp((s) => (name ? s.designBases[name] : undefined));
  const designs = useApp((s) => s.caps.designs);
  useEffect(() => {
    if (name && !base && designs !== false) void st.resolveDesign(name).catch(() => undefined);
  }, [name, base, designs, st]);
  if (!name) return null;
  const label = baseLabel(name);
  const same = base ? sameDesign(base, design) : null;
  return (
    <span className="ups-basis">
        {same === null ? `Copied from ${label}` : same ? `Same as ${label}` : `Modified from ${label}`}
        {same !== null && (
          <button
            type="button"
            className="btn small"
            title={same ? `Run the ${label} preset itself: the same filter, stored by name (fixes to the preset reach you)` : `Drop your changes and run the ${label} preset`}
            onClick={() => void st.useBasePreset(name)}
          >
            {same ? "Use the preset" : "Revert to preset"}
          </button>
      )}
    </span>
  );
}

export function StartFrom({ onEdit, off }: { onEdit: Edit; off: boolean }) {
  const st = store();
  const designs = useApp((s) => s.caps.designs) !== false;
  const id = useId();
  const recBlock = designs ? null : ENGINE_UPDATE_TIP;
  const recWhy = whyFor(`${id}-rec`, !off && recBlock !== null, recBlock);
  const load = (name: string) =>
    void st
      .resolveDesign(name)
      .then((d) => onEdit(d, `Started from ${baseLabel(name)}`))
      .catch(() => undefined);
  return (
    <Row label="Start from" title="Fill the editor with a starting point; change anything after">
      <div className="ups-starts">
        <button type="button" className="btn small" disabled={off} {...recWhy.attrs} title={recBlock ?? "The Recommended design: Kaiser, automatic length matching the output, linear phase"} onClick={() => !recBlock && load(RECOMMENDED_PRESET)}>
          Recommended
        </button>
        {recWhy.tip}
        <button
          type="button"
          className="btn small"
          disabled={off}
          title="A 256k-tap linear-phase Kaiser filter, full band: steep and transparent, about 0.17 s of delay at 768 kHz. For music."
          onClick={() => onEdit(musicDesign(), "Music: long linear-phase filter")}
        >
          Music
        </button>
        <button type="button" className="btn small" disabled={off} title="A 16k-tap minimum-phase Kaiser filter, full band: almost no delay. For games and video." onClick={() => onEdit(lowLatencyDesign(), "Low latency: short minimum-phase filter")}>
          Low latency
        </button>
        <select
          className="plain ups-from-preset"
          aria-label="Start from a preset"
          title={designs ? "Copy any preset's exact values into the editor" : ENGINE_UPDATE_TIP}
          disabled={off || !designs}
          value=""
          onChange={(e) => e.target.value && load(e.target.value)}
        >
          <option value="">From preset…</option>
          {PRESETS.map((p) => (
            <option key={p.name} value={p.name}>
              {p.label}
            </option>
          ))}
        </select>
      </div>
    </Row>
  );
}

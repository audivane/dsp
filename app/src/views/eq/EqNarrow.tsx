// Pieces of the Parametric EQ page for the compact and medium layouts
// (lib/layoutClass.ts): the graph range as a select, the "Graph" disclosure
// that holds the spectrum controls and Overlays, and the one-line summaries
// of the closed Graph, Tone and Tilt disclosures. The wide layout uses none
// of them.

import { useId, useRef, type ReactNode } from "react";
import type { EqProfile, TiltConfig } from "../../api/types";
import { X_PRESETS, type XPreset } from "../../lib/plot/graphPrefs";
import type { SpectrumPrefs } from "../../lib/plot/spectrum";
import type { Overlay } from "../../lib/plot/overlays";
import { tiltSlope, tiltTotal } from "../../lib/eq/tilt";
import { toneOn } from "../../lib/eq/tone";
import { X_PRESET_LABEL } from "../../components/RangePresets";
import { OverlayMenu } from "../../components/OverlayMenu";
import { SpectrumControls } from "../plot/SpectrumLayer";
import { useApp } from "../../store/store";

const TAP_SHORT: Record<SpectrumPrefs["tap"], string> = { pre: "pre", post: "post", both: "pre and post" };

const signed = (v: number, digits: number) => (v > 0 ? "+" : v < 0 ? "−" : "") + Math.abs(v).toFixed(digits);

/** What the closed Graph disclosure says is on: the spectrum and the shown overlays. */
function graphSummary(spec: Pick<SpectrumPrefs, "enabled" | "tap" | "smoothing" | "peakHold">, overlays: readonly Pick<Overlay, "visible">[]): string {
  const parts = [spec.enabled ? `Spectrum ${TAP_SHORT[spec.tap]}, 1/${spec.smoothing} oct${spec.peakHold ? ", peak" : ""}` : "Spectrum off"];
  const shown = overlays.filter((o) => o.visible).length;
  if (shown > 0) parts.push(`${shown} overlay${shown === 1 ? "" : "s"}`);
  return parts.join(" / ");
}

/** "Tone flat", or what the shelves do. */
export function toneSummary(eq: Pick<EqProfile, "tone"> | null | undefined): string {
  if (!toneOn(eq)) return "Tone flat";
  const t = eq!.tone!;
  return `Tone bass ${signed(t.bass_db, 1)} dB, treble ${signed(t.treble_db, 1)} dB`;
}

function tiltAmount(t: TiltConfig): string {
  if (t.total_db != null) return `${signed(tiltTotal(t) ?? 0, 1)} dB`;
  return `${signed(tiltSlope(t) ?? 0, 2)} dB/oct`;
}

/** "Tilt off", "Tilt −1.00 dB/oct", or both parts of a Both tilt. */
export function tiltSummary(eq: Pick<EqProfile, "tilt" | "tilt_high"> | null | undefined): string {
  const t = eq?.tilt ?? null;
  const hi = eq?.tilt_high ?? null;
  if (!t?.enabled && !hi?.enabled) return "Tilt off";
  if (t && hi) return `Tilt bass ${tiltAmount(t)}, treble ${tiltAmount(hi)}`;
  return `Tilt ${tiltAmount((t ?? hi)!)}`;
}

/** The graph's frequency range as a select (the segmented presets do not fit a phone). */
export function RangeSelect({ value, onChange }: { value: XPreset | null; onChange: (p: XPreset) => void }) {
  return (
    <label className="eq-range-select">
      <span className="sr-only">Frequency range</span>
      <select aria-label="Frequency range" value={value ?? ""} onChange={(e) => onChange(e.target.value as XPreset)}>
        {value === null && <option value="" disabled>Custom</option>}
        {X_PRESETS.map((p) => (
          <option key={p} value={p}>
            {X_PRESET_LABEL[p]}
          </option>
        ))}
      </select>
    </label>
  );
}

/** A disclosure with a title and, while closed, a one-line summary. */
export function Disclosure({ title, summary, className, children }: { title?: string; summary: string; className?: string; children: ReactNode }) {
  return (
    <details className={"eq-disc" + (className ? " " + className : "")}>
      <summary>
        {title && <span className="eq-disc-title">{title}</span>}
        <span className="eq-disc-sum">{summary}</span>
      </summary>
      <div className="eq-disc-body">{children}</div>
    </details>
  );
}

/** Keep the toolbar and plot fixed while editing display options. */
export function GraphMenu({ summary, children }: { summary: string; children: ReactNode }) {
  const id = useId();
  const button = useRef<HTMLButtonElement>(null);
  return <>
    <button ref={button} type="button" className="btn small" popoverTarget={id} title={summary}>Graph ▾</button>
    <div id={id} popover="auto" className="graph-menu-panel" onBeforeToggle={e => {
      const anchor = button.current;
      if (!anchor || e.newState !== "open") return;
      const rect = anchor.getBoundingClientRect();
      const panel = e.currentTarget;
      panel.style.left = Math.max(8, Math.min(rect.left, window.innerWidth - 500)) + "px";
      const above = rect.bottom > window.innerHeight * 0.65;
      panel.style.top = above ? "auto" : rect.bottom + 6 + "px";
      panel.style.bottom = above ? window.innerHeight - rect.top + 6 + "px" : "auto";
    }}>{children}</div>
  </>;
}

/** The spectrum controls and Overlays, behind one "Graph" disclosure. */
export function GraphOptions() {
  const spec = useApp((s) => s.spectrum);
  const overlays = useApp((s) => s.overlays);
  return (
    <GraphMenu summary={graphSummary(spec, overlays)}>
      <SpectrumControls />
      <OverlayMenu />
    </GraphMenu>
  );
}

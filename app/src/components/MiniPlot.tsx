// A small frequency-response plot (log frequency, dB) in SVG for the effect
// views: a few curves, a light grid, theme colours from the tokens.

import { useEffect, useRef, useState } from "react";
import { fmtFreq, minus } from "../lib/format";
import { logSpace } from "../lib/eq/eqmath";

export interface Curve {
  label: string;
  /** dB at each of the plot's frequencies. */
  db: readonly number[];
  colour: string;
  dash?: boolean;
  /** A thinner line, for a curve drawn over the main ones. */
  thin?: boolean;
  /** Break the curve at wrapped phase jumps. Nonfinite samples are gaps. */
  wrapAt?: number;
}

export interface MiniPlotProps {
  label: string;
  fMin?: number;
  fMax?: number;
  yMin: number;
  yMax: number;
  yStep: number;
  /** The frequencies the curves are sampled at (from `plotFreqs`). */
  freqs: readonly number[];
  curves: Curve[];
  /** Vertical markers (a cutoff). */
  marks?: { hz: number; label: string }[];
  height?: number;
}

export function plotFreqs(fMin = 10, fMax = 20000, n = 160): number[] {
  return logSpace(fMin, fMax, n);
}

const PL = 38;
const PR = 10;
const PT = 8;
const PB = 20;
const DECADES = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];

/** About one character of the 10.5px mono label font (measured 6.9px). */
const CHAR_W = 7;

/**
 * Where each marker's label goes: right of its line (left of it near the
 * right edge), one row down from any label it would overlap.
 */
function markLabels(marks: { hz: number; label: string }[], x: (f: number) => number, w: number) {
  const ends: number[] = [];
  return [...marks]
    .sort((a, b) => a.hz - b.hz)
    .map((m) => {
      const mx = x(m.hz);
      const tw = m.label.length * CHAR_W;
      const flip = mx + 4 + tw > w - PR;
      const left = flip ? mx - 4 - tw : mx + 4;
      let row = ends.findIndex((e) => e + 6 <= left);
      if (row < 0) row = ends.length;
      ends[row] = left + tw;
      return { ...m, row, lx: flip ? mx - 4 : mx + 4, anchor: flip ? ("end" as const) : ("start" as const) };
    });
}

export function MiniPlot({ label, fMin = 10, fMax = 20000, yMin, yMax, yStep, freqs, curves, marks = [], height = 150 }: MiniPlotProps) {
  const wrap = useRef<HTMLDivElement>(null);
  const [w, setW] = useState(480);
  useEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(Math.max(200, Math.round(el.getBoundingClientRect().width))));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const h = height;
  const x = (f: number) => PL + (Math.log(f / fMin) / Math.log(fMax / fMin)) * (w - PL - PR);
  const y = (db: number) => PT + ((yMax - Math.max(yMin, Math.min(yMax, db))) / (yMax - yMin)) * (h - PT - PB);
  const ticks: number[] = [];
  for (let v = Math.ceil(yMin / yStep) * yStep; v <= yMax + 1e-9; v += yStep) ticks.push(Number(v.toFixed(6)));
  const path = ({ db, wrapAt }: Curve) => db.map((v, i) => {
    if (!Number.isFinite(v)) return "";
    const start = !Number.isFinite(db[i - 1]) || (wrapAt != null && Math.abs(v - db[i - 1]) > wrapAt);
    return `${start ? "M" : "L"}${x(freqs[i]).toFixed(1)},${y(v).toFixed(1)}`;
  }).join("");
  return (
    <div className="miniplot" ref={wrap}>
      <svg width={w} height={h} role="img" aria-label={label}>
        <rect x={PL} y={PT} width={Math.max(0, w - PL - PR)} height={h - PT - PB} className="mp-bg" />
        {ticks.map((t) => (
          <g key={"y" + t}>
            <line x1={PL} x2={w - PR} y1={y(t)} y2={y(t)} className={t === 0 ? "mp-grid strong" : "mp-grid"} />
            <text x={PL - 6} y={y(t)} className="mp-text" textAnchor="end" dominantBaseline="middle">
              {(t > 0 ? "+" : "") + minus(String(t))}
            </text>
          </g>
        ))}
        {DECADES.filter((f) => f >= fMin && f <= fMax).map((f) => (
          <g key={"x" + f}>
            <line x1={x(f)} x2={x(f)} y1={PT} y2={h - PB} className="mp-grid" />
            <text x={x(f)} y={h - 6} className="mp-text" textAnchor="middle">
              {fmtFreq(f)}
            </text>
          </g>
        ))}
        {markLabels(marks, x, w).map((m, i) => (
          <g key={"m" + i}>
            <line x1={x(m.hz)} x2={x(m.hz)} y1={PT} y2={h - PB} className="mp-mark" />
            <text x={m.lx} y={PT + 10 + m.row * 12} className="mp-text" textAnchor={m.anchor}>
              {m.label}
            </text>
          </g>
        ))}
        {curves.map((c) => (
          <path key={c.label} d={path(c)} fill="none" style={{ stroke: c.colour }} strokeWidth={c.thin ? 1.5 : 2} strokeDasharray={c.dash ? "5 4" : undefined} strokeLinejoin="round" />
        ))}
      </svg>
      {curves.length > 1 && (
        <div className="legend mp-legend">
          {curves.map((c) => (
            <span key={c.label}>
              <i className={c.dash ? "dash" : undefined} style={{ background: c.dash ? undefined : c.colour, color: c.colour }} />
              {c.label}
            </span>
          ))}
        </div>
      )}
    </div>
  );
}

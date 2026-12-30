import { useEffect, useMemo, useRef, useState } from "react";
import { minus } from "../../lib/format";

export interface Series {
  xs: readonly number[];
  ys: readonly number[];
  colour: string;
  dash?: boolean;
  width?: number;
  label?: string;
}

export interface Axis {
  min: number;
  max: number;
  ticks: readonly number[];
  fmt?: (v: number) => string;
  log?: boolean;
}

const PL = 38;
const PR = 8;
const PT = 8;
const PB = 18;

/** A small SVG line chart (fixed axes, no interaction). */
export function Chart({ x, y, series, height = 170, label, square, marks }: { x: Axis; y: Axis; series: Series[]; height?: number; label: string; square?: boolean; marks?: { x: number; y: number; text: string; colour: string; below?: boolean }[] }) {
  const wrap = useRef<HTMLDivElement>(null);
  const [w, setW] = useState(300);
  useEffect(() => {
    const el = wrap.current;
    if (!el) return;
    const ro = new ResizeObserver(() => setW(Math.max(160, Math.round(el.getBoundingClientRect().width))));
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  const h = square ? Math.min(Math.max(160, w - PL - PR + PT + PB), 300) : height;
  const pw = square ? h - PT - PB : w - PL - PR;
  const fx = (v: number) => (x.log ? Math.log(v / x.min) / Math.log(x.max / x.min) : (v - x.min) / (x.max - x.min));
  const X = (v: number) => PL + fx(v) * pw;
  const Y = (v: number) => PT + (1 - (Math.max(y.min - 1e3, Math.min(y.max + 1e3, v)) - y.min) / (y.max - y.min)) * (h - PT - PB);
  const path = (s: Series) => s.xs.map((xv, i) => `${i ? "L" : "M"}${X(xv).toFixed(1)},${Y(s.ys[i]).toFixed(1)}`).join("");
  const clip = useMemo(() => `hx-${Math.random().toString(36).slice(2)}`, []);
  const fmt = (a: Axis, v: number) => minus(a.fmt ? a.fmt(v) : String(v));
  return (
    <div className="miniplot" ref={wrap}>
      <svg width={square ? pw + PL + PR : w} height={h} role="img" aria-label={label}>
        <defs>
          <clipPath id={clip}>
            <rect x={PL} y={PT} width={Math.max(0, pw)} height={h - PT - PB} />
          </clipPath>
        </defs>
        <rect x={PL} y={PT} width={Math.max(0, pw)} height={h - PT - PB} className="mp-bg" />
        {y.ticks.map((t) => (
          <g key={"y" + t}>
            <line x1={PL} x2={PL + pw} y1={Y(t)} y2={Y(t)} className={"mp-grid" + (t === 0 ? " strong" : "")} />
            <text x={PL - 5} y={Y(t)} className="mp-text" textAnchor="end" dominantBaseline="middle">
              {fmt(y, t)}
            </text>
          </g>
        ))}
        {x.ticks.map((t, i) => (
          <g key={"x" + t}>
            <line x1={X(t)} x2={X(t)} y1={PT} y2={h - PB} className={"mp-grid" + (t === 0 && !x.log ? " strong" : "")} />
            <text x={X(t)} y={h - 5} className="mp-text" textAnchor={i === x.ticks.length - 1 ? "end" : i === 0 ? "start" : "middle"}>
              {fmt(x, t)}
            </text>
          </g>
        ))}
        <g clipPath={`url(#${clip})`}>
          {series.map((s, i) => (
            <path key={i} d={path(s)} className="mp-line" style={{ stroke: s.colour }} strokeWidth={s.width ?? 1.8} strokeDasharray={s.dash ? "4 3" : undefined} />
          ))}
        </g>
        {marks?.map((m) => (
          <g key={m.text}>
            <circle cx={X(m.x)} cy={Y(m.y)} r={3.5} style={{ fill: m.colour }} />
            <text x={X(m.x) + 6} y={Y(m.y) + (m.below ? 13 : -6)} className="mp-text">
              {m.text}
            </text>
          </g>
        ))}
      </svg>
      {series.some((s) => s.label) && (
        <div className="legend mp-legend">
          {series
            .filter((s) => s.label)
            .map((s) => (
              <span key={s.label}>
                <i style={{ background: s.colour, opacity: s.dash ? 0.6 : 1 }} />
                {s.label}
              </span>
            ))}
        </div>
      )}
    </div>
  );
}

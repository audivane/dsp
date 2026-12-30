import { useEffect, useMemo, useRef, useState } from "react";
import type { CrossfeedConfig } from "../../api/types";
import { plotFreqs } from "../../components/MiniPlot";
import { Seg } from "../../components/Seg";
import { crossfeedParams, crossfeedResponse, monoBassHz, type TransferPoint } from "../../lib/crossfeedEffects";
import { clamp, fmtDb, fmtFreq } from "../../lib/format";

const LAST = 360;
const LEFT = 49;
const HEIGHT = 108;
const axes = [
  { key: "db", top: 10, ticks: [6, 0, -12, -24, -36, -48], unit: "dB" },
  { key: "phase", top: 140, ticks: [180, 90, 0, -90, -180], unit: "°" },
] as const;

export function transferPath(points: TransferPoint[], key: keyof TransferPoint, x: (i: number) => number, y: (v: number) => number) {
  let path = "";
  let previous: number | null = null;
  points.forEach((point, i) => {
    const value = point[key];
    if (value === null || !Number.isFinite(value)) {
      previous = null;
      return;
    }
    const start = previous === null || (key === "phase" && Math.abs(previous - value) > 180);
    path += `${start ? "M" : "L"}${x(i).toFixed(1)},${y(value).toFixed(1)}`;
    previous = value;
  });
  return path;
}

export function CrossfeedPlot({ config, rate, on }: { config: CrossfeedConfig; rate: number; on: boolean }) {
  const [mode, setMode] = useState<"paths" | "ms">("paths");
  const [cursor, setCursor] = useState(204);
  const wrap = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(480);
  useEffect(() => {
    const observer = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width));
    observer.observe(wrap.current!);
    return () => observer.disconnect();
  }, []);
  const max = Math.min(20000, rate / 2);
  const freqs = useMemo(() => plotFreqs(20, max, LAST + 1), [max]);
  const response = useMemo(() => crossfeedResponse(config, rate, freqs), [config, rate, freqs]);
  const side = { label: "Side", points: response.side };
  const curves = !response.mid ? [side] : mode === "ms"
    ? [{ label: "Mid", points: response.mid }, side]
    : [{ label: "Direct", points: response.direct }, { label: "Cross", points: response.cross }];
  const colours = ["var(--accent)", "var(--ch-r)"];
  const span = Math.max(1, width - LEFT - 18);
  const x = (i: number) => LEFT + i / LAST * span;
  const hzX = (hz: number) => LEFT + Math.log(hz / 20) / Math.log(max / 20) * span;
  const ticks = width < 440 ? [20, 100, 1000, 10000] : [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];
  const marks = [
    ...(response.mid && config.mode !== "none" ? [crossfeedParams(config).cutoffHz] : []),
    ...(config.width_shape === "above_bass" && config.width !== 1 ? [config.width_corner_hz ?? 700] : []),
    ...(config.mono_bass ? [monoBassHz(config)] : []),
  ];
  const readings = curves.map(({ label, points }) => {
    const { db, phase } = points[cursor];
    return `${label} ${fmtDb(db)} dB / ${phase === null ? "–" : fmtDb(phase) + "°"}`;
  });
  return (
    <div className="miniplot" ref={wrap}>
      <div className="row">
        <span className="k">{on ? "Response" : "Preview"}</span>
        {response.mid ? (
          <Seg label="Stereo response" value={mode} onChange={setMode}
            options={[["paths", "Direct / Cross"], ["ms", "Mid / Side"]]} />
        ) : <span className="hint">Side processing only · excludes measured responses and trims</span>}
      </div>
      <svg width="100%" height={274} role="slider" tabIndex={0} aria-label="Magnitude and phase at frequency"
        aria-valuemin={0} aria-valuemax={LAST} aria-valuenow={cursor}
        aria-valuetext={`${Math.round(freqs[cursor])} Hz, ${readings.join(", ")}`}
        onPointerMove={(e) => setCursor(clamp(Math.round((e.clientX - e.currentTarget.getBoundingClientRect().left - LEFT) / span * LAST), 0, LAST))}
        onKeyDown={(e) => {
          const next = { ArrowLeft: cursor - 1, ArrowRight: cursor + 1, ArrowDown: cursor - 1, ArrowUp: cursor + 1, Home: 0, End: LAST }[e.key];
          if (next === undefined) return;
          e.preventDefault();
          setCursor(clamp(next, 0, LAST));
        }}>
        {axes.map(({ key, top, ticks: values, unit }) => {
          const hi = values[0];
          const lo = values[values.length - 1];
          const y = (v: number) => top + HEIGHT * (hi - clamp(v, lo, hi)) / (hi - lo);
          return (
            <g key={key}>
              <rect x={LEFT} y={top} width={span} height={HEIGHT} className="mp-bg" />
              {values.map((v) => (
                <g key={v}>
                  <line x1={LEFT} x2={x(LAST)} y1={y(v)} y2={y(v)} className={v ? "mp-grid" : "mp-grid strong"} />
                  <text x={LEFT - 6} y={y(v)} dominantBaseline="middle" textAnchor="end" className="mp-text">{fmtDb(v, 0)}{unit}</text>
                </g>
              ))}
              {ticks.filter((hz) => hz <= max).map((hz) => (
                <g key={hz}>
                  <line x1={hzX(hz)} x2={hzX(hz)} y1={top} y2={top + HEIGHT} className="mp-grid" />
                  {key === "phase" && <text x={hzX(hz)} y={top + HEIGHT + 17} textAnchor="middle" className="mp-text">{fmtFreq(hz)}</text>}
                </g>
              ))}
              {marks.map((hz, i) => <line key={i} x1={hzX(hz)} x2={hzX(hz)} y1={top} y2={top + HEIGHT} className="mp-mark" />)}
              {curves.map(({ label, points }, i) => (
                <path key={label} className="mp-line" d={transferPath(points, key, x, y)} stroke={colours[i]} strokeWidth={2} strokeDasharray={i ? "5 4" : undefined} />
              ))}
              <line x1={x(cursor)} x2={x(cursor)} y1={top} y2={top + HEIGHT} stroke="var(--muted)" />
            </g>
          );
        })}
      </svg>
      <div className="legend mp-legend">
        <span>{Math.round(freqs[cursor])} Hz</span>
        {readings.map((reading, i) => (
          <span key={i}><i className={i ? "dash" : undefined} style={{ color: colours[i], background: i ? undefined : colours[i] }} />{reading}</span>
        ))}
      </div>
    </div>
  );
}

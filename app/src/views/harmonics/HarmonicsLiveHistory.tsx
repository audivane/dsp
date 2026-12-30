import { useMemo, useState, type ReactNode } from "react";
import type { HarmonicsLive } from "../../api/types";
import { Seg } from "../../components/Seg";
import { fmtDb } from "../../lib/format";
import { HISTORY_RANGES, bucketHistory, liveHistory, type HistoryRange, type LiveBucket } from "../../lib/harmonics/harmonicsLive";
import { monotonePathD } from "../../lib/plot/spectrum";
import { POLL_MS } from "../../lib/harmonics/useHarmonicsLive";
import { usePlotWidth } from "../../lib/plot/usePlotWidth";
import { store, useApp } from "../../store/store";
import type { LiveGraphs } from "./HarmonicsLiveGraphs";

/** The history chart's narrowest bucket. */
const MIN_BUCKET_MS = 2 * POLL_MS;

/** The shared hide set's keys of the history's own lines. */
const KEY_RESIDUAL = 401;
const KEY_MUSIC = 200;
const KEY_SAG = 300;

const RANGE_TEXT: Record<HistoryRange, string> = { 30000: "30 s", 120000: "2 min", 600000: "10 min" };

const MAIN_H = 150;
const SAG_H = 46;
const MUSIC_H = 46;
const GAP = 10;
const AXIS_H = 18;
const PAD_L = 46;
const PAD_R = 14;
const PAD_T = 8;

/** Time-axis ticks for a span: every 5 s, 20 s or a minute. */
function timeTicks(t0: number, t1: number): number[] {
  const span = t1 - t0;
  const step = span <= 30000 ? 5000 : span <= 120000 ? 20000 : 60000;
  const out: number[] = [];
  for (let t = Math.ceil(t0 / step) * step; t <= t1; t += step) out.push(t);
  return out;
}

/** Every k-th time label, so labels (up to about 90 px with AM or PM) do not overlap on a narrow chart. */
function thinTicks(ticks: number[], plotW: number): number[] {
  const fit = Math.max(2, Math.floor(plotW / 96));
  const k = Math.ceil(ticks.length / fit);
  return k <= 1 ? ticks : ticks.filter((_, i) => i % k === 0);
}

const clock = (t: number) => new Date(t).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });

/** The buckets' values as runs of points at their centres, broken at gaps. */
function runs(buckets: readonly LiveBucket[], value: (b: LiveBucket) => number | null, x: (t: number) => number, y: (v: number) => number): { xs: number[]; ys: number[]; b: LiveBucket[] }[] {
  const out: { xs: number[]; ys: number[]; b: LiveBucket[] }[] = [];
  let run: { xs: number[]; ys: number[]; b: LiveBucket[] } | null = null;
  for (const b of buckets) {
    const v = value(b);
    if (v === null) {
      run = null;
      continue;
    }
    if (!run) out.push((run = { xs: [], ys: [], b: [] }));
    run.xs.push(x((b.t0 + b.t1) / 2));
    run.ys.push(y(v));
    run.b.push(b);
  }
  return out;
}

/** A smooth line through the buckets' values (a monotone cubic through their centres), broken at gaps. */
function path(buckets: readonly LiveBucket[], value: (b: LiveBucket) => number | null, x: (t: number) => number, y: (v: number) => number): string {
  return runs(buckets, value, x, y)
    .map((r) => {
      if (r.xs.length > 1) return monotonePathD(r.xs, r.ys);
      const b = r.b[0];
      return `M${x(b.t0).toFixed(1)},${r.ys[0].toFixed(1)}H${x(b.t1).toFixed(1)}`;
    })
    .join("");
}

/**
 * The area from `bottom` up to a smooth envelope through the buckets'
 * values (the strips' fills), broken at gaps. A lone bucket
 * is its own column.
 */
function area(buckets: readonly LiveBucket[], value: (b: LiveBucket) => number | null, x: (t: number) => number, y: (v: number) => number, bottom: number): string {
  const f = (v: number) => v.toFixed(1);
  return runs(buckets, value, x, y)
    .map((r) => {
      if (r.xs.length === 1) {
        const b = r.b[0];
        return `M${f(x(b.t0))},${bottom}L${f(x(b.t0))},${f(r.ys[0])}L${f(x(b.t1))},${f(r.ys[0])}L${f(x(b.t1))},${bottom}Z`;
      }
      return `M${f(r.xs[0])},${bottom}${monotonePathD(r.xs, r.ys, true)}L${f(r.xs[r.xs.length - 1])},${bottom}Z`;
    })
    .join("");
}

function useHidden(): [Set<number>, (k: number) => void] {
  const hidden = useApp((a) => a.harmGraph.hidden);
  const set = useMemo(() => new Set(hidden), [hidden]);
  const toggle = (k: number) => store().setHarmGraph({ hidden: set.has(k) ? hidden.filter((h) => h !== k) : [...hidden, k] });
  return [set, toggle];
}

/**
 * The nonlinear residual over time, with music and sag on separate scales.
 * The legend shows current levels when the chart is pinned above the cards.
 */
/**
 * `narrow` (the compact and medium layouts): a tap shows the readout, in a
 * line under the chart, and the time labels thin out to fit.
 */
export function LiveHistoryChart({ frame, version, g, height, resize, head, onTop = false, narrow = false }: { frame: HarmonicsLive | null; version: number; g: LiveGraphs; height?: number; resize?: ReactNode; head?: ReactNode; onTop?: boolean; narrow?: boolean }) {
  const [wrap, w] = usePlotWidth(240);
  const { range, setRange } = g;
  const [hover, setHover] = useState<number | null>(null);
  const [hidden, toggle] = useHidden();
  const axisRef = g.axis;
  // The newest frame's time: the chart's right edge moves with the data.
  const now = Date.now();
  const plotW = Math.max(60, w - PAD_L - PAD_R);
  // At least two polls per bucket: narrower buckets mostly hold no frame,
  // which broke the lines into dots and left the hover readout blinking.
  const n = Math.max(10, Math.min(Math.floor(plotW / 3), 400, Math.floor(range / MIN_BUCKET_MS)));
  // Bucket edges on a fixed grid (multiples of the bucket width), so a point
  // stays in its bucket as the chart scrolls and the past doesn't reshuffle.
  const buckets = useMemo(
    () => {
      const w = range / n;
      return bucketHistory(liveHistory.points, Math.ceil(now / w) * w, range, n);
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [version, range, n],
  );
  const t1 = buckets.length ? buckets[buckets.length - 1].t1 : now;
  const t0 = t1 - range;
  const x = (t: number) => PAD_L + ((t - t0) / range) * plotW;
  // Fit the residual's range, including levels near the reference floor.
  let lo = Infinity;
  let hi = -Infinity;
  for (const b of buckets) {
    if (b.residual === null) continue;
    lo = Math.min(lo, b.residual);
    hi = Math.max(hi, b.residual);
  }
  // In 20 dB steps and sticky, so it doesn't jump as the window scrolls:
  // it widens at once to fit a new level, narrows only once an end has
  // 40 dB unused, keeps its range through silence, and resets for a new time range.
  const axisKey = String(range);
  if (Number.isFinite(lo)) {
    const t0 = Math.floor((lo - 5) / 20) * 20;
    const t1 = Math.ceil((hi + 3) / 20) * 20;
    const a = axisRef.current;
    if (!a || a.key !== axisKey) axisRef.current = { key: axisKey, y0: t0, y1: t1 };
    else {
      if (t0 < a.y0 || t0 - a.y0 >= 40) a.y0 = t0;
      if (t1 > a.y1 || a.y1 - t1 >= 40) a.y1 = t1;
    }
  }
  const y0 = axisRef.current?.y0 ?? -80;
  const y1 = Math.max(y0 + 20, axisRef.current?.y1 ?? -20);
  const hasSag = buckets.some((b) => (b.sag ?? 0) > 0.005) || (frame?.layers.length ?? 0) > 0;
  const showMusic = !hidden.has(KEY_MUSIC);
  // Hiding a strip's line from the legend removes its strip, as for the music.
  const showSag = hasSag && !hidden.has(KEY_SAG);
  const strips = (showMusic ? MUSIC_H + GAP : 0) + (showSag ? SAG_H + GAP : 0);
  const mainH = height ? Math.max(80, height - PAD_T - strips - AXIS_H) : MAIN_H;
  const top = PAD_T;
  const bottom = PAD_T + mainH;
  const y = (v: number) => bottom - ((Math.max(y0, Math.min(y1, v)) - y0) / (y1 - y0)) * mainH;
  const yTicks: number[] = [];
  const tickStep = y1 - y0 > 60 || mainH < 110 ? 20 : 10;
  for (let v = Math.ceil(y0 / tickStep) * tickStep; v <= y1; v += tickStep) yTicks.push(v);
  // The music's level in its own strip (its own scale, −60..0 dBFS), so it
  // doesn't read against the residual's axis.
  const musicTop = bottom + GAP;
  const yMusic = (v: number) => musicTop + MUSIC_H - ((Math.max(-60, Math.min(0, v)) + 60) / 60) * MUSIC_H;
  // The sag strip: 0 at its top down to the deepest sag seen (at least 1 dB).
  const sagTop = (showMusic ? musicTop + MUSIC_H : bottom) + GAP;
  const sagMax = Math.max(1, Math.ceil(buckets.reduce((m, b) => Math.max(m, b.sag ?? 0), 0) * 2) / 2);
  const ySag = (v: number) => sagTop + (Math.min(sagMax, Math.max(0, v)) / sagMax) * SAG_H;
  const axisTop = showSag ? sagTop + SAG_H : showMusic ? musicTop + MUSIC_H : bottom;
  const h = axisTop + AXIS_H;
  const cur = frame?.state === "playing" ? frame : null;
  const hb = hover !== null ? buckets[hover] : null;
  const accent = "var(--accent)";
  const items: { k: number; label: string; value: string; colour: string; title: string }[] = [
    {
      k: KEY_RESIDUAL,
      label: "Nonlinear residual",
      value: onTop && cur ? cur.nonlinear_db == null ? "Unavailable" : `${fmtDb(cur.nonlinear_db, 1)} dB` : "",
      colour: accent,
      title: "Average residual power relative to the quiet linear prediction. Gaps mark intervals without a valid reference.",
    },
    ...(hasSag
      ? [
          {
            k: KEY_SAG,
            label: "Sag",
            value: onTop && cur ? `${fmtDb(-cur.layers.reduce((m, l) => Math.max(m, l.sag_db), 0), 1)} dB` : "",
            colour: "var(--bad)",
            title: "How far the supply rail sags (the largest sag across models): its own strip at the bottom, in dB.",
          },
        ]
      : []),
    { k: KEY_MUSIC, label: "Path input", value: onTop && cur ? `${fmtDb(cur.music_level_dbfs, 0)} dBFS` : "", colour: "var(--muted)", title: "The level going into the path (a mono average, RMS + 3 dB) in its own strip under the chart, −60 to 0 dBFS, to read peaks against loud passages." },
  ];
  const onMove = (e: React.MouseEvent<SVGSVGElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const px = e.clientX - r.left;
    if (px < PAD_L || px > PAD_L + plotW) return setHover(null);
    // The nearest bucket with music, within a few, so the readout doesn't blink over a short gap.
    const i = Math.min(buckets.length - 1, Math.max(0, Math.floor(((px - PAD_L) / plotW) * buckets.length)));
    for (let d = 0; d <= 3; d++)
      for (const j of [i - d, i + d]) if (buckets[j]?.n) return setHover(j);
    setHover(null);
  };
  const tipX = hb ? x((hb.t0 + hb.t1) / 2) : 0;
  return (
    <div className="harm-live-history" ref={wrap}>
      <div className="row harm-graph-head">
        <span className="k harm-graph-title" title="Nonlinear residual and sag over time, kept for ten minutes while this page is open.">
          History
        </span>
        <Seg<HistoryRange> label="Time range" value={range} onChange={setRange} options={HISTORY_RANGES.map((r) => [r, RANGE_TEXT[r], `The last ${RANGE_TEXT[r]}`])} />
        <div className="spacer" />
        {head}
      </div>
      <div className="harm-live-chart">
        <svg width={w} height={h} role="img" aria-label="Nonlinear residual over time" onMouseMove={onMove} onMouseLeave={() => setHover(null)} onClick={narrow ? onMove : undefined}>
          <rect x={PAD_L} y={top} width={plotW} height={mainH} className="mp-bg" />
          {yTicks.map((v) => (
            <g key={"y" + v}>
              <line x1={PAD_L} x2={PAD_L + plotW} y1={y(v)} y2={y(v)} className="mp-grid" />
              <text x={PAD_L - 6} y={y(v)} className="mp-text" textAnchor="end" dominantBaseline="middle">
                {fmtDb(v, 0)}
              </text>
            </g>
          ))}
          {(narrow ? thinTicks(timeTicks(t0, t1), plotW) : timeTicks(t0, t1)).map((t) => (
            <g key={"t" + t}>
              <line x1={x(t)} x2={x(t)} y1={top} y2={axisTop} className="mp-grid minor" />
              <text x={x(t)} y={h - 5} className="mp-text" textAnchor="middle">
                {clock(t)}
              </text>
            </g>
          ))}
          {showMusic && (
            <>
              <rect x={PAD_L} y={musicTop} width={plotW} height={MUSIC_H} className="mp-bg" />
              <line x1={PAD_L} x2={PAD_L + plotW} y1={yMusic(-30)} y2={yMusic(-30)} className="mp-grid minor" />
              <text x={PAD_L - 6} y={musicTop + 1} className="mp-text" textAnchor="end" dominantBaseline="hanging">
                music
              </text>
              <text x={PAD_L - 6} y={yMusic(-30)} className="mp-text" textAnchor="end" dominantBaseline="middle">
                {fmtDb(-30, 0)}
              </text>
              <text x={PAD_L - 6} y={musicTop + MUSIC_H} className="mp-text" textAnchor="end" dominantBaseline="auto">
                {fmtDb(-60, 0)}
              </text>
              <path d={area(buckets, (b) => b.music, x, yMusic, musicTop + MUSIC_H)} className="harm-live-music-fill" />
              <path d={path(buckets, (b) => b.music, x, yMusic)} fill="none" className="harm-live-music" />
            </>
          )}
          {!hidden.has(KEY_RESIDUAL) && (
            <path d={path(buckets, (b) => b.residual, x, y)} className="harm-live-residual" fill="none" style={{ stroke: accent }} strokeWidth={2} strokeLinejoin="round" />
          )}
          {showSag && (
            <>
              <rect x={PAD_L} y={sagTop} width={plotW} height={SAG_H} className="mp-bg" />
              <line x1={PAD_L} x2={PAD_L + plotW} y1={ySag(sagMax / 2)} y2={ySag(sagMax / 2)} className="mp-grid minor" />
              <text x={PAD_L - 6} y={sagTop + 1} className="mp-text" textAnchor="end" dominantBaseline="hanging">
                sag
              </text>
              <text x={PAD_L - 6} y={sagTop + SAG_H} className="mp-text" textAnchor="end" dominantBaseline="auto">
                {fmtDb(-sagMax, sagMax % 1 ? 1 : 0)} dB
              </text>
              <path d={area(buckets, (b) => (b.sag === null ? null : -b.sag), x, (v) => ySag(-v), sagTop)} className="harm-live-sag-fill" />
              <path d={path(buckets, (b) => b.sag, x, ySag)} fill="none" className="harm-live-sag" />
            </>
          )}
          {hb && hb.n > 0 && <line x1={tipX} x2={tipX} y1={top} y2={axisTop} className="harm-live-cursor" />}
        </svg>
        {resize}
        {!narrow && hb && hb.n > 0 && (
          <div className="harm-live-tip" style={tipX > w / 2 ? { right: w - tipX + 8 } : { left: tipX + 8 }}>
            <div className="hint">{clock((hb.t0 + hb.t1) / 2)}</div>
            <div>Nonlinear residual {hb.residual === null ? "unavailable" : `${fmtDb(hb.residual, 1)} dB`}</div>
            {hasSag && <div>Sag {fmtDb(-(hb.sag ?? 0), 2)} dB</div>}
            <div>Music {fmtDb(hb.music ?? -160, 1)} dBFS</div>
          </div>
        )}
      </div>
      {narrow && (
        <p className="harm-tap-readout" aria-live="polite">
          {hb && hb.n > 0
            ? `${clock((hb.t0 + hb.t1) / 2)}  residual ${hb.residual === null ? "unavailable" : `${fmtDb(hb.residual, 1)} dB`}${hasSag ? `  sag ${fmtDb(-(hb.sag ?? 0), 2)} dB` : ""}  music ${fmtDb(hb.music ?? -160, 1)} dBFS`
            : "Tap the chart for a reading."}
        </p>
      )}
      <div className="legend mp-legend">
        {items.map((c) => (
          <button key={c.k} type="button" className="legend-toggle" aria-pressed={!hidden.has(c.k)} title={(hidden.has(c.k) ? `Show ${c.label}. ` : `Hide ${c.label}. `) + c.title} onClick={() => toggle(c.k)}>
            <i style={{ background: c.colour }} />
            {c.label} {c.value && <span className="mono harm-live-val">{c.value}</span>}
          </button>
        ))}
        <span className="hint">dB relative to the quiet prediction</span>
      </div>
    </div>
  );
}

/** The level and frequency sweep plots, their axes, legends and zoom state. */

import { useMemo, type ReactNode } from "react";
import type { HarmonicsLive, HarmonicsReadout } from "../../api/types";
import { ResizeHandle } from "../../components/ResizeHandle";
import { firstAliasedFreq, freqCurves, sweepCurves } from "../../lib/effects";
import { fmtDb, fmtRate, minus } from "../../lib/format";
import { HARM_Y_FLOOR_DB, dbToPct, fmtPctNum, fmtPctValue, harmY, harmYTicks, parsePctLimit, pctAxisPad, pctAxisTicks, pctTick, type HarmUnit } from "../../lib/harmonics/harmonicsPlot";
import { liveFreqs, musicWeights } from "../../lib/harmonics/harmonicsLive";
import { sameView, type ViewLimits, type ViewRange } from "../../lib/plot/plotView";
import type { PersistentHeightState } from "../../lib/plot/plotHeight";
import { usePlotWidth } from "../../lib/plot/usePlotWidth";
import { store, useApp } from "../../store/store";
import { cssVar } from "../../theme";
import { bandColor } from "../eq/eqColors";
import { aliasedLines, fmtHz, fmtLevel, loudestText } from "./HarmonicsFormat";
import { ZoomPlot, type PlotGeom } from "../plot/ZoomPlot";

// The frequency plot's margins: the same as the level plot's zoom canvas
// beside it, so the two plot areas, axes and legends line up.
const PL = 48;
const PR = 14;
const PT = 12;
const PB = 24;

/** Horizontal grid lines and labels of the level axis (dB or log %). */
function YAxis({ unit, w, h }: { unit: HarmUnit; w: number; h: number }) {
  const ticks = harmYTicks(unit, h - PT - PB);
  return (
    <>
      {ticks.map((t) => {
        const y = harmY(unit, t.db, PT, h - PB);
        return (
          <g key={"y" + t.db.toFixed(3)}>
            <line x1={PL} x2={w - PR} y1={y} y2={y} className={"mp-grid" + (t.major ? "" : " minor")} />
            {t.label !== null && (
              <text x={PL - 6} y={y} className="mp-text" textAnchor="end" dominantBaseline="middle">
                {minus(t.label)}
              </text>
            )}
          </g>
        );
      })}
    </>
  );
}

const floorText = (unit: HarmUnit) => (unit === "pct" ? fmtPctValue(HARM_Y_FLOOR_DB.pct) : `${minus(String(HARM_Y_FLOOR_DB.db))} dB`);

/** The drag handle under a plot: one height shared by both plots. */
export function PlotResize({ size, label }: { size: PersistentHeightState; label: string }) {
  return (
    <ResizeHandle
      label={label}
      value={size.height}
      min={size.minHeight}
      max={size.maxHeight}
      onChange={size.setHeight}
      onCommit={size.commitHeight}
      onStep={size.stepHeight}
      onReset={size.resetHeight}
    />
  );
}

/** The loudest of H10–H15 in a readout point (`levels` is H2..H15), with its order; every level in the tooltip. */
export function HighOrdersCell({ levels, unit }: { levels: readonly number[]; unit: HarmUnit }) {
  const high = levels.slice(8).map((db, i) => ({ k: i + 10, db }));
  const top = high.reduce((a, b) => (b.db > a.db ? b : a), high[0]);
  if (!top || top.db <= -199) return <td className="mono">-</td>;
  return (
    <td className="mono" title={high.map((h) => `H${h.k} ${fmtLevel(h.db, unit)}`).join("\n")}>
      {fmtLevel(top.db, unit)} <span className="hint">H{top.k}</span>
    </td>
  );
}

/** The level plot's home: −40..0 dBFS, from 10 dB over the loudest curve down to 10 dB under the quietest (−200 at most). */
export function levelHome(curves: readonly (readonly number[])[]): ViewRange {
  let lo = Infinity;
  let hi = -Infinity;
  for (const c of curves)
    for (const v of c)
      if (v > -199) {
        lo = Math.min(lo, v);
        hi = Math.max(hi, v);
      }
  if (!Number.isFinite(lo)) return { x0: -40, x1: 0, y0: -140, y1: 0 };
  return { x0: -40, x1: 0, y0: Math.max(-200, Math.floor(lo / 10) * 10 - 10), y1: Math.min(10, Math.ceil(hi / 10) * 10 + 10) };
}

const LEVEL_LIMITS: ViewLimits = { x0: -40, x1: 0, y0: -220, y1: 20, minSpanX: 1, minSpanY: 1 };

/** The orders hidden from both sweep plots (1: THD), shared through the store, and a toggle. */
function useHiddenOrders(): [Set<number>, (k: number) => void] {
  const hidden = useApp((a) => a.harmGraph.hidden);
  const set = useMemo(() => new Set(hidden), [hidden]);
  const toggle = (k: number) => store().setHarmGraph({ hidden: set.has(k) ? hidden.filter((h) => h !== k) : [...hidden, k] });
  return [set, toggle];
}

/** A plot legend whose entries hide or show their curve on click. */
function ToggleLegend({ items, hidden, onToggle }: { items: { k: number; label: string; colour: string }[]; hidden: Set<number>; onToggle: (k: number) => void }) {
  return (
    <>
      {items.map((c) => (
        <button key={c.k} type="button" className="legend-toggle" aria-pressed={!hidden.has(c.k)} title={hidden.has(c.k) ? `Show ${c.label}` : `Hide ${c.label}`} onClick={() => onToggle(c.k)}>
          <i style={{ background: c.colour }} />
          {c.label}
        </button>
      ))}
    </>
  );
}

/** The y axis props of a zoom plot in dB or log %. */
function yAxisProps(unit: HarmUnit, y0: number, padL: number) {
  if (unit === "db") return { yTick: (v: number, step: number) => minus(v.toFixed(step < 1 ? 1 : 0)), padL };
  return { yTicks: pctAxisTicks, yTick: (v: number) => pctTick(v), yLimitText: (v: number) => `${fmtPctNum(dbToPct(v))} %`, parseY: parsePctLimit, padL: pctAxisPad(y0, padL) };
}

/** H2–H15 (dBc) against input level (dBFS) from the readout's sweep, zoomable like the spectrum. */
export function LevelPlot({ readout, freq, unit, height: h, resize, now }: { readout: HarmonicsReadout; freq: number; unit: HarmUnit; height: number; resize: ReactNode; now: HarmonicsLive | null }) {
  const failures = (pts: HarmonicsReadout["sweep"]) =>
    new Map(pts?.filter(p => p.freq_hz === freq && p.failure).map(p => [p.input_dbfs, p.failure!] as const));
  const restErrors = failures(readout.sweep);
  const loadErrors = failures(readout.under_load);
  const { levels, orders } = sweepCurves(readout.sweep, freq);
  // Under load (sag/bias): the same tones simulated with the envelopes settled.
  const load = readout.under_load?.length ? sweepCurves(readout.under_load, freq) : null;
  const [hidden, toggle] = useHiddenOrders();
  const all = orders.map((db, k) => ({ k: k + 2, label: `H${k + 2}`, db, colour: bandColor(k), width: k + 2 > 9 ? 1 : 2 })).filter((c) => c.db.some((v) => v > -199));
  const curves = all.filter((c) => !hidden.has(c.k));
  const home = useMemo(() => levelHome([...orders, ...(load?.orders ?? [])]), [orders, load]);
  // The zoom lives in the store (null: fitted to the curves).
  const stored = useApp((a) => a.harmGraph.levelView);
  const view = stored ?? home;
  const setView = (v: ViewRange) => store().setHarmGraph({ levelView: sameView(v, home) ? null : v });
  if (levels.length < 2) return null;
  // How much quieter a full-scale sine comes out under load (the sag).
  const gainAt = (pts: HarmonicsReadout["sweep"]) => pts?.find((p) => !p.failure && p.freq_hz === freq && p.input_dbfs === 0)?.gain_db;
  const restGain = gainAt(readout.sweep);
  const loadGain = gainAt(readout.under_load);
  const sagDb = restGain !== undefined && loadGain !== undefined ? restGain - loadGain : 0;
  const draw = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    const line = (db: number[], at: number[], colour: string, width: number, dash: number[]) => {
      ctx.strokeStyle = colour;
      ctx.lineWidth = width;
      ctx.setLineDash(dash);
      ctx.beginPath();
      const gaps = at === levels ? restErrors : loadErrors;
      let drawing = false;
      db.forEach((v, i) => {
        if (gaps.has(at[i])) {
          drawing = false;
          return;
        }
        const x = g.xOf(at[i]);
        const y = Math.min(g.top + g.h + 50, g.yOf(Math.max(-250, v)));
        if (drawing) ctx.lineTo(x, y);
        else ctx.moveTo(x, y);
        drawing = true;
      });
      ctx.stroke();
    };
    for (const c of curves) line(c.db, levels, c.colour, c.width, []);
    if (load && load.levels.length > 1) for (const c of curves) line(load.orders[c.k - 2], load.levels, c.colour, 1.5, [5, 3]);
    ctx.setLineDash([]);
    // You are here: the music's level now (its sine-equivalent level, the
    // sweep's scale), at the slider's tone.
    if (now && now.music_level_dbfs >= g.view.x0 - 20) {
      const at = Math.min(g.view.x1, Math.max(g.view.x0, now.music_level_dbfs));
      const xm = Math.round(g.xOf(at)) + 0.5;
      ctx.save();
      ctx.strokeStyle = cssVar("--accent");
      ctx.globalAlpha = 0.85;
      ctx.lineWidth = 1.5;
      ctx.setLineDash([3, 3]);
      ctx.beginPath();
      ctx.moveTo(xm, g.top);
      ctx.lineTo(xm, g.top + g.h);
      ctx.stroke();
      ctx.setLineDash([]);
      ctx.fillStyle = cssVar("--accent");
      ctx.font = "600 10.5px " + cssVar("--mono");
      ctx.textAlign = xm > g.left + g.w - 170 ? "right" : "left";
      ctx.textBaseline = "top";
      ctx.fillText(now.music_level_dbfs < g.view.x0 ? "◂ now: the music's level" : "now: the music's level", xm + (ctx.textAlign === "right" ? -4 : 4), g.top + 4);
      ctx.restore();
    }
  };
  const fmtV = (db: number) => (db <= -199 ? "none" : unit === "pct" ? fmtPctValue(db) : `${fmtDb(db, 1)} dB`);
  const readoutAt = (x: number) => {
    // The nearest swept level: its loudest three orders.
    let i = 0;
    for (let j = 1; j < levels.length; j++) if (Math.abs(levels[j] - x) < Math.abs(levels[i] - x)) i = j;
    const reason = restErrors.get(levels[i]);
    if (reason) return { x: levels[i], y: null, text: `${fmtDb(levels[i], 0, false)} dBFS / ${reason}` };
    const top = curves
      .map((c) => ({ k: c.k, db: c.db[i] }))
      .sort((a, b) => b.db - a.db)
      .slice(0, 3);
    return { x: levels[i], y: top[0]?.db ?? null, text: `${fmtDb(levels[i], 0, false)} dBFS  ${top.map((t) => `H${t.k} ${fmtV(t.db)}`).join("  ")}` };
  };
  const { padL, ...yAxis } = yAxisProps(unit, view.y0, 48);
  return (
    <div className="miniplot">
      <ZoomPlot
        ariaLabel={`Harmonic levels against input level at ${fmtHz(freq)}${load ? ", at rest and under load" : ""}`}
        className="ups-canvas-wrap harm-level-plot"
        style={{ height: h }}
        scale="lin"
        view={view}
        home={home}
        limits={LEVEL_LIMITS}
        onView={setView}
        freqs={[]}
        mags={[]}
        mode="box"
        boxAxis="xy"
        drawCurve={draw}
        readout={readoutAt}
        xTick={(v) => (v === 0 ? "0 dBFS" : minus(String(Math.round(v * 10) / 10)))}
        {...yAxis}
        xMinStep={1}
        pad={{ l: padL, r: 14, t: 12, b: 24 }}
      />
      {resize}
      {all.length > 0 ? (
        <div className="legend mp-legend">
          <ToggleLegend items={all} hidden={hidden} onToggle={toggle} />
          <span>
            {fmtHz(freq)} / {unit === "pct" ? "% of" : "dB relative to"} the fundamental
          </span>
          {now && (
            <span className="harm-legend-now" title={`The dotted line is the music playing now, at its level (${fmtDb(now.music_level_dbfs, 1, false)} dBFS: RMS + 3 dB, the level of a sine of the same power). The curves are for a single ${fmtHz(freq)} sine at each level, not for the music: read them at the line to see what a ${fmtHz(freq)} tone at the music's level would get.`}>
              <i className="dash" style={{ color: "var(--accent)" }} />
              now: the music's level, {fmtDb(now.music_level_dbfs, 0, false)} dBFS; the curves are a {fmtHz(freq)} sine
            </span>
          )}
          {load && (
            <>
              <span title="Sag and bias idle: a note that starts after a quiet passage.">
                <i className="harm-key-line" />
                at rest
              </span>
              <span title="A steady sine after the sag and bias have settled on it: a sustained loud passage.">
                <i className="dash harm-key-line" />
                under load
              </span>
            </>
          )}
        </div>
      ) : (
        !restErrors.size && <p className="stage-note">No harmonics at this tone.</p>
      )}
      {[restErrors, loadErrors].map((errors, i) => errors.size > 0 && (
        <p key={i} className="stage-note warn-t">
          {i ? "Under load" : "Level sweep"} / {errors.size} failed / {errors.values().next().value}
        </p>
      ))}
      {load && Math.abs(sagDb) >= 0.05 && (
        <p className="stage-note" title="Under load: a steady sine after the sag envelope settles. The sagging rail compresses the curve, so loud passages come out quieter and more distorted.">
          Under load, a full-scale sine comes out {fmtDb(sagDb, 2, false)} dB quieter than at rest.
        </p>
      )}
    </div>
  );
}

const F_MIN = 20;
const F_MAX = 20000;

/**
 * THD and H2–H15 (dBc) against frequency at one sine level, from the
 * readout's `freq_sweep`. An order's line ends where it lands above Nyquist
 * (it folds back: not a harmonic of the tone there).
 */
export function FreqPlot({ readout, levelDbfs, unit, height, resize, now }: { readout: HarmonicsReadout; levelDbfs: number; unit: HarmUnit; height: number; resize: ReactNode; now: HarmonicsLive | null }) {
  const [wrap, outerW] = usePlotWidth(200);
  // The drawing inside the framed box's 1 px border, as the level plot's canvas.
  const w = outerW - 2;
  const h = height - 2;
  const floor = HARM_Y_FLOOR_DB[unit];
  const failed = readout.freq_sweep?.filter(p => p.input_dbfs === levelDbfs && p.failure) ?? [];
  const gaps = new Set(failed.map(p => p.freq_hz));
  const { freqs, thd, orders, above } = freqCurves(readout.freq_sweep, levelDbfs);
  const [hidden, toggle] = useHiddenOrders();
  if (freqs.length < 2) return null;
  const x = (f: number) => PL + (Math.log(f / F_MIN) / Math.log(F_MAX / F_MIN)) * (w - PL - PR);
  const y = (db: number) => harmY(unit, db, PT, h - PB);
  const all = [
    { k: 1, label: "THD", db: thd, gap: freqs.map(f => gaps.has(f)), colour: "var(--fg)", width: 2.5 },
    ...orders.map((db, i) => ({ k: i + 2, label: `H${i + 2}`, db, gap: above[i].map((alias, j) => alias || gaps.has(freqs[j])), colour: bandColor(i), width: i + 2 > 9 ? 1 : 1.5 })),
  ].filter((c) => c.db.some((v, i) => v > floor && !c.gap[i]));
  const curves = all.filter((c) => !hidden.has(c.k));
  const xTicks = [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];
  // Breaks the line where the order is above Nyquist.
  const path = (db: number[], gap: boolean[]) => {
    let d = "";
    let pen = false;
    db.forEach((v, i) => {
      if (gap[i]) {
        pen = false;
        return;
      }
      d += `${pen ? "L" : "M"}${x(freqs[i]).toFixed(1)},${y(v).toFixed(1)}`;
      pen = true;
    });
    return d;
  };
  const aliasedFrom = firstAliasedFreq(readout.freq_sweep, levelDbfs);
  // You are here: where the music's energy is now, shaded (half-bin columns of the live spectrum).
  const shade = (() => {
    if (!now || now.music.length === 0) return [];
    const fs = liveFreqs(now, now.music.length);
    const wts = musicWeights(now.music, fs);
    const half = Math.pow(2, 0.5 / now.bins_per_octave);
    return fs
      .map((f, i) => ({ x0: x(Math.max(F_MIN, f / half)), x1: x(Math.min(F_MAX, f * half)), w: wts[i] }))
      .filter((r) => r.w > 0 && r.x1 > r.x0);
  })();
  return (
    <div className="miniplot" ref={wrap}>
      <div className="ups-canvas-wrap harm-freq-plot" style={{ height }}>
        <svg width={w} height={h} role="img" aria-label={`THD and H2 to H15 against frequency at ${fmtDb(levelDbfs, 0, false)} dBFS`}>
          {shade.map((r, i) => (
            <rect key={"s" + i} x={r.x0} width={r.x1 - r.x0} y={PT} height={h - PT - PB} className="harm-now-shade" style={{ opacity: 0.28 * r.w }} />
          ))}
          {now && now.centroid_hz >= F_MIN && now.centroid_hz <= F_MAX && <line x1={x(now.centroid_hz)} x2={x(now.centroid_hz)} y1={PT} y2={h - PB} className="harm-now-centre" />}
          <YAxis unit={unit} w={w} h={h} />
          {xTicks.map((t) => (
            <g key={"x" + t}>
              <line x1={x(t)} x2={x(t)} y1={PT} y2={h - PB} className={"mp-grid" + (t === 1000 ? " strong" : "")} />
              <text x={x(t)} y={h - PB + 13} className="mp-text" textAnchor="middle" dominantBaseline="middle">
                {t >= 1000 ? `${t / 1000}k` : t}
              </text>
            </g>
          ))}
          {[...curves].reverse().map((c) => (
            <path key={c.k} d={path(c.db, c.gap)} fill="none" style={{ stroke: c.colour }} strokeWidth={c.width} strokeLinejoin="round" />
          ))}
        </svg>
      </div>
      {resize}
      {all.length > 0 ? (
        <div className="legend mp-legend">
          <ToggleLegend items={all} hidden={hidden} onToggle={toggle} />
          <span>
            {fmtDb(levelDbfs, 0, false)} dBFS / {unit === "pct" ? "% of" : "dB relative to"} the fundamental
          </span>
          {now && (
            <span className="harm-legend-now" title={`Shaded: where the music playing now has its energy (darker is louder, within 30 dB of its loudest band); the dotted line marks its centre, ${fmtHz(now.centroid_hz)}. The curves are for a single sine at ${fmtDb(levelDbfs, 0, false)} dBFS swept across the band, not for the music.`}>
              <i className="harm-now-key" />
              shaded: where the music is now; the curves are a {fmtDb(levelDbfs, 0, false)} dBFS sine
            </span>
          )}
        </div>
      ) : (
        !failed.length && <p className="stage-note">No harmonics above {floorText(unit)} at this level.</p>
      )}
      {failed.length > 0 && <p className="stage-note warn-t">Frequency sweep / {failed.length} failed / {failed[0].failure}</p>}
      {aliasedFrom !== undefined && (
        <p className="stage-note" title={"A harmonic above half the output rate folds back to another frequency: it is aliasing, not a harmonic of the tone, so it is left out of THD and the curves.\n\n" + aliasedLines(readout.freq_sweep, levelDbfs, unit)}>
          From {fmtHz(aliasedFrom)} up, some orders land above Nyquist at {fmtRate(readout.rate_hz)} and fold back: their lines end there, left out of THD{loudestText(readout.freq_sweep, levelDbfs, unit)}.
        </p>
      )}
    </div>
  );
}

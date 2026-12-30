import { useMemo, type ReactNode } from "react";
import type { HarmonicsLive } from "../../api/types";
import { GraphMenu, RangeSelect } from "../eq/EqNarrow";
import { Seg } from "../../components/Seg";
import { fmtDb } from "../../lib/format";
import { X_PRESETS, Y_PRESETS, xPresetSpan, type XPreset, type YPreset } from "../../lib/plot/graphPrefs";
import { holdSpectrum, liveFreqs } from "../../lib/harmonics/harmonicsLive";
import { sameView, type ViewLimits, type ViewRange } from "../../lib/plot/plotView";
import { smoothFractionalOctave, spectrumCurvePoints, traceMonotone } from "../../lib/plot/spectrum";
import { cssVar } from "../../theme";
import { fmtHz } from "./HarmonicsFormat";
import type { LiveGraphs, SpecUnit } from "./HarmonicsLiveGraphs";
import { SmoothingSelect } from "../plot/SpectrumLayer";
import { ZoomPlot, type PlotGeom } from "../plot/ZoomPlot";

/** How long the spectrum keeps the last frame once the music stops (then it falls away). */
const PAUSE_KEEP_MS = 1500;
const LIMITS: ViewLimits = { x0: 5, x1: 1_600_000, y0: -250, y1: 60, minSpanX: 1.05, minSpanY: 1 };
/** The animation's floor and ceiling (dB in the unit shown). */
const ANIM_FLOOR = -250;
const ANIM_CEIL = 60;
/** The top of the level presets: a little over a full-scale band, or over the music's level. */
const yTop = (unit: SpecUnit) => (unit === "dbr" ? 10 : 5);

/** The live spectrum's level span for a preset (Fit: down to just under the quietest trace, `fit`). */
export function liveYRange(p: YPreset, unit: SpecUnit, fit: number | null): { y0: number; y1: number } {
  const y1 = yTop(unit);
  if (p === "fit") return { y0: fit ?? (unit === "dbr" ? -160 : -180), y1 };
  return { y0: -Number(p), y1 };
}

/** Fit: 10 dB under the quietest level of the traces between `lo` and `hi` Hz, in 10 dB steps. */
export function liveFit(traces: readonly (readonly number[])[], freqs: readonly number[], lo: number, hi: number): number | null {
  let min = Infinity;
  for (const t of traces)
    for (let i = 0; i < freqs.length; i++) if (freqs[i] >= lo && freqs[i] <= hi && Number.isFinite(t[i])) min = Math.min(min, t[i]);
  return Number.isFinite(min) ? Math.max(LIMITS.y0, Math.floor(min / 10) * 10 - 10) : null;
}

const now = () => (typeof performance !== "undefined" ? performance.now() : Date.now());

/** The music's live spectrum with the quiet-reference residual over it. */
export function LiveSpectrum({ frame, g: s, height, resize, head }: { frame: HarmonicsLive | null; g: LiveGraphs; height?: number; resize?: ReactNode; head?: ReactNode }) {
  const { unit, setUnit, hold, setHold, held, last, lastAt, view, setView, smoothing, setSmoothing, presets, setPresets, fit, anim } = s;
  const playing = frame?.state === "playing" ? frame : null;
  const referenceInvalid = frame?.state === "waiting" || frame?.state === "off" || frame?.state === "hidden";
  if (playing) {
    if (playing.nonlinear_spectrum && !last.current?.nonlinear_spectrum) fit.current = null;
    last.current = playing;
    lastAt.current = Date.now();
  } else if (referenceInvalid && last.current?.nonlinear_spectrum) {
    last.current = { ...last.current, nonlinear_spectrum: undefined };
  }
  const f = last.current;
  const cleared = !playing && !hold && Date.now() - lastAt.current > PAUSE_KEEP_MS;
  const shift = unit === "dbr" && f ? -f.music_level_dbfs : 0;
  // Hold: per bin the largest level seen since it was turned on.
  const music = useMemo(() => {
    if (!playing) return held.current.music ?? f?.music ?? [];
    held.current.music = hold ? holdSpectrum(held.current.music, playing.music) : null;
    return hold ? held.current.music! : playing.music;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [frame, hold]);
  const residual = useMemo(() => {
    if (referenceInvalid || (playing && !playing.nonlinear_spectrum)) {
      held.current.residual = null;
      return [];
    }
    const bins = playing?.nonlinear_spectrum;
    if (!bins) return held.current.residual ?? f?.nonlinear_spectrum ?? [];
    held.current.residual = hold ? holdSpectrum(held.current.residual, bins) : null;
    return hold ? held.current.residual! : bins;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [frame, hold]);
  const bpo = f?.bins_per_octave ?? 24;
  // What the traces move toward: smoothed, in the unit shown.
  const targets = useMemo(() => {
    const sm = (v: readonly number[]) => smoothFractionalOctave(v, bpo, smoothing, ANIM_FLOOR).map((d) => d + shift);
    return { music: sm(music), residual: sm(residual) };
  }, [music, residual, smoothing, bpo, shift]);
  const a = anim.current;
  if (a.targets !== targets) {
    a.targets = targets;
    a.at = now();
  }
  const freqs = useMemo(() => (f ? liveFreqs(f, f.music.length) : []), [f]);
  const nyq = f ? f.rate / 2 : 384000;
  const xSpan = xPresetSpan(presets.x, nyq);
  if (presets.y === "fit" && fit.current === null && freqs.length) fit.current = liveFit([targets.music, targets.residual], freqs, xSpan.lo, xSpan.hi);
  const home: ViewRange = { x0: xSpan.lo, x1: xSpan.hi, ...liveYRange(presets.y, unit, fit.current) };
  const shown = view ?? home;
  const pickX = (x: XPreset) => {
    const sp = xPresetSpan(x, nyq);
    setPresets({ ...presets, x });
    const next = { ...home, x0: sp.lo, x1: sp.hi };
    setView(view ? (sameView({ ...view, x0: sp.lo, x1: sp.hi }, next) ? null : { ...view, x0: sp.lo, x1: sp.hi }) : null);
  };
  const pickY = (y: YPreset) => {
    if (y === "fit") fit.current = liveFit([targets.music, targets.residual], freqs, shown.x0, shown.x1);
    const r = liveYRange(y, unit, fit.current);
    setPresets({ ...presets, y });
    const next = { ...home, ...r };
    setView(view ? (sameView({ ...view, ...r }, next) ? null : { ...view, ...r }) : null);
  };
  // The preset that matches the view is lit (the remembered one first, when two give the same span).
  const xMatch = (p: XPreset) => {
    const sp = xPresetSpan(p, nyq);
    return sameView({ ...shown, x0: sp.lo, x1: sp.hi }, shown);
  };
  const yMatch = (p: YPreset) => sameView({ ...shown, ...liveYRange(p, unit, fit.current) }, shown);
  const xOn = xMatch(presets.x) ? presets.x : X_PRESETS.find(xMatch);
  const yOn = yMatch(presets.y) ? presets.y : Y_PRESETS.find((p) => p !== "fit" && yMatch(p));
  if (!f || freqs.length === 0) return null;
  const draw = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    a.running = false;
    if (a.cleared === targets || a.targets !== targets) return;
    const t = now();
    // Hold keeps its traces: they never go stale, and once no new frame
    // has come for a while (settled) they stay as drawn.
    const settled = hold && a.animator.started && t - a.at > PAUSE_KEEP_MS;
    if (!settled) {
      const step = a.animator.step({ frameKey: targets, frameAtMs: hold ? t : a.at, nowMs: t, tap: "both", peakHold: false, preTarget: targets.music, postTarget: targets.residual, floorDb: ANIM_FLOOR, ceilDb: ANIM_CEIL, staleMs: PAUSE_KEEP_MS });
      if (step.clearFrame) {
        a.animator.reset();
        a.cleared = targets;
        return;
      }
      a.running = step.animating;
    }
    const bottom = g.top + g.h;
    const yOf = (db: number) => Math.max(g.top - 2000, Math.min(bottom + 2000, g.yOf(db)));
    const pts = (bins: Float64Array) => spectrumCurvePoints(bins, f.f_min_hz, f.bins_per_octave, g.xOf, yOf, g.left + g.w, nyq);
    // The music, grey and filled faintly, and the nonlinear residual in the accent.
    const m = pts(a.animator.pre);
    if (m.xs.length >= 2) {
      // One trace, filled to the floor and stroked.
      const curve = new Path2D();
      traceMonotone(curve, m.xs, m.ys);
      const area = new Path2D(curve);
      area.lineTo(m.xs[m.xs.length - 1], bottom);
      area.lineTo(m.xs[0], bottom);
      area.closePath();
      ctx.save();
      ctx.fillStyle = cssVar("--muted");
      ctx.globalAlpha = 0.12;
      ctx.fill(area);
      ctx.globalAlpha = 0.9;
      ctx.strokeStyle = cssVar("--muted");
      ctx.lineWidth = 1.25;
      ctx.stroke(curve);
      ctx.restore();
    }
    const r = pts(a.animator.post);
    if (targets.residual.length && r.xs.length >= 2) {
      ctx.strokeStyle = cssVar("--accent");
      ctx.lineWidth = 1.75;
      ctx.beginPath();
      traceMonotone(ctx, r.xs, r.ys);
      ctx.stroke();
    }
  };
  const decorate = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    if (nyq < g.view.x1) {
      const x = Math.max(g.left, g.xOf(nyq));
      ctx.save();
      ctx.fillStyle = cssVar("--muted");
      ctx.globalAlpha = 0.1;
      ctx.fillRect(x, g.top, g.left + g.w - x, g.h);
      ctx.restore();
    }
  };
  const annotate = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    ctx.save();
    ctx.font = "10.5px " + cssVar("--mono");
    ctx.fillStyle = cssVar("--muted");
    ctx.textAlign = "right";
    ctx.textBaseline = "middle";
    ctx.fillText(unit === "dbr" ? "dBr" : "dBFS", g.left - 6, g.top - 12);
    ctx.restore();
  };
  const nearest = (x: number) => {
    let i = 0;
    for (let j = 1; j < freqs.length; j++) if (Math.abs(Math.log(freqs[j] / x)) < Math.abs(Math.log(freqs[i] / x))) i = j;
    return i;
  };
  const readout = (x: number) => {
    if (cleared) return { x, y: null, text: "Nothing playing" };
    const i = nearest(x);
    const u = unit === "dbr" ? "dBr" : "dBFS";
    const mu = targets.music[i];
    const r = targets.residual[i];
    const text = `${fmtHz(freqs[i])}  music ${fmtDb(mu, 1)} ${u}`;
    if (r === undefined) return { x: freqs[i], y: mu, text };
    const d = r - mu;
    return { x: freqs[i], y: r, text: `${text}  residual ${fmtDb(r, 1)} ${u}  (${Math.abs(d).toFixed(1)} dB ${d > 0 ? "over" : "under"} the music)` };
  };
  const yName = (db: number) => `${fmtDb(db, 0)} ${unit === "dbr" ? "dBr" : "dBFS"}`;
  return (
    <div className="harm-live-spectrum">
      <div className="row harm-graph-head">
        <span className="k harm-graph-title" title="Band power of the stage input (grey) and the quiet-reference residual (blue). The residual removes the stage's small-signal gain and phase response. 0 dBFS is a full-scale sine. dBr puts the music's level at 0.">
          Live spectrum
        </span>
        <div className="spectrum-options">
          <RangeSelect value={xOn ?? null} onChange={pickX} />
          <GraphMenu summary={unit === "dbr" ? "dBr" : "dBFS"}>
            <Seg<SpecUnit>
              label="Spectrum level unit"
              value={unit}
              onChange={setUnit}
              options={[
                ["dbfs", "dBFS", "Levels against full scale"],
                ["dbr", "dBr", "Levels against the music's current level (0 dBr)"],
              ]}
            />
            <SmoothingSelect value={smoothing} onChange={setSmoothing} finest={f.bins_per_octave} />
            <label className="eq-range-select">
              <select aria-label="Level range" value={yOn ?? ""} onChange={e => pickY(e.target.value as YPreset)}>
                {!yOn && <option value="" disabled>Custom</option>}
                {Y_PRESETS.map(p => <option key={p} value={p}>{p === "fit" ? "Fit" : yName(-Number(p))}</option>)}
              </select>
            </label>
          </GraphMenu>
        </div>
        <button
          type="button"
          className="btn small"
          aria-pressed={hold}
          title="Peak hold: keep each bin's loudest level since it was turned on"
          onClick={() => {
            held.current = { music: null, residual: null };
            setHold(!hold);
          }}
        >
          Hold
        </button>
        <div className="spacer" />
        {head}
      </div>
      <ZoomPlot
        ariaLabel="Spectrum of the music playing and the harmonics stage's nonlinear residual"
        className="ups-canvas-wrap harm-live-plot"
        style={height ? { height } : undefined}
        scale="log"
        view={shown}
        home={home}
        limits={LIMITS}
        onView={(v) => setView(sameView(v, home) ? null : v)}
        freqs={freqs}
        mags={targets.residual.length ? targets.residual : targets.music}
        mode="box"
        boxAxis="x"
        drawCurve={draw}
        decorate={decorate}
        annotate={annotate}
        readout={readout}
        animating={() => a.running}
        pad={{ l: 46, r: 14, t: 22, b: 24 }}
      />
      {resize}
      <div className="legend mp-legend">
        <span>
          <i style={{ background: "var(--muted)" }} />
          music (into the stage)
        </span>
        <span>
          <i style={{ background: "var(--accent)" }} />
          nonlinear residual{!residual.length && " unavailable"}
        </span>
        <span className="hint">{hold ? "peak hold" : cleared ? "nothing playing" : ""}</span>
      </div>
    </div>
  );
}

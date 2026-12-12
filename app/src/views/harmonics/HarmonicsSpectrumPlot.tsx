// The Harmonics page's distortion spectrum: an FFT of a sine through the stage
// (engine `harmonics_spectrum`), fundamental at 0 dBr, every harmonic and alias
// where it lands, with optional overlays for each layer.

import { Fragment, useMemo, type ReactNode } from "react";
import type { HarmonicsSpectrum, HarmonicsSpectrumLine, HarmonicsSpectrumPeak } from "../../api/types";
import { RangePresets } from "../../components/RangePresets";
import { Seg } from "../../components/Seg";
import { ValueSlider } from "../../components/ValueSlider";
import { fmtDb, fmtRate, minus } from "../../lib/format";
import { X_PRESETS, Y_PRESETS, type HarmCompare, type HarmFollowSpec, type XPreset, type YPreset } from "../../lib/plot/graphPrefs";
import type { FollowStatus } from "../../lib/harmonics/harmonicsFollow";
import { type HarmUnit, dbToPct, fmtPctNum, fmtPctValue, parsePctLimit, pctAxisPad, pctAxisTicks, pctTick } from "../../lib/harmonics/harmonicsPlot";
import { interpAt, sameView, type ViewRange, type XScale } from "../../lib/plot/plotView";
import { DITHER_TEXT } from "../../lib/summary";
import { MAX_COMPARISON_TRACES, xPresetRange, yPresetRange, type SpectrumState } from "../../lib/harmonics/useHarmonicsSpectrum";
import { usePlotWidth } from "../../lib/plot/usePlotWidth";
import { cssVar } from "../../theme";
import { BAND_COLORS } from "../eq/eqColors";
import { FollowButton, Followed } from "./HarmonicsFollow";
import { fmtHz, fmtLevel } from "./HarmonicsFormat";
import { ZoomPlot, type PlotGeom } from "../plot/ZoomPlot";

export { followNyquist, spectrumHome, useSpectrumState, viewForScale, xPresetRange, yPresetRange, type SpectrumState } from "../../lib/harmonics/useHarmonicsSpectrum";

/** Compared lines' colours (the band palette without its blue, the whole stage's accent). */
const COMPARE_COLOURS = [0, 1, 2, 3, 5, 6, 7, 9].map((i) => BAND_COLORS[i]);

/** A snapped tone to a tenth of a hertz: "996.1 Hz", "10.002 kHz". */
export const fmtHzExact = (f: number) => (f >= 1000 ? `${(f / 1000).toFixed(3).replace(/0+$/, "").replace(/\.$/, "")} kHz` : `${f.toFixed(1)} Hz`);

const peakName = (p: HarmonicsSpectrumPeak) => (p.aliased ? `H${p.order} alias` : `H${p.order}`);

/** The level of order `k` in a line (−200: none). */
const orderDb = (line: HarmonicsSpectrumLine, k: number) => line.peaks.find((p) => p.order === k)?.level_db ?? -200;

/** The words as a caption: "24-bit, TPDF dither" or "16-bit source, 24-bit TPDF dither out". */
const wordText = (w: HarmonicsSpectrum["word"]) =>
  w.source_bits ? `${w.source_bits}-bit source, ${w.bits}-bit ${DITHER_TEXT[w.dither] ?? w.dither} out` : `${w.bits}-bit, ${DITHER_TEXT[w.dither] ?? w.dither}`;

/** The floor's key: "16-bit source, 24-bit dithered output floor". */
const floorText = (w: HarmonicsSpectrum["word"]) => {
  const out = `${w.bits}-bit ${w.dither === "none" ? "undithered" : "dithered"}`;
  return w.source_bits ? `${w.source_bits}-bit source + ${out} output floor` : `${out} floor`;
};

type Line = { line: HarmonicsSpectrumLine; label: string; colour: string };

/** The analyser-style stats of the whole stage's line (and each compared line's THD), beside the plot or under it. */
function StatsInset({ data, lines, unit, beside }: { data: HarmonicsSpectrum; lines: Line[]; unit: HarmUnit; beside: boolean }) {
  const stage = lines[lines.length - 1]?.line;
  if (!stage) return null;
  const row = (label: string, v: string, title?: string) => (
    <div className="harm-stats-cell" title={title}>
      <span className="k">{label}</span>
      <span className="v">{v}</span>
    </div>
  );
  return (
    <div className={"harm-stats " + (beside ? "beside" : "under")} aria-label="Measurements of the whole stage">
      <div className="harm-stats-title">
        {fmtHz(data.freq_hz)} at {fmtDb(data.level_dbfs, 0, false)} dBFS · {fmtRate(data.rate_hz)}
      </div>
      <div className="harm-stats-grid">
        {row("THD", fmtLevel(stage.thd_db, unit), "Every harmonic below Nyquist (any order), relative to the fundamental.")}
        {row(
          "THD+N",
          fmtLevel(stage.thd_n_db, unit),
          `Everything but the fundamental in 20 Hz–20 kHz (harmonics and aliases) plus the words' noise: ${wordText(data.word)} (the test at the volume set now; noise-shaped dither counted flat, an upper bound; the source's TPDF-dithered word when its depth is known).`,
        )}
        {[2, 3, 4, 5, 6, 7, 8, 9].map((k) => (
          <Fragment key={k}>{row(`H${k}`, fmtLevel(orderDb(stage, k), unit))}</Fragment>
        ))}
        {row("Gain", `${fmtDb(stage.gain_db, 2)} dB`, "The fundamental out over in.")}
        {row("Floor", `${fmtDb(stage.floor_db, 0)} dBr/bin`, "The dashed line shows the words' mean noise per FFT bin at this bin width, including the window's noise bandwidth when used.")}
      </div>
      {lines.length > 1 && (
        <div className="harm-stats-lines">
          {lines.map(({ line, label, colour }) => (
            <div key={label}>
              <i className="harm-swatch" style={{ background: colour }} />
              {label}: THD {fmtLevel(line.thd_db, unit)}
            </div>
          ))}
        </div>
      )}
      <div className="harm-stats-word">Word: {wordText(data.word)}</div>
    </div>
  );
}

/** Below this section width the stats go under the plot instead of beside it. */
const STATS_BESIDE_MIN = 980;

/**
 * The distortion spectrum with its controls. `head` goes at the end of its
 * header row; `height` overrides the plot's; `resize` sits under the plot.
 */
export function SpectrumSection({
  s,
  unit,
  height,
  resize,
  head,
  follow,
}: {
  s: SpectrumState;
  unit: HarmUnit;
  height?: number;
  resize?: ReactNode;
  head?: ReactNode;
  /** Following the music: its level, or its level and centre. */
  follow: { mode: HarmFollowSpec; status: FollowStatus; set: (m: HarmFollowSpec) => void };
}) {
  const followLevel = follow.mode !== "off";
  const followTone = follow.mode === "both";
  const { data, error, named, stageLine, view, scale, nyq, zoom } = s;
  const [wrap, w] = usePlotWidth(0, 0);
  const beside = w >= STATS_BESIDE_MIN;
  const lines: Line[] = data
    ? data.lines.map((l, i) => {
        const last = i === data.lines.length - 1;
        const label = data.lines.length === named.length ? named[i].label : last ? "Whole stage" : `Line ${i + 1}`;
        return { line: l, label, colour: last ? "var(--accent)" : COMPARE_COLOURS[i % COMPARE_COLOURS.length] };
      })
    : [];
  const freqs = data?.freqs_hz ?? [];
  // Zoomed in: each bin's frequency, for the lines the engine still held.
  const binFreqs = useMemo(() => {
    const len = zoom?.lines.find((l) => l)?.length ?? 0;
    return zoom ? Array.from({ length: len }, (_, i) => (zoom.first_bin + i) * zoom.bin_hz) : [];
  }, [zoom]);
  const stageBins = zoom?.lines[zoom.lines.length - 1] ?? null;
  const fmtY = (db: number) => (unit === "pct" ? `${fmtPctValue(db)} (${fmtDb(db, 1)} dBr)` : `${fmtDb(db, 1)} dBr`);

  const drawCurves = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    const v = g.view;
    const bottom = g.top + g.h;
    lines.forEach(({ line, colour }, li) => {
      ctx.strokeStyle = colour.startsWith("var(") ? cssVar(colour.slice(4, -1)) : colour;
      ctx.lineWidth = 1;
      ctx.globalAlpha = line === stageLine || lines.length === 1 ? 1 : 0.85;
      ctx.beginPath();
      const clampY = (db: number) => Math.max(g.top - 50, Math.min(bottom + 50, g.yOf(db)));
      // Zoomed in: a plain line through every bin, so a peak shows its true shape.
      const bins = zoom?.lines[li];
      if (bins) {
        let started = false;
        for (let i = 0; i < bins.length; i++) {
          const f = binFreqs[i];
          if (binFreqs[i + 1] !== undefined && binFreqs[i + 1] < v.x0) continue;
          if (binFreqs[i - 1] !== undefined && binFreqs[i - 1] > v.x1) break;
          if (started) ctx.lineTo(g.xOf(f), clampY(bins[i]));
          else ctx.moveTo(g.xOf(f), clampY(bins[i]));
          started = true;
        }
        if (started) ctx.stroke();
        return;
      }
      // As an analyser draws a dense FFT: through each point's highest and
      // lowest bin, so the noise reads as a band and each order as a spike
      // out of it. Each point is entered at the end nearer the pen, so a
      // peak's flanks climb and fall in one stroke instead of doubling back.
      let pen: number | undefined;
      for (let i = 0; i < freqs.length; i++) {
        const f = freqs[i];
        if (freqs[i + 1] !== undefined && freqs[i + 1] < v.x0) continue;
        if (freqs[i - 1] !== undefined && freqs[i - 1] > v.x1) break;
        const x = g.xOf(f);
        const hi = clampY(line.levels_db[i]);
        const loDb = line.levels_lo_db[i];
        const lo = loDb !== undefined && loDb < line.levels_db[i] ? clampY(loDb) : hi;
        const [first, last] = pen !== undefined && Math.abs(lo - pen) < Math.abs(hi - pen) ? [lo, hi] : [hi, lo];
        if (pen === undefined) ctx.moveTo(x, first);
        else ctx.lineTo(x, first);
        if (last !== first) ctx.lineTo(x, last);
        pen = last;
      }
      if (pen !== undefined) ctx.stroke();
    });
    ctx.globalAlpha = 1;
    // Compared lines share the peaks' frequencies: a dot on each line's
    // peaks shows where the levels differ (H2 adding or cancelling).
    if (lines.length > 1)
      for (const { line, colour } of lines) {
        ctx.fillStyle = colour.startsWith("var(") ? cssVar(colour.slice(4, -1)) : colour;
        for (const p of line.peaks) {
          if (p.freq_hz < v.x0 || p.freq_hz > v.x1 || p.level_db < v.y0 || p.level_db > v.y1) continue;
          ctx.beginPath();
          ctx.arc(g.xOf(p.freq_hz), g.yOf(p.level_db), line === stageLine ? 3.5 : 3, 0, Math.PI * 2);
          ctx.fill();
        }
      }
  };

  const decorate = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    // Above Nyquist: no data, shaded.
    if (nyq < g.view.x1) {
      const x = Math.max(g.left, g.xOf(nyq));
      ctx.save();
      ctx.fillStyle = cssVar("--muted");
      ctx.globalAlpha = 0.1;
      ctx.fillRect(x, g.top, g.left + g.w - x, g.h);
      ctx.globalAlpha = 0.6;
      ctx.strokeStyle = cssVar("--muted");
      ctx.beginPath();
      ctx.moveTo(Math.round(x) + 0.5, g.top);
      ctx.lineTo(Math.round(x) + 0.5, g.top + g.h);
      ctx.stroke();
      ctx.restore();
    }
    if (!stageLine) return;
    const y = Math.round(g.yOf(stageLine.floor_db)) + 0.5;
    ctx.save();
    ctx.strokeStyle = cssVar("--muted");
    ctx.setLineDash([5, 4]);
    ctx.beginPath();
    ctx.moveTo(g.left, y);
    ctx.lineTo(g.left + g.w, y);
    ctx.stroke();
    ctx.restore();
  };

  const annotate = (ctx: CanvasRenderingContext2D, g: PlotGeom) => {
    ctx.save();
    ctx.font = "10.5px " + cssVar("--mono");
    ctx.fillStyle = cssVar("--muted");
    ctx.textAlign = "right";
    ctx.textBaseline = "middle";
    ctx.fillText(unit === "pct" ? "%" : "dBr", g.left - 6, g.top - 12);
    const nx = g.xOf(nyq);
    if (nyq < g.view.x1 && g.left + g.w - nx >= 90) {
      ctx.textAlign = "center";
      ctx.fillText("above Nyquist", (Math.max(g.left, nx) + g.left + g.w) / 2, g.top + 12);
      ctx.textAlign = "right";
    }
    if (!stageLine || !data) {
      ctx.restore();
      return;
    }
    const v = g.view;
    ctx.font = "600 10.5px " + cssVar("--mono");
    ctx.textAlign = "center";
    ctx.textBaseline = "bottom";
    // Peak labels, loudest first, skipping ones that would overlap.
    const placed: number[] = [];
    const peaks = [...stageLine.peaks].filter((p) => p.freq_hz >= v.x0 && p.freq_hz <= v.x1 && p.level_db >= v.y0 && p.level_db <= v.y1).sort((a, b) => b.level_db - a.level_db);
    const fx = g.xOf(data.freq_hz);
    if (fx >= g.left && fx <= g.left + g.w) placed.push(fx);
    for (const p of peaks) {
      if (placed.length >= 24) break;
      const x = g.xOf(p.freq_hz);
      if (placed.some((q) => Math.abs(q - x) < 18)) continue;
      placed.push(x);
      const y = Math.max(g.top + 12, g.yOf(p.level_db) - 3);
      ctx.fillStyle = cssVar(p.aliased ? "--warn" : "--fg");
      ctx.fillText(p.aliased ? `↶${p.order}` : `H${p.order}`, x, y);
    }
    ctx.restore();
  };

  const readout = (x: number, g: PlotGeom) => {
    // The nearest labelled peak (or the fundamental) within 8 px, else the curve.
    let best: { f: number; db: number; text: string; px: number } | null = null;
    for (const { line, label } of [...lines].reverse()) {
      const who = lines.length > 1 ? `${label}: ` : "";
      const cands = [{ order: 1, freq_hz: data?.freq_hz ?? 0, level_db: 0, aliased: false }, ...line.peaks];
      for (const p of cands) {
        const px = Math.abs(g.xOf(p.freq_hz) - g.xOf(x));
        if (px <= 8 && (!best || px < best.px - 0.5)) {
          const name = p.order === 1 ? "Fundamental" : peakName(p);
          const lvl = p.order === 1 ? "0 dBr" : fmtY(p.level_db);
          best = { f: p.freq_hz, db: p.level_db, px, text: `${who}${name}  ${fmtHz(p.freq_hz)}  ${lvl}` };
        }
      }
    }
    if (best) return { x: best.f, y: best.db, text: best.text };
    const db = stageBins ? interpAt(binFreqs, stageBins, x) : stageLine ? interpAt(freqs, stageLine.levels_db, x) : null;
    return { x, y: db !== null && db <= -249 ? null : db, text: `${fmtHz(x)}  ${db === null ? "-" : db <= -249 ? "nothing" : fmtY(db)}` };
  };

  const yPreset = (p: YPreset): ViewRange => ({ ...view, ...yPresetRange(p, s.floor) });
  const xPreset = (p: XPreset): ViewRange => ({ ...view, ...xPresetRange(p, scale, nyq) });
  const yOn = Y_PRESETS.find((p) => sameView(yPreset(p), view));
  const xOn = X_PRESETS.find((p) => sameView(xPreset(p), view));
  const pct = unit === "pct";
  const yName = (db: number) => (pct ? `${pctTick(db)} %` : `${minus(String(db))} dBr`);
  const aliased = lines.some((l) => l.line.peaks.some((p) => p.aliased));
  const yLabel = (db: number) => (pct ? `${pctTick(db)} %` : minus(String(db)));
  const fitY = yPresetRange("fit", s.floor).y0;
  const padL = pct ? pctAxisPad(view.y0, 52) : 52;
  // The tone the analyser plays (snapped to its grid), when the data is for this slider position.
  const plays = data && !followTone && !s.updating && !error && Math.abs(data.freq_hz - s.freq) >= 0.05 && Math.abs(data.freq_hz - s.freq) <= data.bin_hz ? data.freq_hz : null;
  // Followed sliders show what is plotted, not the request still on its way.
  const toneShown = followTone && data ? data.freq_hz : s.freq;
  const levelShown = followLevel && data ? data.level_dbfs : s.level;

  return (
    <div className="harm-spectrum" ref={wrap}>
      <div className="row harm-graph-head">
        <span className="k harm-graph-title" title="An FFT of a sine through the stage at the output rate, as a distortion analyser shows it: the fundamental at 0 dBr, every harmonic where it lands, and what folds back above Nyquist (aliases, marked ↶ with their order).">
          Distortion spectrum
        </span>
        <button type="button" className="btn small" aria-pressed={s.stats} onClick={() => s.setStats(!s.stats)} title="Show the measurements (THD, THD+N, H2–H9, gain, the output word) beside the plot, or under it when the plot is narrow">
          Stats
        </button>
        <span className="hint" title="FFT bin spacing shared by all traces">{data ? `${data.bin_hz.toFixed(2)} Hz/bin` : ""}</span>
        <div className="spacer" />
        {head}
      </div>
      <div className="harm-spectrum-controls">
        <div className="row">
          <label className="k" htmlFor="harm-spec-freq" title="The test tone's frequency (snapped to the analyser's grid).">
            Tone
          </label>
          <Followed on={followTone}>
            <ValueSlider
              id="harm-spec-freq"
              label="Tone frequency"
              value={toneShown}
              min={20}
              max={s.maxFreq}
              step={1}
              log
              format={(f) => fmtHz(f)}
              onChange={(f) => {
                if (followTone) follow.set("level");
                s.setFreq(Math.round(f));
              }}
            />
          </Followed>
          {followLevel && (
            <label className="check" title="The tone follows the music's spectral centre too (music is not a sine there: it is the nearest sine to what is playing).">
              <input type="checkbox" checked={followTone} onChange={(e) => follow.set(e.target.checked ? "both" : "level")} />
              <span>Follow its centre</span>
            </label>
          )}
          {/* Always laid out, so the rows after it hold still while it hides during an update. */}
          <span
            className="hint mono harm-plays"
            style={plays === null ? { visibility: "hidden" } : undefined}
            aria-hidden={plays === null || undefined}
            title={plays === null ? undefined : `The analyser plays the nearest frequency that fits a whole number of cycles in its FFT window (a ${data?.bin_hz.toFixed(2)} Hz grid), so every harmonic lands on one bin.`}
          >
            {plays !== null && `plays ${fmtHzExact(plays)}`}
          </span>
        </div>
        <div className="row">
          <label className="k" htmlFor="harm-spec-level" title="The test tone's peak level.">
            Level
          </label>
          <Followed on={followLevel}>
            <ValueSlider
              id="harm-spec-level"
              label="Tone level"
              value={levelShown}
              min={-60}
              max={0}
              step={1}
              format={(l) => `${fmtDb(l, 0, false)} dBFS`}
              onChange={(l) => {
                if (followLevel) follow.set("off");
                s.setLevel(l);
              }}
            />
          </Followed>
          <FollowButton on={followLevel} status={follow.status} what="its level (and, if you tick it, its spectral centre as the tone)" onClick={() => follow.set(followLevel ? "off" : "level")} />
        </div>
        {s.activeCount > 1 && <div className="row">
          <span className="k">Show</span>
          <Seg<HarmCompare>
            label="Lines"
            value={s.effCompare}
            onChange={s.setCompare}
            options={[
              ["stage", "Stage", "The whole stage: what plays"],
              ["alone", "+ each device", s.activeCount < 2 ? "Needs two active devices" : "Each active input device alone, fed the clean tone, under the whole stage"],
              ["after", "+ after each", s.activeCount < 2 ? "Needs two active devices" : "The chain after each device, in order"],
            ]}
          />
        </div>}
        {s.tracePages > 1 && (
          <label className="row">
            <span className="k">Compared devices</span>
            <select className="plain" value={s.shownPage} onChange={(e) => s.setTracePage(Number(e.target.value))}>
              {Array.from({ length: s.tracePages }, (_, i) => (
                <option key={i} value={i}>{i * MAX_COMPARISON_TRACES + 1}–{Math.min((i + 1) * MAX_COMPARISON_TRACES, s.comparisonCount)}</option>
              ))}
            </select>
          </label>
        )}
        <div className="row">
          <span className="k">Range</span>
          <RangePresets
            y={yOn ?? null}
            onY={(p) => s.setView(yPreset(p))}
            yLabel={(p) => (p === "fit" ? "Fit" : yLabel(-Number(p)))}
            yTitle={(p) => (p === "fit" ? `${yName(5)} down to just below the output word's floor (${yName(fitY)})` : `${yName(5)} down to ${yName(-Number(p))}`)}
            x={xOn ?? null}
            onX={(p) => s.setView(xPreset(p))}
            xTitle={{ nyquist: "Up to half the output rate: harmonics above 20 kHz, and where aliases come from" }}
          >
            <Seg<XScale>
              label="Frequency axis"
              value={scale}
              onChange={s.setScale}
              options={[
                ["log", "Log", "Logarithmic frequency axis"],
                ["lin", "Linear", "Linear frequency axis"],
              ]}
            />
          </RangePresets>
        </div>
      </div>
      {error && <div className="notice warn">Spectrum unavailable: {error}</div>}
      {!data && <><div style={{ height }} />{resize}</>}
      {data && (
        <>
          <div className={"harm-spectrum-body" + (s.stats && beside ? " beside" : "")}>
          <div className="harm-spectrum-main">
          <ZoomPlot
            ariaLabel={`Distortion spectrum of a ${fmtHz(data.freq_hz)} sine at ${fmtDb(data.level_dbfs, 0, false)} dBFS`}
            className="ups-canvas-wrap harm-spectrum-plot"
            style={height ? { height } : undefined}
            scale={scale}
            view={view}
            home={s.home}
            limits={s.limits}
            onView={s.setView}
            freqs={stageBins ? binFreqs : freqs}
            mags={stageBins ?? stageLine?.levels_db ?? []}
            mode="box"
            boxAxis="x"
            drawCurve={drawCurves}
            decorate={decorate}
            annotate={annotate}
            readout={readout}
            yTicks={pct ? pctAxisTicks : undefined}
            yTick={pct ? (v) => pctTick(v) : (v, step) => minus(v.toFixed(step < 1 ? 1 : 0))}
            yLimitText={pct ? (v) => `${fmtPctNum(dbToPct(v))} %` : undefined}
            parseY={pct ? parsePctLimit : undefined}
            pad={{ l: padL, r: 14, t: 24, b: 26 }}
          />
          {resize}
          </div>
          {s.stats && <StatsInset data={data} lines={lines} unit={unit} beside={beside} />}
          </div>
          <div className="legend mp-legend">
            {lines.length > 1 &&
              lines.map(({ line, label, colour }) => (
                <span key={label} title={line.windowed ? "Blackman-Harris window" : "Unwindowed"}>
                  <i style={{ background: colour }} />
                  {label}
                </span>
              ))}
            <span title="Mean noise per FFT bin for the stage, including the window's noise bandwidth when used. The source word contributes below its own Nyquist when its bit depth is known.">
              <i className="dash harm-key-floor" />
              {floorText(data.word)}{stageLine ? `, ${fmtDb(stageLine.floor_db, 0)} dBr/bin` : ""}
            </span>
            {aliased && (
              <span title="A harmonic above half the output rate folds back to another frequency: aliasing, not a harmonic of the tone.">
                <span className="harm-key-alias">↶k</span>
                order k folded back from above Nyquist
              </span>
            )}
            <span
              title={
                stageLine?.windowed
                  ? "The stage plot uses a 7-term Blackman-Harris window to reduce leakage from signals that can extend beyond the coherent bins. Each peak spans several bins. The noise is a four-frame average."
                  : "The stage plot shows each coherent harmonic in one bin. The noise is a four-frame average."
              }
            >
              {stageLine?.windowed ? "Blackman-Harris window, 4 averages" : "unwindowed, 4 averages"}
            </span>
          </div>
          <p className="harm-plot-help">drag to zoom, shift-drag for both axes, ctrl-drag to pan · over an axis the wheel zooms it and a drag pans it, click its end to type a limit · double-click to reset</p>
        </>
      )}
    </div>
  );
}

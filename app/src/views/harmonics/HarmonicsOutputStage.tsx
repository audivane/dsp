// The Harmonics page's output stage: the amp's output network into its load
// (editor card after the layers), its readout plots, and an explainer.

import { useId, useRef, useState } from "react";
import type { HarmonicsReadoutPoint, LoadRef, OutputStage, OutputStageReadout } from "../../api/types";
import { ValueSlider } from "../../components/ValueSlider";
import { fmtDb, fmtFreq, fmtRate } from "../../lib/format";
import {
  IMPEDANCE_MAX_NAME,
  LOAD_PRESETS,
  NEW_HIGH,
  NEW_LOW_HZ,
  OUTPUT_FEEDBACK_DB,
  OUTPUT_HIGH_HZ,
  OUTPUT_LOW_HZ,
  OUTPUT_NOMINAL_OHM,
  OUTPUT_Q,
  OUTPUT_STAGE_PRESETS,
  clampQ,
  loadGroups,
  loadName,
  loadPreset,
  maxQ,
  outputStagePreset,
  stageFromPreset,
  validateOutputStage,
} from "../../lib/harmonics/outputStage";
import { errorText, store } from "../../store/store";
import { Chart, type Axis } from "./HarmonicsExplain";
import { HarmonicsNumber } from "./HarmonicsNumber";

const fmtHz = (f: number) => (f >= 1000 ? `${fmtFreq(f).slice(0, -1)} kHz` : `${fmtFreq(f)} Hz`);
export const fmtOhm = (r: number) => `${r < 1 ? r.toFixed(2) : String(Number(r.toFixed(r < 10 ? 2 : r < 100 ? 1 : 0)))} Ω`;
export const fmtCircuitResistor = (ohms: number) => ohms >= 1000 ? `${Number((ohms / 1000).toFixed(2))} kΩ` : fmtOhm(ohms);
/** The slider's floor for the output impedance (a log slider: 0 is not on it). */
const SOURCE_MIN = 0.01;

type SetStage = (fn: (s: OutputStage) => OutputStage, mode?: "drag" | "commit") => void;

/** Refuses a change that leaves the network invalid, and keeps Q within what the network allows. */
export function guardedNetworkSet(set: SetStage): SetStage {
  return (fn, mode) => set((s) => {
    const next = clampQ(fn(s));
    return validateOutputStage(next) ? s : next;
  }, mode);
}

/** The output network's controls (an approximation's part). */
export function OutputNetworkFields({ os, disabled, set, end }: { os: OutputStage; disabled: boolean; set: SetStage; end: () => void }) {
  return <OutputStageEditor os={os} disabled={disabled} set={guardedNetworkSet(set)} end={end} />;
}

function OutputStageEditor({ os, disabled, set, end }: { os: OutputStage; disabled: boolean; set: (fn: (s: OutputStage) => OutputStage, mode?: "drag" | "commit") => void; end: () => void }) {
  const preset = outputStagePreset(os.preset);
  const id = useId();
  // Switched off, the corner and the resonance keep their last values (shown greyed) for turning back on.
  const lastLow = useRef(os.low_hz ?? NEW_LOW_HZ);
  const lastHigh = useRef<{ hz: number; q: number }>(os.high ?? { ...NEW_HIGH });
  if (os.low_hz !== undefined) lastLow.current = os.low_hz;
  if (os.high) lastHigh.current = os.high;
  const lastFeedback = useRef(os.feedback ?? { db: 14, open_loop_low_hz: os.low_hz ?? NEW_LOW_HZ });
  if (os.feedback) lastFeedback.current = os.feedback;
  const top = maxQ(os);
  const qMax = Math.floor(top * 1000) / 1000;
  const df = os.source_ohm > 0 ? os.nominal_ohm / os.source_ohm : null;
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={`${id}-network`}>
          Network preset
        </label>
        <select
          id={`${id}-network`}
          className="plain"
          title={preset?.description}
          value={preset ? preset.id : ""}
          disabled={disabled}
          onChange={(e) => {
            const p = outputStagePreset(e.target.value);
            if (p) set(() => stageFromPreset(p));
            else set(({ preset: _preset, ...s }) => s);
          }}
        >
          <option value="">Custom</option>
          {OUTPUT_STAGE_PRESETS.map((p) => (
            <option key={p.id} value={p.id} title={p.description}>
              {p.name}
            </option>
          ))}
        </select>
      </div>
      <div className="row">
        <label className="k" htmlFor="harm-out-nominal" title="The resistive load the corners below are quoted into: the amp's tap (8 Ω, 4 Ω) or a headphone amp's rated load.">
          Nominal load
        </label>
        <ValueSlider id="harm-out-nominal" label="Nominal load" value={os.nominal_ohm} min={OUTPUT_NOMINAL_OHM.min} max={OUTPUT_NOMINAL_OHM.max} step={0.1} log disabled={disabled} format={(x) => fmtOhm(x)} onChange={(x, mode) => set((s) => ({ ...s, nominal_ohm: x }), mode)} onEnd={end} />
      </div>
      {df !== null && <p className="hint">Damping factor about {df < 10 ? df.toFixed(1) : Math.round(df)}</p>}
      <div className="row">
        <label className="k" htmlFor="harm-out-low" title="The output transformer's bass corner (−3 dB into the nominal load), set by its primary inductance. Off: no transformer (an OTL or solid-state amp).">
          Transformer bass
        </label>
        <label className="check" title="A transformer in the output (off: none)">
          <input
            type="checkbox"
            checked={os.low_hz !== undefined}
            disabled={disabled}
            onChange={(e) =>
              set((s) => {
                if (e.target.checked) return { ...s, source_ohm: Math.max(SOURCE_MIN, s.source_ohm), low_hz: lastLow.current };
                const { low_hz: _low, feedback: _feedback, ...next } = s;
                return next;
              })
            }
          />
          <span className="sr-only">Transformer</span>
        </label>
        <ValueSlider
          id="harm-out-low"
          label="Transformer bass corner"
          value={os.low_hz ?? lastLow.current}
          min={OUTPUT_LOW_HZ.min}
          max={OUTPUT_LOW_HZ.max}
          step={0.5}
          log
          disabled={disabled || os.low_hz === undefined}
          format={(x) => (os.low_hz === undefined ? "none" : fmtHz(x))}
          onChange={(x, mode) => set((s) => ({ ...s, low_hz: x }), mode)}
          onEnd={end}
        />
      </div>
      {os.low_hz !== undefined && (
        <div className="row">
          <label className="k" htmlFor="harm-out-feedback" title="Global negative feedback around the transformer: the output impedance above is the closed-loop one, the transformer's winding is not changed by it, so its core sees a lower source impedance and distorts less. Off: none (the output impedance is the open-loop one).">
            Global feedback
          </label>
          <label className="check" title="Global feedback around the transformer (off: none)">
            <input
              type="checkbox"
              checked={!!os.feedback}
              disabled={disabled}
              onChange={(e) =>
                set((s) => {
                  if (e.target.checked) return { ...s, feedback: { ...lastFeedback.current } };
                  const next = { ...s };
                  delete next.feedback;
                  return next;
                })
              }
            />
            <span className="sr-only">Feedback</span>
          </label>
          <ValueSlider
            id="harm-out-feedback"
            label="Global feedback"
            value={(os.feedback ?? lastFeedback.current).db}
            min={OUTPUT_FEEDBACK_DB.min}
            max={OUTPUT_FEEDBACK_DB.max}
            step={0.5}
            disabled={disabled || !os.feedback}
            format={(x) => (os.feedback ? `${fmtDb(x, 1, false)} dB` : "none")}
            onChange={(x, mode) => set((s) => ({ ...s, feedback: { ...(s.feedback ?? lastFeedback.current), db: x } }), mode)}
            onEnd={end}
          />
        </div>
      )}
      {os.low_hz !== undefined && os.feedback && (
        <div className="row">
          <label className="k" htmlFor="harm-out-open-low" title="The transformer's bass corner against the open-loop source impedance: its primary inductance. The closed-loop corner above comes from the loop's coupling.">
            Open-loop bass
          </label>
          <ValueSlider
            id="harm-out-open-low"
            label="Open-loop bass corner"
            value={os.feedback.open_loop_low_hz}
            min={OUTPUT_LOW_HZ.min}
            max={OUTPUT_LOW_HZ.max}
            step={0.5}
            log
            disabled={disabled}
            format={fmtHz}
            onChange={(x, mode) => set((s) => ({ ...s, feedback: { ...(s.feedback ?? lastFeedback.current), open_loop_low_hz: x } }), mode)}
            onEnd={end}
          />
        </div>
      )}
      <div className="row">
        <label className="k" htmlFor="harm-out-high" title="The treble resonance of the transformer's leakage inductance and winding capacitance, or a class D amp's output filter, into the nominal load. Into a speaker whose impedance rises in the treble it peaks more. Off: none.">
          Treble resonance
        </label>
        <label className="check" title="A treble resonance (off: none)">
          <input
            type="checkbox"
            checked={!!os.high}
            disabled={disabled}
            onChange={(e) =>
              set((s) => {
                if (e.target.checked) return { ...s, high: { ...lastHigh.current } };
                const next = { ...s };
                delete next.high;
                return next;
              })
            }
          />
          <span className="sr-only">Treble resonance</span>
        </label>
        <ValueSlider
          id="harm-out-high"
          label="Treble resonance frequency"
          value={os.high?.hz ?? lastHigh.current.hz}
          min={OUTPUT_HIGH_HZ.min}
          max={OUTPUT_HIGH_HZ.max}
          step={100}
          log
          disabled={disabled || !os.high}
          format={(x) => (os.high ? fmtHz(x) : "none")}
          onChange={(x, mode) => set((s) => ({ ...s, high: { q: s.high?.q ?? lastHigh.current.q, hz: x } }), mode)}
          onEnd={end}
        />
      </div>
      <div className="row">
        <label className="k" htmlFor="harm-out-q" title={`The resonance's Q into the nominal load (0.7 is flat, higher peaks). With ${fmtOhm(os.source_ohm)} of output impedance into ${fmtOhm(os.nominal_ohm)} the network reaches at most ${top.toFixed(2)}: sqrt((output + load) / (4 × output)).`}>
          Resonance Q
        </label>
        <ValueSlider
          id="harm-out-q"
          label="Resonance Q"
          value={Math.min(os.high?.q ?? lastHigh.current.q, qMax)}
          min={OUTPUT_Q.min}
          max={qMax}
          step={0.01}
          disabled={disabled || !os.high}
          format={(x) => (os.high ? x.toFixed(2) : "none")}
          onChange={(x, mode) => set((s) => ({ ...s, high: { hz: s.high?.hz ?? lastHigh.current.hz, q: x } }), mode)}
          onEnd={end}
        />
        <span className="hint">at most {qMax.toFixed(2)} here</span>
      </div>
    </>
  );
}

/** Import an impedance curve (ZMA, CSV or text) as the load. */
export function useImportCurve(setLoad: (load: LoadRef) => void) {
  const [busy, setBusy] = useState(false);
  const importCurve = async () => {
    const st = store();
    setBusy(true);
    try {
      const r = await st.importImpedance();
      if (!r) return;
      setLoad({ kind: "curve", ...r.curve });
      const notes = [`${r.curve.points.length} points`];
      if (r.thinned) notes.push(`thinned from ${r.raw_points}`);
      if (r.clamped_phase_points > 0) notes.push(`${r.clamped_phase_points} ${r.clamped_phase_points === 1 ? "phase was" : "phases were"} past ±90° and clamped`);
      st.toast(`Imported ${r.curve.name}: ${notes.join(", ")}.`);
    } catch (e) {
      st.toast(`Couldn't import the curve: ${errorText(e)}`, "error");
    } finally {
      setBusy(false);
    }
  };
  return { busy, importCurve };
}

export function LoadPicker({ load, disabled, setLoad, label = "Load" }: { load: LoadRef; disabled: boolean; setLoad: (load: LoadRef) => void; label?: string }) {
  const id = useId();
  const groups = loadGroups();
  const { busy, importCurve } = useImportCurve(setLoad);
  const current = load.kind === "archetype" ? load.id : load.kind === "resistor" ? "__resistor" : "__curve";
  const archetype = load.kind === "archetype" ? loadPreset(load.id) : undefined;
  return (
    <>
      <div className="row">
        <label className="k" htmlFor={id} title="What the amp drives: its impedance against frequency. A speaker's rises at its bass resonance and in the treble; the output impedance turns those rises into response changes.">
          {label}
        </label>
        <select
          id={id}
          className="plain"
          title={archetype?.description}
          value={current}
          disabled={disabled || busy}
          onChange={(e) => {
            const v = e.target.value;
            if (v === "__resistor") setLoad({ kind: "resistor", ohm: 8 });
            else if (v !== "__curve") setLoad({ kind: "archetype", id: v });
          }}
        >
          <option value="__resistor" title="A plain resistor: the same impedance at every frequency.">{load.kind === "resistor" ? loadName(load) : "Flat (resistor)"}</option>
          {groups.map((g) => (
            <optgroup key={g.label} label={g.label}>
              {g.loads.map((l) => {
                const impedance = fmtOhm(l.nominal_ohm);
                return (
                  <option key={l.id} value={l.id} title={l.description}>
                    {l.name.endsWith(impedance) ? l.name : `${l.name} (${impedance})`}
                  </option>
                );
              })}
            </optgroup>
          ))}
          {load.kind === "archetype" && !archetype && <option value={load.id}>{load.id}</option>}
          {load.kind === "curve" && <option value="__curve">Imported: {load.name || "curve"}</option>}
        </select>
        <button type="button" className="btn small" disabled={disabled || busy}
          title="Choose an impedance export in ZMA, CSV or plain text"
          onClick={() => void importCurve()}>
          {busy ? "Importing…" : "Import curve…"}
        </button>
      </div>
      {load.kind === "resistor" && <HarmonicsNumber label="Resistance (Ω)" value={load.ohm} min={0.1} max={100_000}
        disabled={disabled} onCommit={(ohm) => setLoad({ kind: "resistor", ohm })} />}
      {load.kind === "curve" && (
        <div className="row">
          <label className="k" htmlFor={`${id}-curve-name`} title="The imported curve's name (kept with the config).">
            Curve name
          </label>
          <CurveName id={`${id}-curve-name`} key={load.name} value={load.name} disabled={disabled} onCommit={(name) => setLoad({ ...load, name })} />
          <span className="hint">
            {load.points.length} points, {fmtHz(load.points[0].hz)} to {fmtHz(load.points[load.points.length - 1].hz)}
            {load.points[0].deg === undefined ? ", phase derived" : ""}
          </span>
        </div>
      )}
      {LOAD_PRESETS.length === 0 && <p className="stage-note">This app lists no built-in loads.</p>}
    </>
  );
}

function CurveName({ id, value, disabled, onCommit }: { id: string; value: string; disabled: boolean; onCommit: (v: string) => void }) {
  const [text, setText] = useState(value);
  const commit = () => {
    const v = text.trim().slice(0, IMPEDANCE_MAX_NAME) || "Imported curve";
    if (v !== value) onCommit(v);
    else setText(value);
  };
  return (
    <label className="field harm-curve-name">
      <input
      id={id}
        value={text}
        maxLength={IMPEDANCE_MAX_NAME}
        disabled={disabled}
        autoComplete="off"
        spellCheck={false}
        style={{ textAlign: "left", fontFamily: "inherit" }}
        onChange={(e) => setText(e.target.value)}
        onBlur={commit}
        onKeyDown={(e) => {
          if (e.key === "Enter") (e.target as HTMLInputElement).blur();
          if (e.key === "Escape") setText(value);
        }}
      />
    </label>
  );
}

/** The explainer under the output stage's editor, collapsed by default. */
export function OutputStageExplain() {
  return (
    <details className="harm-explain">
      <summary>What the output stage does</summary>
      <p className="stage-note">A tube amp's output impedance (a few ohms) and the speaker's impedance form a divider, so the response follows the impedance curve: a little more bass at the woofer's resonance, a shifted top end. The output transformer adds a bass corner and a treble resonance. A solid-state amp barely changes anything.</p>
      <p className="stage-note">The built-in loads are typical curves. Import your own speaker's impedance curve (REW, ZMA or CSV) to make it exact.</p>
    </details>
  );
}

// ---------------------------------------------------------------- readouts

const F_TICKS = [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000];
const freqAxis: Axis = { min: 20, max: 20000, ticks: F_TICKS, log: true, fmt: (v) => (v >= 1000 ? `${v / 1000}k` : String(v)) };

/** Fundamental gain through the loaded circuit at the selected sweep level. */
export function StageGainResponse({ load, points, level, height }: { load?: string; points: HarmonicsReadoutPoint[]; level: number; height: number }) {
  const tones = points.filter((p) => p.input_dbfs === level);
  if (tones.length < 2) return null;
  const freqs = tones.map((p) => p.freq_hz);
  const gain = tones.map((p) => p.gain_db);
  const dbfs = `${fmtDb(level, 0, false)} dBFS`;
  const range = responseRange([gain], freqs);
  return <Chart
    label={`Gain${load ? ` into ${load}` : ""} at ${dbfs}`}
    x={freqAxis}
    y={{ ...range, fmt: (v) => `${v} dB` }}
    height={height}
    series={[{ xs: freqs, ys: gain, colour: "var(--accent)" }]}
  />;
}

/** The response plot's dB range: ±6 dB, wider in steps of 3 when the curves need it. */
export function responseRange(curves: readonly (readonly number[])[], freqs: readonly number[]): { min: number; max: number; ticks: number[] } {
  let m = 0;
  for (const c of curves) c.forEach((v, i) => freqs[i] >= 20 && freqs[i] <= 20000 && Number.isFinite(v) && (m = Math.max(m, Math.abs(v))));
  const span = Math.max(6, Math.ceil((m + 0.5) / 3) * 3);
  const step = span <= 6 ? 2 : span <= 12 ? 3 : 6;
  const ticks: number[] = [];
  for (let v = -Math.floor(span / step) * step; v <= span + 1e-9; v += step) ticks.push(v);
  return { min: -span, max: span, ticks };
}

/** The impedance plot's axis: log ohms, covering both curves, decade ticks with 2 and 5. */
export function ohmAxis(curves: readonly (readonly number[])[], freqs: readonly number[]): Axis {
  let lo = Infinity;
  let hi = -Infinity;
  for (const c of curves)
    c.forEach((v, i) => {
      if (freqs[i] < 20 || freqs[i] > 20000 || !(v > 0)) return;
      lo = Math.min(lo, v);
      hi = Math.max(hi, v);
    });
  if (!Number.isFinite(lo)) {
    lo = 1;
    hi = 100;
  }
  const min = Math.floor(Math.log10(lo) - 0.05);
  const max = Math.max(min + 1, Math.ceil(Math.log10(hi) + 0.05));
  const ticks: number[] = [];
  for (let d = min; d <= max; d++)
    for (const k of max - min <= 2 ? [1, 2, 5] : [1]) {
      const v = d + Math.log10(k);
      if (v <= max + 1e-9) ticks.push(v);
    }
  const fmt = (v: number) => {
    const r = Math.pow(10, v);
    return r >= 1000 ? `${Math.round(r / 1000)}k` : r >= 1 ? String(Math.round(r)) : String(Number(r.toPrecision(1)));
  };
  return { min, max, ticks, fmt };
}

/** Plot the selected load's own impedance data. */
export function LoadImpedancePlot({ points }: { points: readonly { hz: number; ohm: number }[] }) {
  const freqs = points.map((point) => point.hz);
  const ohms = points.map((point) => point.ohm);
  return (
    <div>
      <div className="k">Load impedance</div>
      <Chart label="Load impedance against frequency" height={190} x={freqAxis}
        y={ohmAxis([ohms], freqs)}
        series={[{ xs: freqs, ys: ohms.map((ohm) => Math.log10(ohm)), colour: "var(--accent)" }]} />
    </div>
  );
}

/** The output stage's readout: the response change, the load against the output impedance, and a summary line. */
export function OutputStageReadouts({ r, rate }: { r: OutputStageReadout; rate: number }) {
  const f = r.freqs_hz;
  const range = responseRange([r.response_db, r.target_db], f);
  const ohm = ohmAxis([r.load_ohm, r.source_ohm], f);
  const lg = (v: readonly number[]) => v.map((x) => Math.log10(Math.max(1e-6, x)));
  const parts: string[] = [];
  if (r.damping_factor !== undefined && r.damping_factor !== null) parts.push(`damping factor ${r.damping_factor < 10 ? r.damping_factor.toFixed(1) : Math.round(r.damping_factor)}`);
  parts.push(`level ${fmtDb(r.reference_db, 1)} dB at midband, not applied`);
  return (
    <div className="harm-plot-section">
      <div className="harm-plots">
        <div>
          <span className="k">Response change</span>
          <Chart
            label="The output stage's response change into its load"
            height={190}
            x={freqAxis}
            y={{ min: range.min, max: range.max, ticks: range.ticks, fmt: (v) => (v === 0 ? "0 dB" : String(v)) }}
            series={[
              { xs: f, ys: r.target_db, colour: "var(--muted)", width: 3, label: "circuit" },
              { xs: f, ys: r.response_db, colour: "var(--accent)", label: `at ${fmtRate(rate)}` },
            ]}
          />
        </div>
        <div>
          <span className="k">Load and output impedance</span>
          <Chart
            label="The load's impedance and the amp's output impedance against frequency"
            height={190}
            x={freqAxis}
            y={ohm}
            series={[
              { xs: f, ys: lg(r.load_ohm), colour: "var(--accent)", label: "load" },
              { xs: f, ys: lg(r.source_ohm), colour: "var(--warn)", label: "output impedance" },
            ]}
          />
        </div>
      </div>
      <p className="stage-note" title={`The realised filter has ${r.poles} poles. Its fit to the circuit over 20 Hz to 20 kHz: within ${fmtDb(r.fit_error_db, 2, false)} dB and ${r.fit_error_deg.toFixed(1)}°${r.phase_reference === "minimum_phase" ? " (phase against the minimum-phase version of the circuit's response: the circuit's own phase near the top of the band needs a large ultrasonic peak)" : ""}. Worst-case gain on any signal: ${fmtDb(r.peak_gain_db, 1)} dB.`}>
        {parts.join(" · ")}.
        {r.fit_error_db > 0.1 && ` Within ${fmtDb(r.fit_error_db, 1, false)} dB of the circuit near 20 kHz at this rate.`}
      </p>
    </div>
  );
}

import "./customCircuit.css";
// Custom circuits in the analysis panel: each one's signed harmonics at the
// readout tones, its output ceiling and its solver counts, measured by the
// engine at the device's output jack. Stock internal meters do not apply.

import { Hint } from "../../../components/Hint";
import type { CustomCircuitReadout } from "../../../api/generated";
import { fmtDb } from "../../../lib/format";
import type { HarmUnit } from "../../../lib/harmonics/harmonicsPlot";
import { formatSi } from "../../../lib/format";
import { StatCard } from "../HarmonicsLiveStats";
import { fmtHz, fmtLevel } from "../HarmonicsFormat";

/** A signed harmonic: its level, marked "−" when inverted against the fundamental. */
function signedLevel(value: number, unit: HarmUnit): string {
  if (!value) return "none";
  const level = fmtLevel(20 * Math.log10(Math.abs(value)), unit);
  return value < 0 ? `${level} (−)` : level;
}

/** The loudest of H6 to H15 (index 4 on), with its order. */
function loudestHigh(signed: readonly number[]): { order: number; value: number } | undefined {
  let best: { order: number; value: number } | undefined;
  signed.slice(4).forEach((value, at) => {
    if (value && (!best || Math.abs(value) > Math.abs(best.value))) best = { order: at + 6, value };
  });
  return best;
}

export function CustomCircuitReadouts({ readouts, stale, name, unit }: {
  readouts: readonly CustomCircuitReadout[];
  /** The values settle after a live edit: these are the last measured. */
  stale: boolean;
  name: (device: string) => string;
  unit: HarmUnit;
}) {
  if (!readouts.length) return null;
  return (
    <>
      {readouts.map((readout) => {
        const { solver } = readout;
        const ticks = solver.full + solver.halves + solver.failed + solver.skipped;
        return (
          <section key={readout.device} className={"harm-stat-group sine cc-readout" + (stale ? " stale" : "")} aria-label={`${name(readout.device)}, custom circuit`}>
            <Hint as="div" className="harm-group-k" text="Measured by the engine at the device's output jack, on test sines through the path up to it." name="About these readouts">
              {name(readout.device)}: custom circuit at {readout.solver_rate_hz / 1000} kHz
              {stale && <span className="hint"> Settling after an edit: the last measured values.</span>}
            </Hint>
            <div className="harm-stat-cards">
              <StatCard k="Output ceiling" v={formatSi(readout.ceiling_v, "V")} sub="fixed clamp at the output" title="The output never goes past this: the stage clamps to it whatever the solver does." />
              <StatCard k="Output at rest" v={formatSi(readout.rest_v, "V")} sub="no signal" />
              {readout.bounded_ticks != null && readout.peak_attenuation_db != null &&
                <StatCard k="Input protection" v={`${readout.peak_attenuation_db.toFixed(2)} dB peak reduction`}
                  sub={`${readout.bounded_ticks} limited ticks on test tones`}
                  title="Mandatory bounded drive at the circuit input, independent of the optional amp limiter." />}
              <StatCard k="Solver" v={solver.failed + solver.skipped ? `${solver.failed + solver.skipped} ticks without output` : "every tick solved"}
                sub={`${solver.halves} of ${ticks} ticks in half steps, ${solver.faults} faults`}
                title={`Device evaluations per tick: ${solver.mean_evals.toFixed(1)} on average, ${solver.max_evals} at most. Failed ${solver.failed}, skipped ${solver.skipped}.`} />
            </div>
            <p className="stage-note">{readout.internal_meters}</p>
            <div className="table-wrap">
              <table className="harm-points" aria-label="Signed harmonics">
                <thead>
                  <tr>
                    <th>Sine</th>
                    <th>H2</th>
                    <th>H3</th>
                    <th>H4</th>
                    <th>H5</th>
                    <th title="The loudest of H6 to H15.">H6–H15</th>
                  </tr>
                </thead>
                <tbody>
                  {readout.signed.map((point) => {
                    if (point.failure) return (
                      <tr key={`${point.freq_hz}-${point.input_dbfs}`}>
                        <td>{fmtHz(point.freq_hz)}, {fmtDb(point.input_dbfs, 0, false)} dBFS</td>
                        <td className="warn-t" colSpan={5}>Unavailable / {point.failure}</td>
                      </tr>
                    );
                    const high = loudestHigh(point.signed);
                    return (
                      <tr key={`${point.freq_hz}-${point.input_dbfs}`}>
                        <td>{fmtHz(point.freq_hz)}, {fmtDb(point.input_dbfs, 0, false)} dBFS</td>
                        {point.signed.slice(0, 4).map((value, at) => <td key={at} className="mono">{signedLevel(value, unit)}</td>)}
                        <td className="mono">{high ? `H${high.order} ${signedLevel(high.value, unit)}` : "none"}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            <p className="hint">(−): inverted against the fundamental. Levels relative to the fundamental, at the path's input level.</p>
          </section>
        );
      })}
    </>
  );
}

/** The analysis panel: warnings, live and test-signal numbers, and the sine table. */

import { Hint } from "../../components/Hint";
import { baselineReading, retainedBaseline, type Baseline } from "./analysisBaseline";
import { Fragment, useState, type ReactNode } from "react";
import type { HarmonicsConfig, HarmonicsPreset, HarmonicsReadout } from "../../api/types";
import { harmonicsDeviceName, layerName } from "../../lib/effects";
import { fmtDb, fmtRate } from "../../lib/format";
import { type HarmUnit } from "../../lib/harmonics/harmonicsPlot";
import { loadCurve } from "../../lib/harmonics/outputStage";
import { finalLoadName, pathFromConfig } from "../../lib/harmonics/harmonicsDevices";
import { fmtBias } from "./HarmonicsDynamicsEditor";
import { aliasingTitle, fmtAlias, fmtGm, fmtHz, fmtLevel, fmtThd, pointsSummary } from "./HarmonicsFormat";
import type { LiveFeed } from "../../lib/harmonics/useHarmonicsLive";
import { LiveStats, StatCard } from "./HarmonicsLiveStats";
import { useOtherSide } from "./HarmonicsOtherSide";
import { LoadImpedancePlot, OutputStageReadouts, StageGainResponse } from "./HarmonicsOutputStage";
import { HighOrdersCell } from "./HarmonicsPlots";
import { CustomCircuitReadouts } from "./custom/CustomCircuitReadouts";

/**
 * The page's one analysis panel: a header (the rate, the dB/% toggle), the
 * numbers in two groups of cards (now, on the music playing; on the
 * engine's test signals), then the graphs in cards under two subheadings
 * (the music playing; a test sine).
 */
export function AnalysisPanel({
  readout,
  error,
  on,
  config,
  presets,
  unit,
  unitSeg,
  live,
  blind,
  liveSpectrum,
  history,
  spectrum,
  level,
  freq,
  graph,
  baselineKey,
  baselineFresh = false,
}: {
  baselineKey?: string;
  baselineFresh?: boolean;
  readout: HarmonicsReadout | null;
  error: string | null;
  on: boolean;
  config: HarmonicsConfig;
  presets: HarmonicsPreset[];
  unit: HarmUnit;
  unitSeg: ReactNode;
  /** The live feed; null without a stage to analyse. */
  live: LiveFeed | null;
  blind: boolean;
  liveSpectrum: ReactNode;
  history: ReactNode;
  spectrum: ReactNode;
  level: ReactNode;
  freq: ReactNode;
  /** The compact and medium layouts' one graph, in place of the graph cards. */
  graph?: ReactNode;
}) {
  const [captured, capture] = useState<Baseline | null>(null);
  const key = blind ? undefined : baselineKey;
  const reading = baselineReading(readout, baselineFresh && !error && !!key);
  const baseline = retainedBaseline(captured, key, reading);
  if (baseline !== captured) capture(baseline);
  const otherSide = useOtherSide();
  const path = pathFromConfig(config);
  const named = (i: number) => {
    const node = config.devices[i];
    const device = path?.devices.find((item) => item.id === node?.id);
    const first = device?.kind === "amplifier" ? device.approximation?.layers[0] : undefined;
    return first ? layerName(first, presets) : device ? harmonicsDeviceName(device, presets) : `Device ${i + 1}`;
  };
  const rate = readout?.rate_hz ?? (live?.frame && live.frame.rate > 0 ? live.frame.rate : null);
  return (
    <div className="panel harm-analysis">
      <div className="harm-panel-head">
        <h2>Analysis</h2>
        {rate !== null && (
          <span className="hint" title="The rate the stage runs at: the live analysis and the computed readouts both use it.">
            {fmtRate(rate)}
          </span>
        )}
        <div className="spacer" />
        {key && (
          <button type="button" className="btn small"
            disabled={!baseline && !reading?.tone && (reading?.sweep?.length ?? 0) < 2}
            onClick={() => capture(baseline || !reading ? null : { ...reading, key })}>
            {baseline ? "Clear baseline" : "Capture baseline"}
          </button>
        )}
        {unitSeg}
      </div>
      {live?.error && <div className="notice warn">Live analysis unavailable: {live.error}</div>}
      {error && <div className="notice warn">Readouts unavailable: {error}</div>}
      {readout?.aliasing.warn && !readout.aliasing.failure && (
        <div className="notice warn" role="status">
          Aliasing: a 0 dBFS {fmtHz(readout.aliasing.tone_hz)} tone folds {fmtDb(readout.aliasing.level_db, 1)} dBc back into the audio band at {fmtRate(readout.rate_hz)} (loudest {fmtDb(readout.aliasing.worst_db, 1)} dBc at {fmtHz(readout.aliasing.worst_hz)}).
          {(readout.below_clean_rate ?? []).map((b) => ` ${named(b.layer)} aliases most below ${fmtRate(b.clean_rate_hz)}.`).join("")} Upsample further to lower it.
        </div>
      )}
      {(readout?.bias_limited ?? []).map((b) => (
        <div className="notice warn" role="status" key={`bias-${b.layer}`}>
          {named(b.layer)}: bias limited to {fmtBias(b.reach)} of {fmtBias(b.depth)} (further out it would raise the peak bound by more than 1 dB).
        </div>
      ))}
      {(readout?.clipping ?? []).map((c) => (
        <div className="notice" role="status" key={`clip-${c.layer}`}>
          {named(c.layer)}: clips past {fmtDb(c.onset_dbfs, 1)} dBFS at its own input
          {c.oversampling > 1 ? `, ${c.oversampling}x oversampled (${c.latency_frames} samples late)` : ""}.
        </div>
      ))}
      <div className="harm-stat-groups">
        {live && (
          <section className="harm-stat-group now" aria-label="Now, on the music playing">
            <Hint as="div" className="harm-group-k" text="Measured on the music playing now: the side playing, both channels summed, over about the last second." name="About Now, on the music">
              <i className="harm-live-dot" aria-hidden />
              Now, on the music
            </Hint>
            {otherSide && !blind && <p className="stage-note">{otherSide.text}</p>}
            {/* The readout is this page's stage (side A): not for side B's frames. */}
            <LiveStats live={live} blind={blind} unit={unit} readout={otherSide?.shows === "b" ? null : readout} />
          </section>
        )}
        {readout && (
          <section className="harm-stat-group sine" aria-label="On test signals">
            <Hint as="div" className="harm-group-k" text={`Computed by the engine for its test signals (sines; loud pink noise for the loudness)${on ? "" : ", as if the stage were on"}.`} name="About On test signals">
              <span className="harm-sine-glyph" aria-hidden>
                ∿
              </span>
              On test signals{on ? "" : ", as if the stage were on"}
            </Hint>
            <div className="harm-stat-cards">
              <StatCard k="Small-signal gain" v={readout.small_signal_failure ? "Unavailable" : `${fmtDb(readout.small_signal_gain_db, 2)} dB`} sub={readout.small_signal_failure ?? "quiet signals"} title="Gain for quiet signals." />
              <StatCard k="Peak gain bound" v={`${fmtDb(readout.peak_gain_db, 2)} dB`} sub="at full volume, 0 dBFS in" title="How far over full scale the stage can take a full-scale input, at worst, with the volume fully up: a bound that does not move with the knob. The stage is not turned down for it: the output limiter handles what goes over." />
              <StatCard k="Aliasing" v={readout.aliasing.failure ? "Unavailable" : readout.aliasing.level_db <= -199 ? "none" : `${fmtDb(readout.aliasing.level_db, 1)} dBc`} sub={readout.aliasing.failure ?? `${fmtHz(readout.aliasing.tone_hz)}, 0 dBFS`} title={readout.aliasing.failure ?? aliasingTitle(readout)} />
              <StatCard k="Level vs Circuit Lab off" v={readout.level_failure ? "Unavailable" : `${fmtDb(readout.level_vs_off_db, 2)} dB`} sub={readout.level_failure ?? "pink noise reference, no volume"} title="A reference for this path, free of the volume: how much louder or quieter it plays than Circuit Lab off on loud pink noise (BS.1770, below the amp's clipping). The A/B level match is measured on its own, from the music; the live level change above is the music's, now." />
            </div>
            {baseline?.tone && reading?.tone && (
              <ToneComparison current={reading.tone} previous={baseline.tone} />
            )}
          <details className="harm-points-more">
            <summary title="The fixed test sines: THD, GedLee Gm, H2, H3 and the loudest of H10–H15. Click for the table.">{pointsSummary(readout.points, unit)}</summary>
            <div className="table-wrap">
              <table className="harm-points">
                <thead>
                  <tr>
                    <th>Sine</th>
                    <th title="Total harmonic distortion (H2–H15 below Nyquist) relative to the fundamental.">THD</th>
                    <th title="GedLee metric: weights the curve's higher-order bending, which is heard more than low-order distortion. Below about 1 is usually inaudible.">Gm</th>
                    <th>H2</th>
                    <th>H3</th>
                    <th title="The loudest of H10–H15: series cross terms and tape models reach past H9.">H10–H15</th>
                  </tr>
                </thead>
                <tbody>
                  {readout.points.map((p) => p.failure ? (
                    <tr key={`${p.freq_hz}-${p.input_dbfs}`}>
                      <td>{fmtHz(p.freq_hz)}, {fmtDb(p.input_dbfs, 0, false)} dBFS</td>
                      <td className="warn-t" colSpan={5}>Unavailable / {p.failure}</td>
                    </tr>
                  ) : (
                    <Fragment key={`${p.freq_hz}-${p.input_dbfs}`}>
                      <tr className={p.aliased?.length ? "has-alias" : undefined}>
                        <td>
                          {fmtHz(p.freq_hz)}, {fmtDb(p.input_dbfs, 0, false)} dBFS
                        </td>
                        <td className="mono">{fmtThd(p.thd_db, unit)}</td>
                        <td className="mono">{fmtGm(p.gedlee_gm)}</td>
                        <td className="mono">{fmtLevel(p.harmonics_db[0], unit)}</td>
                        <td className="mono">{fmtLevel(p.harmonics_db[1], unit)}</td>
                        <HighOrdersCell levels={p.harmonics_db} unit={unit} />
                      </tr>
                      {p.aliased?.length ? (
                        <tr className="harm-alias-row">
                          <td colSpan={6} className="hint" title="Orders above half the output rate fold back to these frequencies: aliasing, left out of THD.">
                            Folds back: {p.aliased.map((a) => fmtAlias(a, unit)).join(", ")}
                          </td>
                        </tr>
                      ) : null}
                    </Fragment>
                  ))}
                </tbody>
              </table>
            </div>
          </details>
          </section>
        )}
        {readout?.custom_circuits && (
          <CustomCircuitReadouts readouts={readout.custom_circuits} stale={!!readout.stale} unit={unit}
            name={(id) => {
              const device = path?.devices.find((item) => item.id === id);
              return device ? harmonicsDeviceName(device, presets) : id;
            }} />
        )}
      </div>
      <OutputResponse config={config} readout={readout} baseline={reading ? baseline?.sweep : undefined} />
      {graph && (
        <>
          <h3 className="harm-subhead">Graphs</h3>
          {graph}
        </>
      )}
      {(liveSpectrum || history) && (
        <>
          <h3 className="harm-subhead">The music playing</h3>
          {liveSpectrum}
          {history}
        </>
      )}
      {(spectrum || level || freq) && (
        <>
          {spectrum}
          {(level || freq) && (
            <div className="harm-plots">
              {level}
              {freq}
            </div>
          )}
        </>
      )}
    </div>
  );
}

type Tone = HarmonicsReadout["points"][number];

function ToneComparison({ current, previous }: { current: Tone; previous: Tone }) {
  // −200 dB means absent or above Nyquist. Never subtract that sentinel.
  const change = (value: number, before: number) => {
    if (value <= -200) return before <= -200 ? "none" : "gone";
    return before <= -200 ? "new" : fmtDb(value - before, 2) + " dB";
  };
  return (
    <details className="harm-baseline">
      <summary>
        Change from baseline / 1 kHz at 0 dBFS
        <span>Gain {fmtDb(current.gain_db - previous.gain_db, 2)} dB</span>
        <span>THD {change(current.thd_db, previous.thd_db)}</span>
      </summary>
      <div>{current.harmonics_db.map((db, i) => (
        <span key={i}>H{i + 2} {change(db, previous.harmonics_db[i])}</span>
      ))}</div>
    </details>
  );
}

function OutputResponse({ config, readout, baseline }: {
  config: HarmonicsConfig; readout: HarmonicsReadout | null; baseline?: HarmonicsReadout["freq_sweep"];
}) {
  const measured = readout?.freq_sweep;
  const level = measured?.[0]?.input_dbfs;
  const termination = pathFromConfig(config)?.termination;
  const fit = readout?.output_stage;
  const loadLabel = termination && finalLoadName(termination);
  const points = termination?.kind === "line"
    ? [{ hz: 20, ohm: termination.impedance_ohm }, { hz: 20_000, ohm: termination.impedance_ohm }]
    : termination ? loadCurve(termination.load)?.points : undefined;
  return (
    <section className="harm-output-response" aria-labelledby="harm-output-response">
      <div className="row harm-panel-head">
        <h3 id="harm-output-response" className="harm-subhead" title="Test-sine gain through the configured device stack and the selected load’s impedance.">Output response / load</h3>
        {loadLabel && <span className="hint">{loadLabel}</span>}
      </div>
      <div className="harm-card">
        <div className="harm-plots">
          <div>
            <div className="k">{termination ? "Loaded gain through the stack" : "Gain through the stack"}</div>
            {measured && level !== undefined
              ? <StageGainResponse load={loadLabel} points={measured} baseline={baseline} level={level} height={190} />
              : <p className="stage-note">Response appears when the test sweep is ready.</p>}
          </div>
          {points
            ? <LoadImpedancePlot points={points} />
            : null}
        </div>
        {fit && (
          <details className="harm-points-more">
            <summary>Parametric output network fit</summary>
            <OutputStageReadouts r={fit} rate={readout.rate_hz} />
          </details>
        )}
      </div>
    </section>
  );
}

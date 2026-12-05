/** The level and frequency sweep sections above their plots. */

import type { ReactNode } from "react";
import type { HarmonicsLive, HarmonicsReadout } from "../api/types";
import { fmtDb } from "../lib/format";
import { type FollowStatus } from "../lib/harmonicsFollow";
import { type HarmUnit } from "../lib/harmonicsPlot";
import { ValueSlider } from "../components/ValueSlider";
import { fmtHz } from "./HarmonicsFormat";
import { FollowButton, Followed } from "./HarmonicsFollow";
import { FreqPlot, LevelPlot } from "./HarmonicsPlots";
import { SWEEP_LEVEL } from "./HarmonicsReadout";

interface FollowProps {
  on: boolean;
  status: FollowStatus;
  set: (on: boolean) => void;
}

/** The level sweep: its tone slider over the plot. */
export function LevelSection({ readout, updating, sweepFreq, setSweepFreq, unit, height, resize, head, now, follow }: { readout: HarmonicsReadout | null; updating: boolean; sweepFreq: number; setSweepFreq: (f: number) => void; unit: HarmUnit; height: number; resize: ReactNode; head?: ReactNode; now: HarmonicsLive | null; follow: FollowProps }) {
  // The sweep as the engine last answered (the slider may be ahead of it).
  const shownFreq = readout?.sweep?.[0]?.freq_hz ?? sweepFreq;
  return (
    <div className="harm-plot-section">
      <div className="row harm-graph-head">
        <span className="k harm-graph-title" title="Each harmonic's level relative to the fundamental, for a sine from −40 to 0 dBFS. With sag or bias: solid at rest, dashed under load (a steady sine after the envelopes settle).">
          Against level
        </span>
        <label className="k" htmlFor="harm-sweep-freq" title="The test sine's frequency.">
          Tone
        </label>
        <Followed on={follow.on}>
          <ValueSlider
            id="harm-sweep-freq"
            label="Test tone of the level sweep"
            value={sweepFreq}
            min={20}
            max={20000}
            step={1}
            log
            format={(f) => fmtHz(f)}
            onChange={(f) => {
              if (follow.on) follow.set(false);
              setSweepFreq(Math.round(f));
            }}
          />
        </Followed>
        <FollowButton on={follow.on} status={follow.status} what="its spectral centre" onClick={() => follow.set(!follow.on)} />
        <div className="spacer" />
        {updating && <span className="hint" role="status">Updating…</span>}
        {head}
      </div>
      {readout?.sweep?.length ? <LevelPlot readout={readout} freq={shownFreq} unit={unit} height={height} resize={resize} now={now} /> : <><div style={{ height }} />{resize}</>}
    </div>
  );
}

/** The frequency sweep: its level slider over the plot (the loaded gain has its own plot under Output response). */
export function FreqSection({ readout, updating, sweepLevel, setSweepLevel, unit, height, resize, head, now, follow }: { readout: HarmonicsReadout | null; updating: boolean; sweepLevel: number; setSweepLevel: (l: number) => void; unit: HarmUnit; height: number; resize: ReactNode; head?: ReactNode; now: HarmonicsLive | null; follow: FollowProps }) {
  const shownLevel = readout?.freq_sweep?.[0]?.input_dbfs ?? sweepLevel;
  return (
    <div className="harm-plot-section">
      <div className="row harm-graph-head">
        <span className="k harm-graph-title" title="THD and each harmonic relative to the fundamental, for sines from 20 Hz to 20 kHz.">
          Against frequency
        </span>
        <label className="k" htmlFor="harm-sweep-level" title="The test sine's level.">
          Level
        </label>
        <Followed on={follow.on}>
          <ValueSlider
            id="harm-sweep-level"
            label="Sine level of the frequency sweep"
            value={sweepLevel}
            min={SWEEP_LEVEL.min}
            max={SWEEP_LEVEL.max}
            step={1}
            format={(l) => `${fmtDb(l, 0, false)} dBFS`}
            onChange={(l) => {
              if (follow.on) follow.set(false);
              setSweepLevel(l);
            }}
          />
        </Followed>
        <FollowButton on={follow.on} status={follow.status} what="its level" onClick={() => follow.set(!follow.on)} />
        <div className="spacer" />
        {updating && <span className="hint" role="status">Updating…</span>}
        {head}
      </div>
      {readout?.freq_sweep?.length ? <FreqPlot readout={readout} levelDbfs={shownLevel} unit={unit} height={height} resize={resize} now={now} /> : <><div style={{ height }} />{resize}</>}
    </div>
  );
}

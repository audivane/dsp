import { useEffect, useRef } from "react";
import type { LimiterConfig, LimiterMode } from "../../api/types";
import { LIMITER_CEILING, LIMITER_LOOKAHEAD, LIMITER_RELEASE, defaultLimiter, limiterDelay, limiterEventLabel, limiterMeterState, RollingMax } from "../../lib/effects";
import { fmtDb, fmtInt, fmtRate } from "../../lib/format";
import { meterStore } from "../../store/meters";
import { store, useApp } from "../../store/store";
import { Seg } from "../../components/Seg";
import { InlineError, MissingNotice, StageHead, useStageMissing } from "../../components/StageParts";
import { ValueSlider } from "../../components/ValueSlider";
import { ClipWarning } from "../../components/ClipWarning";
import { useDacHeadroom, useHeadroomCovered } from "../../components/useLimiterMeter";
import { liveFrameDue } from "../../lib/plot/frameCap";
import { Hint } from "../../components/Hint";

const GR_RANGE_DB = 12;
const PEAK_HOLD_MS = 3000;
/**
 * Gain reduction from `Meters.limiter`: the bar is the window's reduction
 * now, the marker the largest over the last 3 s; next to it the applied
 * automatic headroom and the event count. Painted per animation frame from
 * the meter buffer, outside React.
 */
function ReductionMeter({ mode }: { mode: LimiterMode }) {
  const bar = useRef<HTMLSpanElement>(null);
  const peak = useRef<HTMLSpanElement>(null);
  const now = useRef<HTMLDivElement>(null);
  const held = useRef<HTMLDivElement>(null);
  const events = useRef<HTMLDivElement>(null);
  const state = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    let raf = 0;
    // A rolling maximum: a newer, smaller peak still shows once the larger one ages out.
    const peaks = new RollingMax(PEAK_HOLD_MS);
    let lastAt = -1;
    let paintedAt = -Infinity;
    const text = (el: HTMLElement | null, t: string) => {
      if (el && el.textContent !== t) el.textContent = t;
    };
    // Only written when they change: a steady meter costs no style work.
    const written = { width: "", left: "", opacity: "" };
    const style = (el: HTMLElement | null, prop: keyof typeof written, v: string) => {
      if (!el || written[prop] === v) return;
      written[prop] = v;
      el.style[prop] = v;
    };
    const frame = (t: number) => {
      raf = requestAnimationFrame(frame);
      // Readings arrive at 30 Hz: drawing faster shows nothing new.
      if (!liveFrameDue(t, paintedAt)) return;
      paintedAt = t;
      const m = meterStore.latest;
      const lim = m && t - m.at < 500 ? m.meters.limiter : undefined;
      const meter = limiterMeterState(lim, store().getState().status?.state);
      const gr = meter.inPath ? Math.max(0, lim!.gain_reduction_db) : 0;
      // Push each reading once, at the time it arrived, so a stale one ages out on time.
      if (m && lim && m.at !== lastAt) {
        lastAt = m.at;
        peaks.push(m.at, gr);
      }
      const hold = peaks.max(t);
      const pct = (db: number) => `${Math.min(100, (db / GR_RANGE_DB) * 100)}%`;
      style(bar.current, "width", pct(gr));
      style(peak.current, "left", pct(hold));
      style(peak.current, "opacity", hold > 0.05 ? "1" : "0");
      text(now.current, meter.inPath ? `${fmtDb(-gr, 1)} dB` : "-");
      text(held.current, meter.inPath ? `${fmtDb(-hold, 1)} dB` : "-");
      text(events.current, lim ? fmtInt(lim.events) : "-");
      text(state.current, meter.text);
    };
    raf = requestAnimationFrame(frame);
    return () => cancelAnimationFrame(raf);
  }, []);
  return (
    <div className="gr">
      <div className="gr-head">
        <Hint className="k" text={`Gain reduction: how far the limiter alone is pulling the level down now (bar) and the most in the last ${PEAK_HOLD_MS / 1000} s (marker). The virtual DAC headroom is applied before it and not counted. Scale 0 to ${GR_RANGE_DB} dB.`} name="About Gain reduction">
          Gain reduction
        </Hint>
        <span className="hint" ref={state} aria-live="polite" />
      </div>
      <div className="gr-track" role="img" aria-label="Gain reduction meter">
        <span className="gr-fill" ref={bar} />
        <span className="gr-peak" ref={peak} />
      </div>
      <div className="gr-scale mono" aria-hidden="true">
        {[0, 3, 6, 9, 12].map((d) => (
          <span key={d}>{d === 0 ? "0" : `−${d}`}</span>
        ))}
      </div>
      <div className="facts">
        <div className="fact" title="The largest reduction in the last meter window (1/30 s)">
          <div className="k">Now</div>
          <div className="v" ref={now}>-</div>
        </div>
        <div className="fact" title={`The largest reduction in the last ${PEAK_HOLD_MS / 1000} s`}>
          <div className="k">Peak</div>
          <div className="v" ref={held}>-</div>
        </div>
        <div
          className="fact"
          title={
            mode === "auto_headroom"
              ? "Virtual DAC headroom steps since the engine started: each time the output's learned need rose 0.5 dB and pulled the level down (a step the volume already covers does not count)."
              : "Onsets since the engine started: each time limiting began after the gain had recovered."
          }
        >
          <div className="k">{limiterEventLabel(mode)}</div>
          <div className="v" ref={events}>-</div>
        </div>
      </div>
    </div>
  );
}

/**
 * The virtual DAC headroom: a gain held down for overs from EQ, room
 * correction and the upsampler, at the start of Harmonics (the chain's end
 * without it), given back by the volume where it sits before the virtual
 * DAC and a cut at any volume elsewhere. Auto is the limiter's
 * `auto_headroom` mode, Off its `limit` mode.
 */
function DacHeadroomPanel({ mode, disabled }: { mode: LimiterMode; disabled: boolean }) {
  const st = store();
  const { learned, applied } = useDacHeadroom();
  const covered = useHeadroomCovered();
  const auto = mode === "auto_headroom";
  const back = Math.max(0, learned - applied);
  return (
    <div className="panel">
      <div className="panel-title">
        <h2>Virtual DAC headroom</h2>
      </div>
      <div className="row">
        <span className="k">Mode</span>
        <Seg<"auto" | "off">
          label="Virtual DAC headroom"
          value={auto ? "auto" : "off"}
          disabled={disabled}
          onChange={(v) => st.setLimiterMode(v === "auto" ? "auto_headroom" : "limit")}
          options={[
            ["auto", "Auto", "Learn headroom in 0.5 dB steps and hold it until playback stops."],
            ["off", "Off", "Leave peaks to the output limiter."],
          ]}
        />
      </div>
      {auto && (
        <div className="row">
          <span className="k">Now</span>
          <span className="bignum mono">{learned.toFixed(1)} dB</span>
          <span className="hint">
            {learned <= 0 ? "The output has learned nothing on this stream yet."
              : !covered ? "cut at any volume: hot tracks play this much quieter"
              : applied <= 0.05 ? "all given back by the volume"
                : back > 0.05 ? `${back.toFixed(1)} dB given back, ${applied.toFixed(1)} dB cut now`
                  : `cut now: given back once the volume is below ${fmtDb(-learned, 1)} dB`}
          </span>
        </div>
      )}
    </div>
  );
}

export function LimiterView() {
  const st = store();
  useApp((s) => s.config?.chain.limiter);
  useApp((s) => s.stageDrafts.limiter);
  const outputRate = useApp((s) => s.status?.output_rate || s.status?.graph_rate || 0);
  const missing = useStageMissing("limiter");
  const lim: LimiterConfig = st.stage("limiter") ?? defaultLimiter();
  const on = !missing && lim.mode !== "off";
  const delay = limiterDelay(on ? lim.lookahead_ms : 0, outputRate);
  const edit = (fn: (c: LimiterConfig) => LimiterConfig, mode: "drag" | "commit" = "commit") => st.editStage("limiter", (c) => fn(c ?? defaultLimiter()), mode);
  return (
    <section className="view stack-rows" aria-labelledby="lim-title">
      <StageHead id="lim-title" title="Limiter" part={missing ? undefined : "output"} on={on} onPower={missing ? undefined : () => st.setStageEnabled("limiter", !on)} />
      {missing && <MissingNotice id="limiter" />}
      {!missing && <ClipWarning />}
      <div className="lim-cols">
      <div className="panel">
        <div className="panel-title">
          <h2>Output limiter</h2>
          {!on && !missing && <span className="hint">Hard clipping at full scale</span>}
        </div>
        <div className="row">
          <Hint as="label" className="k" htmlFor="lim-ceiling" text="The highest level allowed into the DAC, −6 to 0 dBTP (true peak: between samples too). −0.5 leaves room for the DAC's own filter." name="About Ceiling">
            Ceiling
          </Hint>
          <ValueSlider
            id="lim-ceiling"
            label="Limiter ceiling"
            value={lim.ceiling_dbfs}
            min={LIMITER_CEILING.min}
            max={LIMITER_CEILING.max}
            step={0.1}
            disabled={!on}
            format={(v) => `${fmtDb(v, 1)} dBTP`}
            title="−6 to 0 dBTP (default −0.5)"
            onChange={(v, mode) => edit((c) => ({ ...c, ceiling_dbfs: v }), mode)}
            onEnd={() => st.endStageDrag("limiter")}
          />
        </div>
        <div className="row">
          <Hint as="label" className="k" htmlFor="lim-release" text="How fast the gain recovers after a peak, 10 to 2000 ms. Short is transparent on single peaks but can pump on dense music; long is smoother." name="About Release">
            Release
          </Hint>
          <ValueSlider
            id="lim-release"
            label="Limiter release"
            value={lim.release_ms}
            min={LIMITER_RELEASE.min}
            max={LIMITER_RELEASE.max}
            step={1}
            log
            disabled={!on}
            format={(v) => `${Math.round(v)} ms`}
            title="10 to 2000 ms (default 100)"
            onChange={(v, mode) => edit((c) => ({ ...c, release_ms: v }), mode)}
            onEnd={() => st.endStageDrag("limiter")}
          />
        </div>
        <div className="row">
          <Hint as="label" className="k" htmlFor="lim-look" text="How far ahead the limiter looks to start lowering the gain before a peak, 5 to 20 ms. This is the delay the stage adds." name="About Look-ahead">
            Look-ahead
          </Hint>
          <ValueSlider
            id="lim-look"
            label="Limiter look-ahead"
            value={lim.lookahead_ms}
            min={LIMITER_LOOKAHEAD.min}
            max={LIMITER_LOOKAHEAD.max}
            step={0.5}
            disabled={!on}
            format={(v) => `${v.toFixed(1)} ms`}
            title="5 to 20 ms (default 5)"
            onChange={(v, mode) => edit((c) => ({ ...c, lookahead_ms: v }), mode)}
            onEnd={() => st.endStageDrag("limiter")}
          />
          <span className="hint" title="ceil(output rate × look-ahead): whole frames at the rate the DAC runs at">
            Adds {on ? delay.ms.toFixed(2) : "0"} ms
            {outputRate ? ` (${fmtInt(delay.frames)} frames at ${fmtRate(outputRate)})` : ""}
          </span>
        </div>
        <InlineError slot="limiter" />
        {on && <ReductionMeter mode={lim.mode} />}
      </div>
      <DacHeadroomPanel mode={lim.mode} disabled={!on} />
      </div>
    </section>
  );
}

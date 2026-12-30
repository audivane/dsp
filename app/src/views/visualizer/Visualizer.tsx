import { useLayoutEffect, useRef, useState } from "react";
import { Hint } from "../../components/Hint";
import { Refresh } from "../../components/Icons";
import { Seg } from "../../components/Seg";
import type { SpectrumTap } from "../../lib/plot/spectrum";
import { SmoothingSelect } from "../plot/SpectrumLayer";
import { loadVisualizerPrefs, saveVisualizerPrefs, settingKeys, settings, type VisualizerPrefs } from "./preferences";
import { useApp } from "../../store/store";
import { connectVisualizer, type Controls } from "./live";
import { ToneAnalysis } from "./ToneAnalysis";
import "./Visualizer.css";

function Levels() {
  return (
    <section className="panel viz-levels">
      <div className="viz-row">
        <Hint as="h2" name="About output levels" text="Peak is the loudest sample in each update. RMS shows the average signal level. At 0 dBFS the output reaches full scale.">
          Output levels
        </Hint>
        <span className="spacer" />
        <span>dBFS</span>
      </div>
      <div className="viz-level-grid">
        <div className="viz-channel-head">
          <span />
          <div className="viz-scale"><span>−60</span><span>−30</span><span>0</span></div>
          <span>Peak</span><span>RMS</span>
        </div>
        {["L", "R"].map((channel) => (
          <div className="viz-channel" key={channel}>
            <strong>{channel}</strong>
            <div className="viz-track" aria-hidden="true"><i /></div>
            <span className="viz-peak" /><span className="viz-rms" />
          </div>
        ))}
      </div>
    </section>
  );
}

function Stereo() {
  return (
    <section className="panel viz-stereo">
      <div className="viz-row">
        <Hint as="h2" name="About the stereo image" text="A vertical line means mono. A wider cloud means the channels differ. A horizontal line means opposite polarity.">
          Stereo image
        </Hint>
        <span className="viz-unavailable" hidden>Stereo data unavailable</span>
      </div>
      <div className="viz-stereo-body">
        <canvas className="viz-scope" role="img" aria-label="Stereo scope, mid vertical and side horizontal" />
        <div className="viz-stats">
          <div className="viz-correlation">
            <div className="viz-row">
              <Hint name="About phase correlation" text="At +1 the channels move together. At 0 they are unrelated. Negative values mean some sound may cancel in mono.">Phase correlation</Hint>
              <span className="viz-value" />
            </div>
            <div className="viz-rail"><i className="viz-marker" hidden /></div>
            <div className="viz-scale"><span>−1</span><span>0</span><span>+1</span></div>
          </div>
          <div className="viz-side">
            <div className="viz-row">
              <Hint name="About side energy" text="The share of output energy in the difference between left and right. Identical channels have 0% side energy.">Side energy</Hint>
              <span className="viz-value" />
            </div>
            <div className="viz-rail"><i className="viz-marker" hidden /></div>
            <div className="viz-scale"><span>0%</span><span>100%</span></div>
          </div>
        </div>
      </div>
    </section>
  );
}

function LiveAnalysis() {
  const root = useRef<HTMLDivElement>(null);
  const live = useRef<ReturnType<typeof connectVisualizer> | null>(null);
  const [controls, setControls] = useState<Controls>(() => ({ ...loadVisualizerPrefs(), frozen: false }));
  const [expanded, setExpanded] = useState(false);
  const { tap, smoothing, peakHold, seconds, frozen } = controls;
  const primary = tap === "pre" ? "Input" : "Output";
  function change(patch: Partial<VisualizerPrefs>) {
    const { frozen, ...prefs } = controls;
    const next = { ...prefs, ...patch };
    saveVisualizerPrefs(next);
    setControls({ ...next, frozen });
  }
  useLayoutEffect(() => {
    const connection = connectVisualizer(root.current!, controls, () => {
      setControls(current => current.frozen ? { ...current, frozen: false } : current);
    });
    live.current = connection;
    return () => {
      live.current = null;
      connection.dispose();
    };
  }, []);
  useLayoutEffect(() => live.current?.update(controls), [controls]);

  return (
    <div className="viz-live" ref={root}>
      <div className="view-head">
        <h1 id="viz-title">Visualizer</h1>
        <div className="spacer" />
        <button className="btn viz-toggle" aria-pressed={frozen} title="Pause the display while playback continues"
          onClick={() => setControls({ ...controls, frozen: !frozen })}>
          {frozen ? "Resume" : "Freeze"}
        </button>
        <button className="btn" title="Clear peaks and history and return to the live display"
          onClick={() => { live.current?.reset(); setControls({ ...controls, frozen: false }); }}>
          <Refresh />Reset
        </button>
      </div>
      <section className="panel viz-spectrum">
        <div className="viz-row">
          <Hint as="h2" name="About the spectrum" text="The FFT shows bass on the left and treble on the right. The spectrogram below it scrolls down, with warmer colors for louder sounds.">
            Spectrum <span className="viz-unit">dBFS</span>
          </Hint>
          <span className="spacer" />
          <Seg<SpectrumTap> label="Spectrum source" className="quiet" value={tap} onChange={tap => change({ tap })}
            options={[
              ["pre", "Input", "Before processing", false, "viz-line viz-input"],
              ["post", "Output", "After processing", false, "viz-line"],
              ["both", "Both", "Output filled, input overlaid"],
            ]} />
          <SmoothingSelect value={smoothing} onChange={smoothing => change({ smoothing })} />
          <button className="btn small viz-line viz-hold viz-toggle" aria-label="Peak hold" aria-pressed={peakHold}
            title={`Show recent ${primary.toLowerCase()} peaks`} onClick={() => change({ peakHold: !peakHold })}>Peak</button>
          <button className="btn small viz-settings-toggle" aria-expanded={expanded} aria-controls="viz-settings"
            onClick={() => setExpanded(!expanded)}>Settings</button>
        </div>
        <div id="viz-settings" className="viz-settings" hidden={!expanded}>
          {settingKeys.map(key => {
            const { label, unit, values } = settings[key];
            return (
              <label key={key}>{label}
                <select className="plain" value={controls[key]} onChange={e => change({ [key]: Number(e.target.value) })}>
                  {values.map(v => <option key={v} value={v}>{v ? `${v} ${unit}` : "Off"}</option>)}
                </select>
              </label>
            );
          })}
        </div>
        <canvas className="viz-graph" role="img"
          aria-label={`${tap === "both" ? "Input and output" : primary} FFT spectrum in dBFS from 20 Hz to 20 kHz${seconds ? `, ${seconds} second ${primary.toLowerCase()} spectrogram` : ""}`} />
        {seconds > 0 && <div className="viz-key">
          {primary} spectrogram
          <span className="spacer" />
          Quiet<i aria-hidden="true" />Loud
        </div>}
      </section>
      <div className="viz-bottom">
        <Levels />
        <Stereo />
      </div>
    </div>
  );
}

export function Visualizer() {
  const blind = useApp((s) => s.blindRun?.phase === "running" || !!s.status?.ab?.blind);
  const connected = useApp((s) => s.conn === "up" && s.statusEpoch === s.connEpoch);
  return (
    <section className="view visualizer" aria-labelledby="viz-title">
      {blind || !connected ? (
        <>
          <div className="view-head"><h1 id="viz-title">Visualizer</h1></div>
          <div className="panel" role="status">{blind ? "Analysis is hidden during a blind test." : "Waiting for the engine…"}</div>
        </>
      ) : (
        <>
          <LiveAnalysis />
          <ToneAnalysis />
        </>
      )}
    </section>
  );
}

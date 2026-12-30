import { useEffect, useState } from "react";
import type { HarmonicsConfig, HarmonicsSpectrum } from "../../api/types";
import { ValueSlider } from "../../components/ValueSlider";
import { fmtDb, fmtRate } from "../../lib/format";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { fmtHz, fmtThd } from "../harmonics/HarmonicsFormat";
import "./ToneAnalysis.css";

export function ToneAnalysis() {
  const blind = useApp((s) => s.blindRun?.phase === "running" || !!s.status?.ab?.blind);
  const ready = useApp((s) => s.conn === "up" && s.statusEpoch === s.connEpoch && s.configEpoch === s.connEpoch);
  const missing = useApp((s) => s.stageCaps.harmonics === false);
  const config = useApp((s) => {
    if (!s.config?.dsp_enabled || s.status?.active_sink === "direct") return null;
    const chain = s.status?.ab?.enabled && s.status.ab.current === "b" ? s.config.ab?.chain_b : s.config.chain;
    return chain?.harmonics;
  });
  const demo = useApp((s) => s.transport === "mock");
  if (blind || !ready || missing || !config?.enabled || !config.devices.length) return null;
  return (
    <section className="tone-analysis" aria-label="Circuit Lab distortion">
      <h3 title="A simulated tone runs through the selected circuit in memory.">Circuit Lab · simulated THD{demo && " (demo)"}</h3>
      <ToneControls config={config} />
    </section>
  );
}

function ToneControls({ config }: { config: HarmonicsConfig }) {
  const [frequency, setFrequency] = useState(1000);
  const [level, setLevel] = useState(-18);
  const rate = useApp((s) => s.status?.output_rate || null);
  const max = Math.min(20000, Math.floor((rate ?? 48000) * 0.45));
  const freq = Math.min(frequency, max);
  // Remount only the measurement when any input changes. A previous result
  // must never appear under new controls, even before effect cleanup runs.
  const context = useApp((s) => JSON.stringify([
    s.connEpoch, s.status?.volume?.volume_db, s.status?.load_calibration,
    s.status?.source_bits, s.status?.graph_rate, s.status?.format, s.config?.chain.output,
  ]));
  return (
    <>
      <div className="tone-controls">
        <div>
          <label htmlFor="tone-frequency">Frequency</label>
          <ValueSlider id="tone-frequency" label="Frequency" min={20} max={max} step={1} log
            value={freq} format={fmtHz} onChange={(value) => setFrequency(Math.round(value))} />
        </div>
        <div>
          <label htmlFor="tone-drive">Drive</label>
          <ValueSlider id="tone-drive" label="Drive" min={-60} max={0} step={1}
            value={level} format={(value) => `${fmtDb(value, 0)} dBFS`} onChange={setLevel} />
        </div>
      </div>
      <Measurement key={JSON.stringify([context, config, rate, freq, level])}
        config={config} rate={rate} freq={freq} level={level} />
    </>
  );
}

function Measurement({ config, rate, freq, level }: {
  config: HarmonicsConfig; rate: number | null; freq: number; level: number;
}) {
  const st = store();
  const [result, setResult] = useState<HarmonicsSpectrum | string | null>(null);
  const [attempt, retry] = useState(0);
  useEffect(() => {
    let current = true;
    const timer = setTimeout(() => {
      st.harmonicsSpectrum(config, freq, level, [{ kind: "stage" }], () => current).then(
        (data) => {
          if (current) setResult(rate && data.rate_hz !== rate ? "Output rate changed." : data);
        },
        (error) => { if (current) setResult(errorText(error)); },
      );
    }, 200);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [st, config, rate, freq, level, attempt]);
  if (result === null) return <p role="status">Measuring…</p>;
  return <ToneReadout result={result} onRetry={() => { setResult(null); retry(attempt + 1); }} />;
}

export function ToneReadout({ result, onRetry }: { result: HarmonicsSpectrum | string; onRetry: () => void }) {
  const line = typeof result === "string" ? null : result.lines[0];
  if (typeof result === "string" || !line || line.failure != null || !Number.isFinite(line.thd_db)) {
    return (
      <p role="status">Measurement unavailable. {typeof result === "string" ? result : line?.failure}
        {" "}<button onClick={onRetry}>Retry</button>
      </p>
    );
  }
  const data = result;
  const orders = Array.from({ length: 8 }, (_, i) => i + 2).filter((order) => order * data.freq_hz < data.rate_hz / 2);
  return (
    <>
      <div className="tone-stats" role="status">
        <div>THD<strong>{fmtThd(line.thd_db, "pct")}</strong></div>
        {Number.isFinite(line.thd_n_db) && (
          <div>THD+N · 20 Hz to 20 kHz<strong>{fmtThd(line.thd_n_db, "pct")}</strong></div>
        )}
      </div>
      <p>{data.freq_hz.toFixed(1)} Hz · {fmtRate(data.rate_hz)}</p>
      {orders.length === 0 ? <p>No harmonics below half the output rate.</p> : (
        <div className="tone-orders">
          {orders.map((order) => {
            const peak = line.peaks.find((p) => p.order === order && !p.aliased);
            const db = peak && Number.isFinite(peak.level_db) ? peak.level_db : -200;
            return (
              <div className="tone-order" key={order}>
                H{order}
                <span aria-hidden="true"><i style={{ width: `${Math.min(100, Math.max(0, 100 + db / 2))}%` }} /></span>
                <span>{db <= -200 ? "none" : `${fmtDb(db)} dB`}</span>
              </div>
            );
          })}
        </div>
      )}
    </>
  );
}

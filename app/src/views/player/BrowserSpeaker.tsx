import type { PhysicalDesign, PhysicalInfo } from "../../lib/physicalDesign";
import { PhysicalEditor } from "../effects/PhysicalEditor";
import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { Trash } from "../../components/Icons";
import { StageHead } from "../../components/StageParts";
import { StepSlider } from "../../components/StepSlider";
import { fmtDb } from "../../lib/format";
import { store } from "../../store/store";

interface SpeakerSettings {
  model?: File;
  source?: PhysicalInfo;
  design?: PhysicalDesign;
  enabled: boolean;
  driveDb: number;
  trimDb: number;
  matchLevel: boolean;
}

const initial: SpeakerSettings = { enabled: false, driveDb: -12, trimDb: -24, matchLevel: true };
const BrowserSpeaker = createContext<{
  settings: SpeakerSettings;
  change: (patch: Partial<SpeakerSettings>) => void;
} | null>(null);

// Keep the selected local File across Player and stage navigation. It belongs
// to this browser session only and never enters a preset or the live chain.
export function BrowserSpeakerProvider({ children }: { children: ReactNode }) {
  const [settings, set] = useState(initial);
  const change = (patch: Partial<SpeakerSettings>) => set((current) => ({ ...current, ...patch }));
  return <BrowserSpeaker.Provider value={{ settings, change }}>{children}</BrowserSpeaker.Provider>;
}

export function useBrowserSpeaker() {
  return useContext(BrowserSpeaker);
}

export function BrowserSpeakerView() {
  const stage = useBrowserSpeaker();
  const picker = useRef<HTMLInputElement>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const reader = useRef<Worker | null>(null);
  useEffect(() => () => reader.current?.terminate(), []);
  if (!stage) return null;
  const { settings: { model, enabled, driveDb, trimDb, matchLevel, source, design }, change } = stage;
  const pick = () => picker.current?.click();
  function load(file: File) {
    setError("");
    reader.current?.terminate();
    try {
      const worker = new Worker(new URL("./speaker.worker.ts", import.meta.url), { type: "module" });
      reader.current = worker;
      setLoading(true);
      const finish = ({ source, error }: { source?: PhysicalInfo; error?: string }) => {
        worker.terminate();
        if (reader.current !== worker) return;
        reader.current = null;
        setLoading(false);
        if (error) setError(error);
        else change({ model: file, enabled: true, source, design: source?.design });
      };
      worker.onerror = () => finish({ error: "Could not read this speaker model." });
      worker.onmessage = e => finish(e.data);
      worker.postMessage(file);
    } catch {
      reader.current?.terminate();
      setLoading(false);
      setError("Could not open the speaker model reader.");
    }
  }
  return (
    <section className="view stack-rows" aria-labelledby="speaker-title">
      <StageHead id="speaker-title" title="Virtual speaker" on={enabled}
        powerTitle={model ? undefined : "Choose a speaker model"}
        onPower={model ? () => change({ enabled: !enabled }) : pick}>
        <button className="btn" onClick={() => store().setView("player")}>Open Player</button>
      </StageHead>
      <section className="panel ir-list speaker-lab" aria-label="Speaker Lab">
        <div className="ir-card">
          <div style={{ minWidth: 0 }}>
            <div className="n" title={model?.name}>{model?.name ?? "Speaker Lab model"}</div>
            <div className="m">Export from 48 kHz tracks. Live playback stays unchanged.</div>
          </div>
          <div className="speaker-actions">
            <input ref={picker} type="file" hidden accept=".json" aria-label="Speaker model file" onChange={(e) => {
              const file = e.target.files?.[0];
              e.target.value = "";
              if (file) load(file);
            }} />
            <button className="btn" onClick={pick}>{model ? "Replace…" : "Load…"}</button>
            {model && <button className="icon-btn" aria-label="Remove speaker model" title="Remove" onClick={() => {
              setError("");
              reader.current?.terminate();
              reader.current = null;
              setLoading(false);
              change({ ...initial, model: undefined, source: undefined, design: undefined });
            }}><Trash /></button>}
          </div>
        </div>
        {loading && <span className="hint" role="status">Reading speaker model…</span>}
        {error && <div className="notice warn" role="alert">{error}</div>}
        {source && design && <PhysicalEditor source={source} value={design} change={design => change({ design })} />}
        <div className="speaker-levels">
          <div className="fact">
            <div className="k">Drive</div>
            <StepSlider className="gain" value={driveDb} label="Speaker drive"
              range={{ min: -36, max: 0, step: 0.5 }} format={(v) => `${fmtDb(v)} dB`} showValue
              onCommit={(driveDb) => change({ driveDb })} />
          </div>
          {!matchLevel && <div className="fact">
            <div className="k">Trim</div>
            <StepSlider className="gain" value={trimDb} label="Speaker trim"
              range={{ min: -60, max: 0, step: 0.5 }} format={(v) => `${fmtDb(v)} dB`} showValue
              onCommit={(trimDb) => change({ trimDb })} />
          </div>}
        </div>
        <label className="row">
          <input type="checkbox" checked={matchLevel} onChange={(e) => change({ matchLevel: e.target.checked })} />
          Match source level
        </label>
        <span className="hint">{model ? "Drive is relative to the model peak. Physical designs can render slower than playback." :
          "Choose a native fit or physical design from Speaker Lab."}</span>
      </section>
    </section>
  );
}

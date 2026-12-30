import { CODECS } from "../../lib/liveCodec";
import { createContext, type ReactNode, useContext, useCallback, useEffect, useRef, useState } from "react";
import type { EnginePlayer, PlayerState } from "../../api/engine/player";
import { STEM_LABEL } from "../../lib/stems";
import { sources, supportsStemRate } from "./browserMix";
import { useBrowserStems } from "./BrowserStems";
import { useBrowserSpeaker } from "./BrowserSpeaker";
import { useApp } from "../../store/store";

// Keep the job alive while the user visits another stage. The player view
// can still unmount and release its hotkeys and queue subscription.
function useRenderSession() {
  const [job, setJob] = useState("");
  const [error, setError] = useState("");
  const [result, setResult] = useState<{ url: string; name: string; size: number }>();
  const controller = useRef<AbortController | null>(null);
  useEffect(() => () => controller.current?.abort(), []);
  useEffect(() => () => { if (result) URL.revokeObjectURL(result.url); }, [result]);
  return { job, setJob, error, setError, result, setResult, controller };
}

const RenderSession = createContext<ReturnType<typeof useRenderSession> | null>(null);

export function RenderProvider({ children }: { children: ReactNode }) {
  const session = useRenderSession();
  return <RenderSession.Provider value={session}>{children}</RenderSession.Provider>;
}

/** An export freezes its inputs at the click. Changing the queue never retargets a running job. */
export function Preprocess({ player, state }: { player: EnginePlayer; state: PlayerState }) {
  const config = useApp((s) => s.config);
  const [selection, choose] = useState("");
  const track = state.queue.find((item) => item.path === selection) ?? state.queue[state.index] ?? state.queue[0];
  const [destination, setDestination] = useState(false);
  const [tail, setTail] = useState(false);
  const stage = useBrowserStems();
  const mix = stage?.mix;
  const [output, setOutput] = useState("mix");
  const stemIndex = mix ? sources.findIndex(s => s === output) : -1;
  const dry = stemIndex >= 0;
  const offline = useBrowserSpeaker()?.settings;
  const speaker = offline?.enabled ? offline.model : undefined;
  const { job, setJob, error, setError, result, setResult, controller } = useContext(RenderSession)!;
  const preview = useRef<HTMLAudioElement>(null);
  const attachPreview = useCallback((node: HTMLAudioElement | null) => {
    if (node) node.volume = 0.125;
    else preview.current?.pause();
    preview.current = node;
  }, []);
  // The pending job and any completed download belong to the click snapshot.
  // Toggling Stems while a render runs must not discard either one.
  useEffect(() => { if (!mix) setOutput("mix"); }, [mix]);
  useEffect(() => { if (state.playing) preview.current?.pause(); }, [state.playing]);
  if (!player.exportWav || !config || (!track && !job && !result)) return null;
  const codec = CODECS[config.chain.codec?.kind ?? "opus"].name;
  const loading = stage?.enabled && !mix;
  const blocked = mix && track && !supportsStemRate(track.sampleRate)
    ? "Stems needs 44.1 or 48 kHz, or 2×, 4× or 8× those rates."
    : dry ? ""
    : config.stems?.enabled || config.varispeed?.enabled
    ? "Turn off Stems and Varispeed to render a file."
    : config.chain.codec?.enabled && track?.sampleRate !== 48000 ? `${codec} requires a 48 kHz track.`
    : speaker && track?.sampleRate !== 48000 ? "Virtual speaker needs a 48 kHz track." : "";
  const render = async () => {
    if (!track || !player.exportWav || controller.current || loading || blocked) return;
    const current = new AbortController();
    controller.current = current;
    setError("");
    setResult(undefined);
    setJob(track.fileName);
    try {
      const blob = await player.exportWav(track.path, config, {
        stems: mix ?? undefined, stemIndex: dry ? stemIndex : undefined,
        destination: !dry && destination, tail: !dry && tail, speaker: dry ? undefined : speaker,
        driveDb: offline?.driveDb ?? -12, trimDb: offline?.trimDb ?? -24,
        matchLevel: offline?.matchLevel, physicalDesign: !dry && speaker ? offline?.design : undefined,
      }, current.signal);
      if (!current.signal.aborted) {
        const name = track.fileName.replace(/\.[^.]+$/, "") + (dry ? `-${STEM_LABEL[sources[stemIndex]]}.wav` : "-Audivane.wav");
        setResult({ url: URL.createObjectURL(blob), size: blob.size, name });
      }
    } catch (e) {
      if (!current.signal.aborted) setError(e instanceof Error ? e.message : "Could not render this track.");
    } finally {
      controller.current = null;
      setJob("");
    }
  };
  return (
    <section className="panel player-render" aria-label="Preprocess">
      <div className="panel-title"><h2>Preprocess</h2><span className="hint">32-bit float WAV · 256 MiB max</span></div>
      {track && <fieldset disabled={!!job}>
        <select className="plain" aria-label="Track to render" value={track.path} onChange={(e) => choose(e.target.value)}>
          {state.queue.map((item) => <option key={item.path} value={item.path}>{item.fileName}</option>)}
        </select>
        {mix && <select className="plain" aria-label="Stems output" value={output} onChange={e => setOutput(e.target.value)}>
          <option value="mix">Processed mix · Stems</option>
          {sources.map(s => <option key={s} value={s}>{STEM_LABEL[s]} · Dry</option>)}
        </select>}
        {dry ? <span className="hint">Original stem level. Bypasses the mixer and all DSP.</span> : <>
          <div className="player-render-options">
            <select className="plain" aria-label="Processing" value={destination ? "destination" : "studio"}
              onChange={(e) => setDestination(e.target.value === "destination")}>
              <option value="studio">DSP chain</option><option value="destination">DSP + destination</option>
            </select>
            <label><input type="checkbox" checked={tail} onChange={(e) => setTail(e.target.checked)} /> Include tail</label>
          </div>
          {config.chain.codec?.enabled && <span className="hint">Includes {codec} at {config.chain.codec.kbps} kbps.</span>}
          {speaker && <span className="hint">Virtual speaker · {speaker.name}</span>}
          {destination && <span className="hint">Includes enabled Roomcal or binaural correction. Bypass live correction when replaying.</span>}
        </>}
      </fieldset>}
      {loading && <span className="hint" role="status">Loading Stems…</span>}
      {stage?.error && <span className="notice warn" role="alert">{stage.error}{!stage.enabled && " Stems is off."}</span>}
      {job ? <div className="player-render-options"><span role="status">Rendering {job}</span>
        <button className="btn" onClick={() => controller.current?.abort()}>Cancel</button></div> :
        track && <button className="btn primary" disabled={!!blocked || loading} onClick={() => void render()}>Render track</button>}
      {(error || blocked) && <span className="notice warn" role="alert">{blocked || error}</span>}
      {result && <>
        <a className="btn" download={result.name} href={result.url}>Save {result.name} · {(result.size / 1048576).toFixed(1)} MiB</a>
        <audio ref={attachPreview}
          controls preload="none" aria-label="Rendered track" src={result.url} onPlay={() => player.pause()} />
      </>}
    </section>
  );
}

import { codecSummary } from "../../lib/liveCodec";
import { ComparisonMode } from "../ab/ComparisonMode";
import { useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { store, useApp } from "../../store/store";
import {
  Files,
  paths,
  filePathIssue,
  settings,
  planFor,
  recipeFor,
  restoreRecipe,
  usesDsp,
  exportIssue,
  type ExportSettings,
  type PathMode,
  type Side,
} from "./api";
import { FileStream } from "./stream";
import { CodecChain, Waveform, defaultStage, fmtTime, stageLabel } from "./Controls";
import { Comparison, type FileReport } from "./Comparison";
import { analyse, type ListeningPair } from "./analyse";
import { defaults, FileSession, type FileView } from "./FileSession";
import { fileName } from "../../lib/chain";

const original: Side = { mode: "original", stages: [] };
const db = (peak: number) => (peak > 0 ? (20 * Math.log10(peak)).toFixed(2) : "−∞");

export default function FileDeck({ view }: { view: FileView | null }) {
  const codec = view === "codec";
  const [task, setTask] = useState<"stream" | "preprocess">("stream");
  const preprocess = view === "files" && task === "preprocess";
  const cfg = useApp((s) => s.config)!;
  const connected = useApp((s) => s.conn === "up");
  const device = useApp((s) => s.status?.device);
  const xruns = useApp((s) => s.status?.xruns);
  const liveBlind = useApp((s) => s.blindRun?.phase === "running");
  const graphRate = useApp((s) => s.status?.graph_rate);
  const outputRate = useApp((s) => s.status?.output_rate);
  const sink = useApp((s) => s.status?.active_sink);
  const failed = useApp((s) => s.status?.state === "error" || !!s.status?.overload);
  const [api] = useState(() => new Files());
  const stream = useRef<FileStream | null>(null);
  const { track, setTrack, options, setOptions, busy, setBusy, result, setResult, library } = useContext(FileSession)!;
  const [range, setRange] = useState<[number, number]>([0, 30]);
  const [loop, setLoop] = useState(false);
  const [volume, setVolume] = useState(-18);
  const [a, setA] = useState<Side>(original);
  const [b, setB] = useState<Side>(original);
  const physical = options.mode !== "original" ? options.physical : undefined;
  const [trim, setTrim] = useState("0");
  // An export can continue while streaming. Preparing a pair must keep the source paused.
  const locked = busy?.view === "codec";
  const [error, setError] = useState("");
  const [position, setPosition] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [prepared, setPrepared] = useState<ListeningPair>();
  const analysis = useRef<AbortController | null>(null);
  const [report, setReport] = useState<FileReport | null>(null);
  const [blind, setBlind] = useState(false);
  const [direct, setDirect] = useState(false);
  const [intentional, setIntentional] = useState(false);
  const recentExport = track?.rendered ?? false;
  const operation = useRef(0);
  const guard = useRef("");
  const speaker = cfg.chain.speaker?.enabled ? cfg.chain.speaker : null;
  const baked = !!speaker?.compensated;
  const room = baked || cfg.chain.convolution.some((c) => c.calibration && c.enabled);
  const headphones = cfg.chain.crossfeed?.mode === "binaural" && cfg.chain.crossfeed.enabled;
  const requiresDsp = a.mode !== "original" || b.mode !== "original";
  const double = cfg.dsp_enabled && sink === "dsp";
  const reprocessing = recentExport && !intentional;
  // The daemon reports a global sink, which may belong to a different app.
  // Require confirmation for this app instead of inferring it when idle.
  const safeRoute = !cfg.dsp_enabled || direct;
  const blockReason =
    failed || !connected
      ? "Check the output device before starting."
      : !safeRoute
        ? "Verify Direct routing before starting."
        : undefined;
  const liveSide = useApp((s) => s.status?.ab?.current);
  const identity = useMemo(
    () =>
      JSON.stringify([
        device,
        xruns,
        liveSide,
        graphRate,
        outputRate,
        cfg.dsp_enabled,
        cfg.routing,
        cfg.ab,
        cfg.chain,
        cfg.volume,
        cfg.varispeed,
        cfg.stems,
        cfg.output_channels,
        cfg.quantum,
      ]),
    [cfg, device, xruns, liveSide, graphRate, outputRate],
  );
  const routeAtStart = useRef(sink);
  const lastSink = useRef(sink);
  const [invalidated, invalidate] = useState<string>();
  const routeKey = JSON.stringify([device, cfg.routing, cfg.dsp_enabled, cfg.output_channels]);
  const recipeInput = useRef<HTMLInputElement>(null);

  useEffect(
    () => () => {
      ++operation.current;
      analysis.current?.abort();
      stream.current?.dispose();
      void api.close().catch(() => {});
    },
    [api],
  );
  useEffect(() => {
    if (!track) return;
    const file = new FileStream(track.rate, track.frames, (start, frames) => api.read(track, start, frames), setError);
    stream.current = file;
    return () => {
      file.dispose();
      stream.current = null;
    };
  }, [api, track]);
  useEffect(() => {
    stream.current?.setLoop(loop ? range : null);
  }, [range, loop, track]);
  useEffect(() => {
    stream.current?.setVolume(volume);
  }, [volume, track]);
  useEffect(() => {
    if (!track || !playing) return;
    const update = () => {
      setPosition(stream.current?.position() ?? 0);
      setPlaying(!!stream.current?.playing);
    };
    update();
    const id = window.setInterval(update, 100);
    return () => clearInterval(id);
  }, [track, playing]);

  useLayoutEffect(() => {
    setDirect(false);
  }, [routeKey]);
  useLayoutEffect(() => {
    // Idle has no active sink. Preserve the last observed endpoint through
    // silence but never reuse a previous confirmation after a route change.
    if (!sink) return;
    if (lastSink.current !== sink && (lastSink.current || sink === "dsp")) setDirect(false);
    lastSink.current = sink;
  }, [sink]);
  useLayoutEffect(() => {
    if (!prepared) return;
    if (blind && !routeAtStart.current && sink) routeAtStart.current = sink;
    const switched = routeAtStart.current && sink && sink !== routeAtStart.current;
    if (blind && (blockReason || identity !== guard.current || switched)) {
      invalidate("Output or DSP settings changed. This run is unscored.");
    } else if (!blind && !safeRoute && (requiresDsp || reprocessing) && !invalidated) {
      invalidate("Check the output route before playing the processed audio.");
    }
  }, [blind, blockReason, identity, sink, prepared, requiresDsp, reprocessing, invalidated, safeRoute]);

  function pause() {
    stream.current?.pause();
    setPlaying(false);
    setPosition(stream.current?.position() ?? 0);
  }
  function run(label: string, action: () => Promise<void>) {
    if (busy || !view) return;
    const id = ++operation.current;
    setBusy({ label, view });
    setError("");
    setResult(undefined);
    void action()
      .catch((err) => {
        if (operation.current === id) setError(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (operation.current === id) setBusy(undefined);
      });
  }

  function open() {
    pause();
    run("Opening audio", async () => {
      const next = await api.open();
      if (!next) return;
      setTrack(next);
      setPrepared(undefined);
      setReport(null);
      invalidate(undefined);
      setPosition(0);
      setTrim("0");
      setRange([0, Math.min(30, next.frames / next.rate)]);
      setA(original);
      const stage = defaultStage(next.codecs);
      setB({ mode: "original", stages: stage ? [stage] : [] });
      setOptions({ ...defaults, mode: next.rendered ? "original" : baked ? "destination" : "studio" });
      setDirect(false);
      setLoop(false);
      setIntentional(false);
    });
  }

  function play() {
    if (stream.current?.playing) pause();
    else {
      setError("");
      void stream.current?.play();
      setPlaying(true);
    }
  }

  useEffect(() => {
    if (liveBlind || (!safeRoute && reprocessing)) pause();
  }, [liveBlind, safeRoute, reprocessing]);
  useEffect(() => {
    if (baked && !physical && options.mode === "studio") setOptions((current) => ({ ...current, mode: "destination" }));
    else if (!room && !headphones && !physical && options.mode === "destination") setOptions((current) => ({ ...current, mode: "studio" }));
  }, [room, headphones, baked, options.mode, physical]);
  useLayoutEffect(() => {
    if (codec && prepared) pause();
  }, [codec, prepared]);
  const issue = track && (codec
    ? filePathIssue(cfg, track.rate, a.mode, a.stages) ?? filePathIssue(cfg, track.rate, b.mode, b.stages)
    : preprocess && exportIssue(cfg, track, options, library?.physical));
  const missing = [a, b].some((s) => (s.mode === "room" && !room) || (s.mode === "headphones" && !headphones));
  if (liveBlind) return null;
  if (!view)
    return track && (playing || busy) ? (
      <div className="file-mini">
        <button className="btn small" onClick={() => store().setView(busy?.view ?? "files")}>
          Show file
        </button>
        <span>{track.name}</span>
        <output>{busy?.label ?? fmtTime(position)}</output>
        {playing && (
          <button className="btn small" onClick={play}>
            Pause
          </button>
        )}
      </div>
    ) : null;

  const route = (side: Side, update: (side: Side) => void, name: "A" | "B") => (
    <div className="file-source">
      <label>
        Source {name}
        <select className="plain" value={side.mode} onChange={(e) => update({ ...side, mode: e.target.value as PathMode })}>
          {(["original", "studio", "room", "headphones"] as const).map((mode) => (
            <option value={mode} key={mode} disabled={(mode === "studio" && baked) || (mode === "room" && !room) || (mode === "headphones" && !headphones)}>
              {paths[mode]}
            </option>
          ))}
        </select>
      </label>
      <CodecChain
        side={name}
        stages={side.stages}
        codecs={track!.codecs}
        onChange={(stages) => update({ ...side, stages })}
      />
    </div>
  );

  return (
    <section className="view file-page" data-file-active="" data-blind={blind}>
      {codec && prepared ? (
        <Comparison
          report={report}
          setReport={setReport}
          setMonitorDb={setVolume}
          blockReason={blockReason}
          invalidated={invalidated}
          pair={prepared}
          onExit={() => {
            invalidate(undefined);
            setPrepared(undefined);
            setReport(null);
          }}
          monitorDb={volume}
          onBlind={(next) => {
            if (next) {
              guard.current = identity;
              routeAtStart.current = sink;
            }
            setBlind(next);
          }}
          saveResult={api.save}
        />
      ) : (
        <>
          <div className="view-head">
            <h1>{codec ? "A/B compare" : "Files"}</h1>
            {codec && <ComparisonMode />}
            {!codec && (
              <div className="listen-tabs" role="group" aria-label="File task">
                <button className="btn" aria-pressed={!preprocess} onClick={() => setTask("stream")}>Stream</button>
                <button className="btn" aria-pressed={preprocess} onClick={() => setTask("preprocess")}>Preprocess</button>
              </div>
            )}
            <div className="spacer" />
            {track && (
              <button className="btn" disabled={!!busy} onClick={open}>
                Open another
              </button>
            )}
          </div>
          {error && (
            <div className="notice warn" role="alert">
              {error}
            </div>
          )}
          {issue && <div className="notice warn" role="alert">{issue}</div>}
          {busy && (
            <div className="file-line" role="status">
              <progress />
              {busy.label}
              <button
                className="btn small"
                onClick={() => {
                  analysis.current?.abort();
                  void api.cancel();
                }}
              >
                Cancel
              </button>
            </div>
          )}
          {!track ? (
            <div className="panel file-open">
              <svg aria-hidden="true" viewBox="0 0 148 52">
                {[5, 12, 22, 10, 30, 45, 26, 12, 19, 35, 12, 8, 16, 29, 38, 26, 16, 10, 25, 15, 5].map((h, i) => (
                  <rect key={i} width="4" rx="2" height={h} y={(52 - h) / 2} x={2 + i * 7} />
                ))}
              </svg>
              <h2>{codec ? "Compare a passage" : preprocess ? "Render a whole track" : "Listen to a local track"}</h2>
              <p>{codec ? "Choose a track to compare codecs or run a blind ABX test." : preprocess
                ? "Save a WAV or FLAC file with optional DSP and codec effects."
                : "Play the source through your system output or loop a selected passage."}</p>
              <button className="btn primary" disabled={!!busy} onClick={open}>
                Open audio
              </button>
              <details>
                <summary>File support</summary>WAV, FLAC, MP3, AAC, Opus and more.
              </details>
            </div>
          ) : (
            <>
              <div className="panel file-transport">
                <div className="file-line">
                  <strong title={track.name}>{track.name}</strong>
                  <span className="mono">
                    {track.rate / 1000} kHz · {fmtTime(track.frames / track.rate)}
                  </span>
                </div>
                {!preprocess && <Waveform
                  peaks={track.peaks}
                  start={range[0]}
                  end={range[1]}
                  duration={track.frames / track.rate}
                  position={position}
                  disabled={locked}
                  onSeek={(t) => {
                    stream.current?.seek(t);
                    setPosition(stream.current?.position() ?? 0);
                  }}
                  onRange={(x, y) => setRange([x, y])}
                />}
                {(!preprocess || playing) && <div className="file-line">
                  <button
                    className="btn"
                    disabled={locked || (!safeRoute && reprocessing)}
                    onClick={play}
                  >
                    {playing ? "Pause" : "Play source"}
                  </button>
                  <button className="btn" aria-pressed={loop} onClick={() => setLoop(!loop)}>
                    Loop
                  </button>
                  <div className="spacer" />
                  <label>
                    Monitor{" "}
                    <input
                      type="range"
                      value={volume}
                      min={-60}
                      max={0}
                      onChange={(e) => setVolume(e.target.valueAsNumber)}
                    />
                    <output>{volume} dB</output>
                  </label>
                </div>}
              </div>
              {!preprocess && (
                <div className="file-line">
                  <span className="file-note">
                    System output · {sink === "direct" ? "Direct active" : double ? "DSP active" : "Check routing"}
                  </span>
                  <div className="spacer" />
                  {codec && <button className="btn small" onClick={() => store().setView("files")}>Open Files</button>}
                </div>
              )}
              {codec && <p className="file-note">Prepare 0.5 to 30 seconds for comparison. Codec stages run after the selected DSP and only on the prepared passage.</p>}
              {cfg.dsp_enabled && (codec || recentExport) && (
                <label className="file-line">
                  <input type="checkbox" checked={direct} onChange={(e) => setDirect(e.target.checked)} />I verified that
                  file playback bypasses live DSP.
                </label>
              )}
              {recentExport && (
                <label className="file-line">
                  <input type="checkbox" checked={intentional} onChange={(e) => setIntentional(e.target.checked)} />
                  Reopened render. Allow DSP again
                </label>
              )}
              {track.codecs.length === 0 && codec && (
                <p className="notice">Codec effects are unavailable. You can still use DSP.</p>
              )}
              {codec ? (
                <fieldset disabled={!!busy} className="file-options">
                  <div className="file-sides">
                    {route(a, setA, "A")}
                    {route(b, setB, "B")}
                  </div>
                  {missing && <p role="alert">Enable the selected destination or choose another source.</p>}
                  <div className="file-line">
                    <button
                      className="btn primary"
                      disabled={
                        missing || !!issue ||
                        !safeRoute ||
                        (requiresDsp && recentExport && !intentional) ||
                        track.frames < track.rate / 2
                      }
                      onClick={() => {
                        pause();
                        run("Preparing both sides", async () => {
                          const plan = planFor(track, range, a, b);
                          const control = new AbortController();
                          analysis.current = control;
                          try {
                            const pair = await api.prepare(track, plan, settings(cfg));
                            setPrepared(await analyse(pair, control.signal));
                          } finally {
                            analysis.current = null;
                          }
                        });
                      }}
                    >
                      Prepare comparison
                    </button>
                    <div className="spacer" />
                    <button
                      className="btn small"
                      onClick={() =>
                        run("Saving recipe", async () =>
                          api.save(await recipeFor(track, planFor(track, range, a, b), settings(cfg)), true),
                        )
                      }
                    >
                      Save recipe
                    </button>
                    <input
                      type="file"
                      hidden
                      accept=".json"
                      ref={recipeInput}
                      onChange={(e) => {
                        const file = e.target.files?.[0];
                        e.target.value = "";
                        if (file)
                          run("Opening recipe", async () => {
                            if (file.size > 1024 * 1024) throw Error("Recipe exceeds 1 MiB.");
                            const plan = await restoreRecipe(JSON.parse(await file.text()), track, settings(cfg));
                            setA(plan.a);
                            setB(plan.b);
                            setRange([plan.start / 48000, (plan.start + plan.frames) / 48000]);
                            if (usesDsp(plan)) setDirect(false);
                          });
                      }}
                    />
                    <button className="btn small" onClick={() => recipeInput.current?.click()}>
                      Open recipe
                    </button>
                  </div>
                  {track.frames < track.rate / 2 && <p>Choose a track at least 0.5 seconds long for ABX.</p>}
                </fieldset>
              ) : preprocess ? (
                <fieldset disabled={!!busy} className="file-options panel">
                  {options.mode !== "original" && (physical || !!options.stages?.length || cfg.chain.codec?.enabled) && (
                    <div className="file-line file-note">
                      {physical && <button className="link-btn" onClick={() => store().setView("speaker")}>
                        {fileName(physical.path)} · {physical.drive_db} dB drive · {options.match_level !== false ? "Match source level" : physical.trim_db + " dB trim"}
                      </button>}
                      {cfg.chain.codec?.enabled && <span>{codecSummary(cfg.chain.codec)}</span>}
                      {!!options.stages?.length && <button className="link-btn" onClick={() => store().setView("opus")}>
                        {options.stages.map(stageLabel).join(" → ")} · stereo 48 kHz {options.format === "flac24" ? "FLAC" : "WAV"}
                      </button>}
                    </div>
                  )}
                  <div className="file-line">
                    <label>
                      Process{" "}
                      <select
                        className="plain"
                        value={options.mode}
                        onChange={(e) => setOptions({ ...options, mode: e.target.value as PathMode })}
                      >
                        <option value="studio" disabled={baked && !options.physical}>DSP chain</option>
                        <option value="original">Original</option>
                        {(room || headphones || options.physical) && <option value="destination">DSP + destination</option>}
                      </select>
                    </label>
                    <label>
                      Format{" "}
                      <select
                        className="plain"
                        value={options.format}
                        onChange={(e) =>
                          setOptions({ ...options, format: e.target.value as ExportSettings["format"], dither: false })
                        }
                      >
                        <option value="wav32">32-bit float WAV</option>
                        <option value="wav24">24-bit WAV</option>
                        <option value="flac24">24-bit FLAC</option>
                      </select>
                    </label>
                    <label>
                      Trim (dB){" "}
                      <input
                        type="number"
                        min="-60"
                        max="0"
                        step="0.1"
                        value={trim}
                        onChange={(e) => {
                          setTrim(e.target.value);
                          setOptions({ ...options, trim_db: e.target.valueAsNumber });
                        }}
                      />
                    </label>
                  </div>
                  <div className="file-line">
                    {options.mode !== "original" && (
                      <label>
                        <input
                          type="checkbox"
                          checked={options.tail}
                          onChange={(e) => setOptions({ ...options, tail: e.target.checked })}
                        />
                        Include tail
                      </label>
                    )}
                    {options.format !== "wav32" && (
                      <label>
                        <input
                          type="checkbox"
                          checked={options.dither}
                          onChange={(e) => setOptions({ ...options, dither: e.target.checked })}
                        />
                        TPDF dither
                      </label>
                    )}
                    <span className="spacer" />
                    <button
                      className="btn primary"
                      disabled={
                        !!issue ||
                        !(options.trim_db >= -60 && options.trim_db <= 0) ||
                        (options.mode !== "original" && recentExport && !intentional)
                      }
                      onClick={() =>
                        run("Rendering and verifying", async () => {
                          setResult((await api.export(track, options, settings(cfg))) ?? undefined);
                        })
                      }
                    >
                      Save entire track
                    </button>
                  </div>
                  {options.mode !== "original" && (
                    <details>
                      <summary>Processing details</summary>Chain A ·{" "}
                      {speaker && !physical && <>Virtual speaker · {speaker.drive_db} dB drive · {speaker.trim_db} dB trim · {baked && "Roomcal included · "}</>}
                      {cfg.chain.harmonics?.enabled ? "Circuit drive " + settings(cfg).drive + " dB · " : ""}Monitor gain and
                      adaptive headroom excluded. Roomcal and binaural processing require DSP + destination.
                    </details>
                  )}
                  {result && (
                    <output className="file-result">
                      {result.verified ? "Verified" : "Unverified"} · {result.rate} Hz · {result.frames} frames ·{" "}
                      {db(result.peak)} dBFS · {db(result.true_peak)} dBTP
                    </output>
                  )}
                </fieldset>
              ) : null}
            </>
          )}
        </>
      )}
    </section>
  );
}

import { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState } from "react";
import { fmtCi, fmtP, neededCorrect, sideFor, TRIALS_DEFAULT } from "../../lib/ab/abBlind";
import { ComparisonDeck, type Button } from "./comparisonDeck";
import { answerTrial, comparisonKey, finishRun, startRun, type Run } from "./comparisonLogic";
import type { ListeningPair } from "./analyse";
import "./comparison.css";

export type FileReport = ReturnType<typeof finishRun>;
interface Props {
  report: FileReport | null;
  setReport: (report: FileReport | null) => void;
  setMonitorDb: (db: number) => void;
  pair: ListeningPair;
  monitorDb?: number;
  invalidated?: string;
  blockReason?: string;
  onExit: () => void;
  onBlind: (blind: boolean) => void;
  saveResult: (value: unknown) => Promise<void>;
}

export function Comparison({
  pair,
  report,
  setReport,
  setMonitorDb,
  invalidated,
  blockReason,
  monitorDb: initialDb = -18,
  onExit,
  onBlind,
  saveResult,
}: Props) {
  const audio = pair.audio;
  const monitorDb = initialDb;
  const blocked = invalidated || blockReason || audio.blocked;
  const deck = useRef<ComparisonDeck | null>(null);
  const [selected, setSelected] = useState<Button | null>(null);
  const [position, setPosition] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [loop, setLoop] = useState(true);
  const [gain, setGain] = useState(Math.min(0, audio.maxGain));
  const [count, setCount] = useState(TRIALS_DEFAULT);
  const [starting, setStarting] = useState(false);
  const [run, setRun] = useState<Run | null>(null);
  const [heard, setHeard] = useState(false);

  const [error, setError] = useState("");
  const [saveError, setSaveError] = useState(false);
  const duration = audio.channels[0][0].length / 48000;
  const activeTrial = !!run;
  const blind = starting || activeTrial;

  function reset() {
    deck.current?.resetTrial();
    setHeard(false);
    setPosition(0);
    setPlaying(false);
    setSelected(null);
  }

  function end(current: Run, reason: string | null) {
    reset();
    setReport(finishRun(current, pair, audio, reason));
    setRun(null);
    onBlind(false);
  }

  function interrupt(message = "Audio interrupted or device changed. Prepare the files again.") {
    const d = deck.current;
    if (!d) return;
    deck.current = null;
    d.player.dispose();
    if (d.context.state !== "closed") void d.context.close();
    if (run) end(run, message);
    else if (starting) onBlind(false);
    setStarting(false);
    setPlaying(false);
    setError(message);
  }
  const interrupted = useEffectEvent(interrupt);
  const suspended = useEffectEvent(() => {
    if (blind) return interrupt();
    if (deck.current?.player.playing) toggle();
  });
  const clearBlind = useEffectEvent(() => onBlind(false));

  useLayoutEffect(() => {
    let context: AudioContext | undefined;
    try {
      context = new AudioContext();
      deck.current = new ComparisonDeck(context, audio, initialDb);
    } catch {
      void context?.close();
      setError("Unable to open the audio output.");
      return;
    }
    const d = deck.current;
    const deviceChanged = () => {
      if (deck.current === d) interrupted();
    };
    const stateChanged = () => {
      if (deck.current !== d) return;
      if (d.context.state === "suspended") suspended();
      else if (d.context.state !== "running") deviceChanged();
    };
    context.addEventListener("statechange", stateChanged);
    navigator.mediaDevices?.addEventListener("devicechange", deviceChanged);
    return () => {
      d.context.removeEventListener("statechange", stateChanged);
      navigator.mediaDevices?.removeEventListener("devicechange", deviceChanged);
      if (deck.current === d) {
        deck.current = null;
        d.player.dispose();
        void d.context.close();
      }
      clearBlind();
    };
  }, [audio]);

  useLayoutEffect(() => {
    if (invalidated) interrupted(invalidated);
  }, [invalidated, blind]);

  useEffect(() => {
    const d = deck.current;
    if (!activeTrial || !d) return;
    const timer = window.setInterval(() => {
      if (deck.current === d && d.stalled()) interrupted("Playback clock stopped. Prepare the files again.");
    }, 500);
    return () => window.clearInterval(timer);
  }, [activeTrial]);

  useEffect(() => {
    const d = deck.current;
    if (!playing || !d) return;
    let frame: number;
    let next = 0;
    const startedAt = performance.now();
    function tick(now: number) {
      if (!d || deck.current !== d) return;
      // WebKit/Chromium can coalesce suspend events while starting playback.
      if (d.context.state === "suspended" && now - startedAt > 250) return suspended();
      d.tick();
      if (now >= next || !d.player.playing) {
        setPosition(d.position());
        setHeard(d.heardX);
        next = now + 80;
      }
      if (d.player.playing) frame = requestAnimationFrame(tick);
      else setPlaying(false);
    }
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [playing]);

  function listen(button: Button) {
    const d = deck.current;
    if (!d || starting || (!run && button === "x") || (run && button === "difference")) return;
    if (d.context.state !== "running") {
      if (run) return interrupt();
      void d.context.resume().catch(() => {
        if (deck.current === d) interrupted();
      });
    }
    const side = run && button === "x" ? sideFor("abx", run.sequence[run.trials.length], "x") : button === "b" ? "b" : "a";
    d.select(button, side, gain, true);
    setHeard(d.heardX);
    if (run && selected && button !== selected) setRun({ ...run, switches: run.switches + 1 });
    setSelected(button);
    setPlaying(true);
  }

  function toggle() {
    const d = deck.current;
    if (!d || starting) return;
    if (!d.player.playing) return listen(selected ?? (run ? "x" : "a"));
    d.pause();
    setPlaying(false);
    setHeard(d.heardX);
    setPosition(d.position());
  }

  async function begin() {
    const d = deck.current;
    if (!d || blind || blocked) return;
    reset();
    setStarting(true);
    setReport(null);
    setSaveError(false);
    onBlind(true);
    try {
      await d.context.resume();
      const next = await startRun(count);
      if (deck.current !== d) return;
      if (d.context.state !== "running") return interrupted();
      d.watchClock();
      setRun(next);
      setStarting(false);
    } catch {
      if (deck.current !== d) return;
      setStarting(false);
      onBlind(false);
      setError("Could not initialize audio or commit the trial sequence.");
    }
  }

  function answer(choice: "A" | "B") {
    const d = deck.current;
    if (!run || !d || invalidated) return;
    d.tick();
    if (!d.heardX) return;
    if (d.stalled()) return interrupt("Playback clock stopped. Prepare the files again.");
    if (d.context.state !== "running") return interrupt();
    const next = answerTrial(run, choice);
    if (next.trials.length === count) return end(next, null);
    reset();
    setRun(next);
  }

  const keyDown = useEffectEvent((event: KeyboardEvent) => {
    const key = comparisonKey(event);
    if (key === null) return;
    const target = event.target;
    if (
      target instanceof HTMLElement &&
      (target.isContentEditable ||
        target.closest("input, select, textarea") ||
        (key === " " && target.closest("button, summary")))
    )
      return;
    event.stopPropagation();
    if (key === "ignore") return;
    event.preventDefault();
    if (key === "a" || key === "b" || key === "x") listen(key);
    if (key === " ") toggle();
    if (key === "f" || key === "j") answer(key === "f" ? "A" : "B");
  });
  useLayoutEffect(() => {
    const handler = (event: KeyboardEvent) => keyDown(event);
    window.addEventListener("keydown", handler, true);
    return () => window.removeEventListener("keydown", handler, true);
  }, []);

  const buttons: Button[] = blind ? ["a", "b", "x"] : ["a", "b", "difference"];
  const result = report?.result;
  const record = useMemo(() => JSON.stringify(report, null, 2), [report]);
  return (
    <section className="comparison" aria-label="File comparison">
      <div className="comparison-row">
        <h2 aria-live="polite">
          {run ? `Trial ${run.trials.length + 1} of ${count}` : starting ? "Preparing ABX…" : "Compare"}
        </h2>
        {run && <progress value={run.trials.length} max={count} aria-label="Trials answered" />}
        <span className="spacer" />
        {run && (
          <button className="btn" onClick={() => end(run, "Ended early")}>
            End early
          </button>
        )}
        {!blind && (
          <button className="btn" onClick={onExit}>
            Back to file comparison
          </button>
        )}
      </div>
      {error && <p role="alert">{error}</p>}
      {!error && (
        <>
          <div className="comparison-sides">
            {buttons.map((button, i) => (
              <button key={button} disabled={starting} aria-pressed={selected === button} onClick={() => listen(button)}>
                <strong>{button === "difference" ? "A − B" : button.toUpperCase()}</strong>
                {!blind && <span>{i === 2 ? "Difference" : pair.labels[i]}</span>}
              </button>
            ))}
          </div>
          {!blind && (
            <label className="comparison-row">
              Monitor
              <input
                type="range"
                min={-60}
                max={0}
                value={monitorDb}
                onChange={(event) => {
                  const value = event.target.valueAsNumber;
                  setMonitorDb(value);
                  deck.current?.setMonitor(value, gain);
                }}
              />
              <output>{monitorDb} dB</output>
            </label>
          )}
          {!blind && selected === "difference" && (
            <label className="comparison-row">
              Difference gain
              <input
                type="range"
                min={-12}
                max={audio.maxGain}
                value={gain}
                onChange={(event) => {
                  const value = event.target.valueAsNumber;
                  setGain(value);
                  deck.current?.setDifferenceGain(value);
                }}
              />
              <output>{gain} dB</output>
            </label>
          )}
          <div className="comparison-row">
            <button className="btn" disabled={starting} onClick={toggle} title="Space">
              {playing ? "Pause" : "Play"}
            </button>
            <input
              type="range"
              aria-label="Seek"
              min={0}
              max={duration}
              step="any"
              value={position}
              disabled={starting}
              onChange={(event) => {
                const d = deck.current;
                d?.move(event.target.valueAsNumber, selected);
                setHeard(!!d?.heardX);
                setPosition(d?.position() ?? 0);
              }}
            />
            <output>
              {position.toFixed(1)} / {duration.toFixed(1)} s
            </output>
            <button
              className="btn"
              disabled={starting}
              aria-pressed={loop}
              onClick={() => {
                const d = deck.current;
                d?.setLoop(!loop);
                setLoop(!loop);
              }}
            >
              Loop
            </button>
          </div>
          {run && (
            <>
              <div className="comparison-row comparison-actions">
                <b>{heard ? "Is X A or B?" : "Listen to X to answer"}</b>
                <span className="spacer" />
                <button className="btn" disabled={!heard} onClick={() => answer("A")}>
                  X is A <kbd>F</kbd>
                </button>
                <button className="btn" disabled={!heard} onClick={() => answer("B")}>
                  X is B <kbd>J</kbd>
                </button>
              </div>
              <details>
                <summary>Sequence commitment</summary>
                <code>{run.commitment}</code>
              </details>
            </>
          )}
          {!blind && (
            <>
              <div className="comparison-row comparison-actions">
                <label className="chip">
                  Trials
                  <select value={count} onChange={(event) => setCount(Number(event.target.value))}>
                    {[8, 16, 24, 32].map((n) => (
                      <option key={n}>{n}</option>
                    ))}
                  </select>
                </label>
                <span className="spacer">{blocked ?? `${neededCorrect(count)} correct needed at α = 0.05`}</span>
                <button className="btn primary" disabled={!!blocked} onClick={begin}>
                  Start blind ABX
                </button>
              </div>
              <small>
                Level matched · A {audio.evidence.gains.gain_a_db.toFixed(2)} dB · B{" "}
                {audio.evidence.gains.gain_b_db.toFixed(2)} dB · Shared cut {audio.evidence.gains.headroom_db.toFixed(2)} dB
              </small>
            </>
          )}
        </>
      )}
      {report && !blind && (
        <section className="comparison-result">
          <div className="comparison-row">
            <h3>{result ? (result.pass ? "Above chance" : "No significant result") : "Ended without a score"}</h3>
            <span className="spacer" />
            <button
              className="btn"
              onClick={() => {
                setSaveError(false);
                void saveResult(report).catch(() => setSaveError(true));
              }}
            >
              Save JSON
            </button>
          </div>
          {saveError && <p role="alert">Unable to save the report.</p>}
          {result && (
            <p>
              {result.k} of {result.n} correct · {fmtP(result.p)} (one-sided) · 95% CI {fmtCi(result.ci)}
            </p>
          )}
          <ol aria-label="Answered trials">
            {report.trials.map((t) => (
              <li key={t.index} data-correct={t.correct} title={`X was ${t.truth}. Answered ${t.answer}.`}>
                {t.index} {t.correct ? "✓" : "✗"}
              </li>
            ))}
          </ol>
          <details>
            <summary>Run record</summary>
            <pre>{record}</pre>
          </details>
        </section>
      )}
    </section>
  );
}

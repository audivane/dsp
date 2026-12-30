import "./customCircuit.css";
import "./customReview.css";
// Import a deck into a daemon-checked draft: pick a local text file, load the
// example or paste, see line errors beside the source, the gate's verdict,
// the size against the limits, the output peak and response, then Apply.

import { useEffect, useId, useReducer, useRef, useState } from "react";
import type { CircuitSolverRate, CustomDiagnostic } from "../../../api/generated";
import { DaemonError, ErrorCode } from "../../../api/transport";
import { applicable, CUSTOM_TEXT, customRate, importLoad, lineMessage, SIZE_ROWS, type ApplicableDraft, type PathLoads } from "../../../lib/harmonics/customCircuit";
import { loadName } from "../../../lib/harmonics/outputStage";
import { formatSi } from "../../../lib/format";
import { errorText } from "../../../store/shared";
import { store, useApp } from "../../../store/store";
import { ExpertSetting } from "../ExpertSetting";
import { gateText, responseText } from "./customParts";
import { EXAMPLE_DECKS, type ExampleDeck } from "./exampleDecks";
import { importReducer, importScheduler, importStatus, initialImport, isStale } from "./importFlow";
import { SourcePreview } from "./SourcePreview";

/** Read at most this much of a picked file; the daemon reports the 16 KiB limit. */
const READ_LIMIT = 64 * 1024;

const FIT_SOURCE = "audivane.lastQuickFitSource";
function lastFitSource(): string {
  try { return localStorage.getItem(FIT_SOURCE) ?? ""; }
  catch { return ""; }
}

export function CustomCircuitImport({ title, fitSource, initialDeck, rate, loads, disabled, applyLabel = "Apply", onApply, onCancel }: {
  title: string;
  fitSource?: string;
  initialDeck?: ExampleDeck;
  /** The device's solver tier; the gate admits at it. */
  rate?: CircuitSolverRate;
  /** What the device drives, by output level. */
  loads?: PathLoads;
  disabled: boolean;
  applyLabel?: string;
  /** Applies the admitted draft. Returns why it cannot, to keep the flow open. */
  onApply: (draft: ApplicableDraft, name: string) => string | undefined;
  onCancel: () => void;
}) {
  const [state, dispatch] = useReducer(importReducer, initialImport);
  const [previousFit] = useState(lastFitSource);
  const [storageWarning, setStorageWarning] = useState(false);
  const [editing, setEditing] = useState(true);
  const outputRate = useApp((s) => s.status?.output_rate);
  const allowed = useApp((s) => s.config?.custom_circuit_expert ?? false);
  const quantum = useApp((s) => s.config?.quantum);
  const [selected, setSelected] = useState(false);
  const expert = allowed && selected;
  useEffect(() => { if (!allowed) setSelected(false); }, [allowed]);
  const fileInput = useRef<HTMLInputElement>(null);
  const preview = useRef<HTMLDivElement>(null);
  const textId = useId();
  // The newest request number; the reducer drops answers to older ones.
  const [scheduler] = useState(() => importScheduler(() => {
    // An empty import supersedes a running native job.
    void store().harmonicsCustomImport({ text: "" }).catch(() => {});
  }));
  const context = (text: string, enabled = expert) => JSON.stringify([importLoad(text, loads), rate, outputRate, quantum, enabled]);
  const currentContext = context(state.text);
  const status = importStatus(state, currentContext);
  const stale = isStale(state);
  const changed = state.expert && state.expertContext !== currentContext;
  const draft = !stale && !changed ? state.draft : undefined;

  const { stop } = scheduler;
  useEffect(() => () => { stop(); }, [stop]);
  useEffect(() => {
    if (state.checking && (changed || disabled)) dispatch({ type: "cancel", request: stop() });
  }, [state.checking, changed, disabled, stop]);
  const cancelCheck = () => {
    dispatch({ type: "cancel", request: stop() });
    setEditing(true);
  };
  const check = (name: string, text: string, quickFit = false, mode: "full" | "bounded" | undefined = expert ? "full" : undefined, typing = false) => {
    setStorageWarning(false);
    if (typing) dispatch({ type: "edit", text });
    else dispatch({ type: "load", name, text });
    const id = stop();
    if (!text.trim() || disabled) {
      dispatch({ type: "cancel", request: id });
      return;
    }
    const policy = quickFit ? undefined : mode;
    dispatch({ type: "check", request: id, expert: policy, expertContext: policy ? context(text, true) : undefined,
      fitContext: quickFit ? context(text) : undefined });
    if (!typing) setEditing(false);
    const load = importLoad(text, loads);
    scheduler.start(id, typing, () => store().harmonicsCustomImport({
      text,
      ...(policy ? { expert: policy } : {}),
      ...(quickFit ? { quick_fit: true } : {}),
      ...(rate ? { solver_rate: customRate(rate) } : {}),
      ...(outputRate ? { output_rate: outputRate } : {}),
      ...(load ? { load } : {}),
    }).then(
      (draft) => dispatch({ type: "checked", request: id, text, draft }),
      (err: unknown) => {
        if (err instanceof DaemonError && err.code === ErrorCode.SUPERSEDED) dispatch({ type: "superseded", request: id });
        else dispatch({ type: "check_failed", request: id, message: errorText(err) });
      },
    ));
  };
  // A manual fallback always measures the current deck at its actual load.
  // The caller keys the sheet by source, and Apply is still explicit.
  useEffect(() => {
    if (fitSource) check("Current circuit", fitSource, true);
  }, [fitSource]);
  useEffect(() => {
    if (!initialDeck) return;
    const useExpert = Boolean(initialDeck.needsExpertOrFit && allowed);
    if (useExpert) setSelected(true);
    const useQuickFit = Boolean(initialDeck.quickFit || (initialDeck.needsExpertOrFit && !allowed));
    check(initialDeck.file, initialDeck.text, useQuickFit, useExpert ? "full" : undefined);
  }, [initialDeck]);
  const pickFile = async (file: File | undefined) => {
    if (!file) return;
    cancelCheck();
    const id = scheduler.current();
    if (file.size > READ_LIMIT) {
      dispatch({ type: "load", name: file.name, text: "" });
      dispatch({ type: "failed", message: `${file.name} is ${Math.ceil(file.size / 1024)} KiB. The limit is 16 KiB.` });
      return;
    }
    try {
      const text = await file.text();
      if (id === scheduler.current()) check(file.name, text);
    } catch (err) {
      if (id === scheduler.current()) dispatch({ type: "failed", message: errorText(err) });
    }
  };
  const apply = () => {
    if (!status.canApply || !applicable(state.draft)) return;
    if (state.draft.quick_fit) {
      try { localStorage.setItem(FIT_SOURCE, state.text); }
      catch {
        if (!storageWarning) { setStorageWarning(true); return; }
      }
    }
    const reason = onApply(state.draft, state.name);
    if (reason) dispatch({ type: "failed", message: reason });
  };

  const lines = state.text.replace(/\r\n?/g, "\n").split("\n");
  if (lines.at(-1) === "") lines.pop();
  const problems = draft?.diagnostics ?? [];
  const fit = draft?.quick_fit;
  const machine = draft?.machine_check;
  const percent = (value: number) => (value * 100).toFixed(1) + "%";
  const gate = state.fitting ? undefined : draft?.gate;
  return (
    <section className="cc-import" aria-label={title}>
      <div className="harm-circuit-toolbar">
        <h3>{title}</h3>
        <div className="row">
          <button type="button" className="btn small" disabled={disabled} onClick={() => fileInput.current?.click()}>Choose file</button>
          {previousFit && <button type="button" className="btn small" disabled={disabled}
            onClick={() => { cancelCheck(); dispatch({ type: "load", name: "Last Quick fit", text: previousFit }); }}>
            Restore last Quick fit source
          </button>}
          <input ref={fileInput} type="file" accept=".cir,.net,.sp,.txt,text/plain" hidden aria-label="Deck file"
            onChange={(event) => { void pickFile(event.target.files?.[0]); event.target.value = ""; }} />
          <select aria-label="Load example circuit" disabled={disabled} value="" onChange={({ target }) => {
            const deck = EXAMPLE_DECKS.find((item) => item.id === target.value);
            if (!deck) return;
            const useQuickFit = Boolean(deck.quickFit || (deck.needsExpertOrFit && !expert));
            check(deck.file, deck.text, useQuickFit, deck.needsExpertOrFit && expert ? "full" : undefined);
          }}>
            <option disabled value="">Load example…</option>
            {EXAMPLE_DECKS.map((deck) => (
              <option key={deck.id} value={deck.id}>
                {deck.name}{deck.quickFit ? " (Quick fit)" : deck.needsExpertOrFit ? (expert ? ` (${deck.ports} ports)` : " (Quick fit / Expert)") : ""}
              </option>
            ))}
          </select>
          <button type="button" className="btn small" onClick={() => { cancelCheck(); onCancel(); }}>Cancel</button>
        </div>
      </div>
      <p className="stage-note">
        Use one amplifier per deck. Enter <code>.in</code>, <code>.out</code>, parts, then <code>.end</code>. {CUSTOM_TEXT.loading}
      </p>
      <ExpertSetting disabled={disabled} />
      {allowed && <label className="check">
        <input type="checkbox" checked={expert} disabled={disabled} onChange={(event) => {
          cancelCheck();
          setSelected(event.target.checked);
          if (event.target.checked && state.text.trim()) check(state.name, state.text, false, "full", true);
          else dispatch({ type: "load", name: state.name, text: state.text });
        }} />
        Expert playback for this circuit / checks run after typing pauses
      </label>}
      <div className="cc-import-body">
        <div className="cc-source">
          <div className="cc-source-head">
            <label htmlFor={textId} className="k">{state.name === "pasted" ? "Deck" : state.name}</label>
            {state.checking
              ? <button type="button" className="btn small" onClick={cancelCheck}>Stop</button>
              : <div className="row">
                <button type="button" className="btn small" disabled={disabled || !state.text.trim()} onClick={() => {
                  setEditing(false);
                  requestAnimationFrame(() => preview.current?.focus());
                }}>Preview</button>
                {fit && <button type="button" className="btn small" disabled={disabled} onClick={() => check(state.name, state.text)}>Check circuit</button>}
                <button type="button" className="btn small" disabled={disabled || !state.text.trim()} onClick={() => check(state.name, state.text, true)}>Quick fit</button>
                {!editing && <button type="button" className="btn small" disabled={disabled} onClick={() => setEditing(true)}>Edit text</button>}
                <button type="button" className="btn small primary" disabled={disabled || !state.text.trim()}
                  onClick={status.canApply ? apply : () => check(state.name, state.text, !!fit)}>
                  {status.canApply ? (fit ? "Apply parametric model" : applyLabel) : "Check"}
                </button>
              </div>}
          </div>
          <span className="hint">
            {lines.length} {lines.length === 1 ? "line" : "lines"}
            {problems.length > 0 && ` / ${problems.length} ${problems.length === 1 ? "problem" : "problems"}`}
          </span>
          {editing ? (
            <textarea id={textId} className="cc-text" spellCheck={false} disabled={disabled} value={state.text}
              placeholder={".in in 100k 0.24\n.out out speaker 6\n…\n.end"} rows={Math.min(24, Math.max(10, lines.length + 1))}
              onChange={(event) => {
                const text = event.target.value;
                if (expert) check(state.name, text, false, "full", true);
                else {
                  stop();
                  dispatch({ type: "edit", text });
                }
              }} />
          ) : (
            <SourceListing id={textId} lines={lines} diagnostics={problems} />
          )}
        </div>
        <div className="cc-summary">
          {state.checking && state.expert && <p role="status">Checking {state.expert} drive and playback timing…</p>}
          {expert && state.expert === "full" && draft?.bounded_available && state.expertContext === context(state.text) && (
            <div className="notice warn">
              Drive protection attenuates above the declared input peak and limits drive to 1.25× peak.
              This is separate from amplifier compression and the optional limiter.
              <button type="button" className="btn small" disabled={disabled}
                onClick={() => check(state.name, state.text, false, "bounded")}>Retry with bounded drive</button>
            </div>
          )}
          {state.expert === "bounded" && draft && <p className="warn-t">Bounded drive / attenuation starts at the input peak, ceiling 1.25× peak.</p>}
          {machine && <p role="status" className={machine.warning ? "warn-t" : "stage-note"}>
            {!machine.blocks ? "Timing unavailable. You can still try this circuit." : <>
            {machine.warning && "High CPU load may cause dropouts. "}
            {machine.extended ? "Extended check" : "Timing screen"} / {machine.blocks} blocks
            solver p99 {percent(machine.normal_p99)}
            {machine.extended && machine.stress_p99 > 0 && <>stress p99 {percent(machine.stress_p99)} / </>}
            worst {percent(machine.worst)} of the block period / {machine.misses} misses / {machine.late} late. Excludes resampling and other DSP.</>}
          </p>}
          {draft?.size && (
            <strong>{draft.size.parts} parts / {draft.size.nodes} nodes / {draft.size.nonlinear_ports} nonlinear ports</strong>
          )}
          {state.fitting && draft && (
            <p className="cc-gate" role="status">
              {fit ? "Standalone parametric model. The most recent Quick fit source is saved locally when you apply." : "Quick fit failed."}
            </p>
          )}
          {fit && storageWarning && <p role="alert">Local storage unavailable. Save a copy of the source, then apply again to continue without saving.</p>}
          {fit && (
            <div className="kv cc-gate-facts" aria-label="Quick fit measurements">
              {/* Reference rate in custom/quick_fit.rs, independent of playback. */}
              <span className="k">Fit reference</span><span className="v">96 kHz</span>
              <span className="k">Load</span><span className="v txt">{loadName(fit.load)}</span>
              <span className="k">Time</span><span className="v">{fit.elapsed_ms.toFixed(1)} ms</span>
              <span className="k">Gain</span><span className="v">{fit.gain_db.toFixed(2)} dB</span>
              <span className="k">Gain error</span><span className="v">{fit.gain_error_db.toFixed(2)} dB</span>
              <span className="k">Harmonic error</span><span className="v">{fit.harmonic_error_dbc.toFixed(2)} dBc</span>
              <span className="k">IMD error</span><span className="v">{fit.imd_error_dbc.toFixed(2)} dBc</span>
              <span className="k">Recovery error</span><span className="v">{fit.recovery_error_db.toFixed(2)} dB</span>
            </div>
          )}
          {fit && (
            <p className="stage-note">Static fit for this load. Keep the deck to refit after a load change.
              {fit.approximation.circuit_fit && fit.approximation.circuit_fit.gain < 0 && " Inverting output."}
            </p>
          )}
          {gate && (
            <p className={"cc-gate" + (gate.state === "admitted" ? "" : " warn-t")} role="status" aria-label="Check result">{gateText(gate)}</p>
          )}
          {problems.length > 0 && (
            <ul className="cc-diags" aria-label="Circuit problems">
              {problems.map((d, index) => <li key={index} className="error">{d.message}</li>)}
            </ul>
          )}
          {draft && <strong>{state.fitting ? "Quick fit limits" : "Live circuit limits"}</strong>}
          <div className="kv cc-size" aria-label="Size against the limits">
            {SIZE_ROWS.map(({ key, label }) => {
              const value = draft?.size?.[key];
              const limit = draft?.limits[key];
              return [
                <span key={`${key}-k`} className="k">{label}</span>,
                <span key={`${key}-v`} className={"v" + (value !== undefined && limit !== undefined && value > limit ? " warn-t" : "")}>
                  {value ?? "-"}{limit !== undefined && <span className="cc-limit"> of {limit}</span>}
                </span>,
              ];
            })}
          </div>
          {gate?.state === "admitted" && (
            <div className="kv cc-gate-facts" aria-label="Admission measurements">
              <span className="k" title="The largest output admission played, overload and steps included: where the output ceiling starts">Output peak</span>
              <span className="v">{formatSi(gate.output_peak_v, "V")}</span>
              <span className="k" title="The largest output at the declared input peak">At the input peak</span>
              <span className="v">{formatSi(gate.probe_peak_v, "V")}</span>
              {gate.responses.map((response) => [
                <span key={`${response.solver_rate_hz}-k`} className="k">Response</span>,
                <span key={`${response.solver_rate_hz}-v`} className="v txt">{responseText(response)}</span>,
              ])}
            </div>
          )}
        </div>
      </div>
      {status.tone === "warn" && <span className="hint warn-t" role="status" aria-label="Import status">{status.text}</span>}
      {(!editing || expert) && state.text && (
        <div ref={preview} tabIndex={-1}>
          <SourcePreview key={state.text} text={state.text} checked={draft?.circuit} />
        </div>
      )}
    </section>
  );
}

/** The source with line numbers, each line's problems under it. */
function SourceListing({ id, lines, diagnostics }: { id: string; lines: readonly string[]; diagnostics: readonly CustomDiagnostic[] }) {
  const byLine = new Map<number, CustomDiagnostic[]>();
  for (const d of diagnostics) if (d.line !== undefined) byLine.set(d.line, [...(byLine.get(d.line) ?? []), d]);
  return (
    <div id={id} className="cc-listing" role="list" aria-label="Deck with problems" tabIndex={0}>
      {lines.map((line, index) => {
        const problems = byLine.get(index + 1);
        return (
          <div key={index} role="listitem" className={"cc-line" + (problems ? " error" : "")}>
            <span className="cc-no" aria-hidden="true">{index + 1}</span>
            <code>{line || " "}</code>
            {problems?.map((d, at) => <span key={at} className="cc-msg error">{lineMessage(d)}</span>)}
          </div>
        );
      })}
    </div>
  );
}

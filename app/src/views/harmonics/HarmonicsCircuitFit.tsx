import { useEffect, useRef, useState } from "react";
import type { HarmonicsApproximation, HarmonicsConfig, HarmonicsFitCalibration, HarmonicsFitPhase, HarmonicsFitStatus } from "../../api/generated";
import { isUnknownMethod } from "../../api/transport";
import { errorText } from "../../store/shared";
import { deepEqual } from "../../lib/chain";
import { store } from "../../store/store";

type Feedback = {
  device: string;
  phase?: HarmonicsFitPhase | "applying";
  result?: Extract<HarmonicsFitStatus, { state: "complete" }>;
  error?: string;
};

const progressLabel: Record<NonNullable<Feedback["phase"]>, string> = {
  reference: "Measuring the circuit",
  loading: "Fitting the loaded response",
  parameters: "Fitting the distortion and dynamics",
  residuals: "Checking the approximation",
  applying: "Saving the approximation",
};

export function useCircuitFit(config: HarmonicsConfig) {
  const st = store();
  const hasFits = config.devices.some((device) => device.kind === "amplifier" && !!device.approximation?.circuit_fit);
  const [sources, setSources] = useState<{ config: HarmonicsConfig; hashes: Record<string, string> }>();
  const [feedback, setFeedback] = useState<Feedback>();
  const task = useRef<AbortController | null>(null);
  useEffect(() => () => { task.current?.abort(); }, []);
  useEffect(() => {
    if (!hasFits) return;
    let current = true;
    const timer = window.setTimeout(() => {
      void st.harmonicsFitSources(config).then((hashes) => {
        if (current) setSources({ config, hashes });
      }).catch(() => undefined);
    }, 100);
    return () => { current = false; window.clearTimeout(timer); };
  }, [st, config, hasFits]);

  const fit = async (device: string) => {
    if (task.current) return;
    const run = new AbortController();
    task.current = run;
    const done = () => run.signal.aborted;
    const result = (value: Omit<Feedback, "device">) => {
      if (!done()) setFeedback({ device, ...value });
    };
    result({ phase: "reference" });
    let cancel: (() => void) | undefined;
    try {
      const job = await st.harmonicsFitStart(config, device);
      cancel = () => { void st.harmonicsFitCancel(job).catch(() => undefined); };
      if (done()) {
        cancel();
        return;
      }
      run.signal.addEventListener("abort", cancel, { once: true });
      while (!done()) {
        const status = await st.harmonicsFitPoll(job);
        if (done()) return;
        if (status.state === "failed") throw new Error(status.message);
        if (status.state === "complete") {
          result({ phase: "applying" });
          await st.harmonicsFitApply(job, () => !done());
          result({ result: status });
          return;
        }
        result({ phase: status.phase });
        await new Promise<void>((resolve) => window.setTimeout(resolve, 250));
      }
    } catch (err) {
      result({ error: isUnknownMethod(err) ? "Update the engine to fit circuits." : errorText(err) });
    } finally {
      if (cancel) run.signal.removeEventListener("abort", cancel);
      if (task.current === run) task.current = null;
    }
  };

  return {
    fit,
    feedback,
    busy: !!feedback?.phase,
    sources: sources?.config === config ? sources.hashes : undefined,
  };
}

/**
 * The fitter's note on each across-volume check it missed, by row label. The
 * prefix identifies it (crates/dsp-core/src/harmonics/fit.rs, `volume_limitation`).
 */
const RANGE_NOTES: Record<string, string> = { "Clean range": "Clean range at 1 kHz", "Into overdrive": "Overdrive range at 1 kHz" };

/** Whether a limitation is a range check's note (shown on its row, not in the list). */
export const isRangeNote = (note: string) => Object.values(RANGE_NOTES).some((prefix) => note.startsWith(prefix));

/** A range check's note without its prefix ("fundamental within 0.03 dB, H3 off by 3.25 dB at -3.00 dBFS."). */
export function rangeNote(fit: HarmonicsFitCalibration, label: string): string | undefined {
  const prefix = RANGE_NOTES[label];
  const note = prefix ? fit.limitations.find((n) => n.startsWith(prefix)) : undefined;
  return note?.slice(prefix.length).replace(/^[.:]\s*/, "").replace(/(^|[\s(])-(?=\d)/g, "$1−");
}

/** Whether the device's circuit or load changed since its approximation was fitted. */
export function fitStale(controller: ReturnType<typeof useCircuitFit>, device: string | undefined, approximation: HarmonicsApproximation | undefined): boolean {
  const fit = approximation?.circuit_fit;
  const source = device ? controller.sources?.[device] : undefined;
  return !!(fit && source && source !== fit.source_hash);
}

export function CircuitFitAccuracy({ fit, source }: {
  fit?: HarmonicsFitCalibration;
  source?: string;
}) {
  if (!fit?.accuracy) return null;
  const { settled, magnitude_db, phase_deg, reason } = fit.accuracy;
  const close = settled && (magnitude_db ?? 0) <= 1 && (phase_deg ?? 0) <= 15;
  const context = "H2–H5 at 1 kHz, −6 and 0 dBFS, for circuit harmonics at or above −60 dBc.";
  const worst = magnitude_db !== undefined && phase_deg !== undefined
    ? `Worst ${settled ? "" : "settled "}errors are ${magnitude_db.toFixed(2)} dB and ${phase_deg.toFixed(1)}°.`
    : settled ? "All reference harmonics were below −60 dBc." : "No qualifying settled errors are available.";
  const outcome = reason ?? (close ? "The fit meets the reference target." : "The full target could not be verified.");
  const stale = source && source !== fit.source_hash ? " Fit again to measure the current circuit and load." : "";
  const tooltip = `${context} ${worst} ${outcome}${stale}`;
  const summary = magnitude_db !== undefined && phase_deg !== undefined
    ? `Within ${magnitude_db.toFixed(2)} dB, ${phase_deg.toFixed(1)}°`
    : settled ? "Below −60 dBc" : "Not measured";
  return <span className="hint" role="status" aria-label="Approximation accuracy" aria-description={tooltip}
    title={tooltip} tabIndex={0}>{summary}</span>;
}

export function CircuitFitControls({ device, approximation, controller, disabled, isolated, label = "Fit from circuit" }: {
  device: string;
  approximation?: HarmonicsApproximation;
  controller: ReturnType<typeof useCircuitFit>;
  disabled: boolean;
  isolated: boolean;
  label?: string;
}) {
  const { feedback, busy, fit } = controller;
  const calibration = approximation?.circuit_fit;
  const stale = fitStale(controller, device, approximation);
  const notes = calibration?.limitations.filter((note) => !isRangeNote(note)) ?? [];
  const local = feedback?.device === device ? feedback : undefined;
  const residuals = !stale && local?.result && deepEqual(local.result.approximation, approximation)
    ? local.result.residuals : undefined;
  return <div className="harm-device-details">
    <div className="row harm-circuit-toolbar">
      <button type="button" className="btn small" disabled={disabled || busy} onClick={() => void fit(device)}>
        {label}
      </button>
      <span className="stage-note" role="status" aria-label="Circuit fit status">
        {local?.phase === "reference" && isolated ? "Measuring the isolated circuit"
          : local?.phase ? progressLabel[local.phase] : residuals ? "Approximation updated" : ""}
      </span>
    </div>
    {isolated && <p className="stage-note">The fit measures this device in isolation into its connected jack impedance.</p>}
    {local?.error && <p className="inline-err" role="alert">{local.error}</p>}
    {residuals && <p className="stage-note">
      Largest errors · Loaded gain {residuals.response_db.toFixed(2)} dB · H2–H5 {residuals.h2_h5_db.toFixed(1)} dB / {residuals.h2_h5_deg.toFixed(0)}° · THD {residuals.thd_db.toFixed(1)} dB
    </p>}
    {!!notes.length && <details className="harm-advanced harm-fit-notes">
      <summary title={stale ? "These describe the circuit and load as they were at the last fit. Refit to measure the current ones." : undefined}>
        {stale ? "Limitations of the last fit" : "Fit limitations"}
      </summary>
      <ul className="stage-note">{notes.map((reason) => <li key={reason}>{reason}</li>)}</ul>
    </details>}
  </div>;
}

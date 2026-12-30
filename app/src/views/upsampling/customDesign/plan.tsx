// The cost table beside the design rows: what the engine would build at each
// allowed source rate, from its design check (taps, memory, CPU, latency).

import { Fragment } from "react";
import { fmtInt, fmtMs, fmtRate } from "../../../lib/format";
import { planLatencyMs, planRows } from "../../../lib/upsampling/filterDesign";
import { ENGINE_UPDATE_TIP } from "../../../lib/upsampling/upsamplerLimits";
import { resolveRateRatio } from "../../../lib/upsampling/upsamplerRate";
import { useApp } from "../../../store/store";
import type { CustomProps } from "./types";
import { Hint } from "../../../components/Hint";

export function PlanReadout({ design: d, check, readoutRate, measured, target, off }: CustomProps) {
  const supported = useApp((s) => s.caps.designs) !== false;
  const cpuShare = useApp((s) => s.status?.limits?.cpu_share);
  const quantum = useApp((s) => s.config?.quantum);
  if (off) return null;
  if (!supported) return <div className="ups-adv-readout">{ENGINE_UPDATE_TIP.replace("this yet", "the design check yet")}</div>;
  const notes = check.check?.notes ?? [];
  const rows = planRows(check.check?.plans ?? [], cpuShare, notes);
  // Rates where a passband end in Hz does not fit and the fraction stands in.
  const pins = notes.filter((n) => !n.plays);
  const pinAt = (rate: number) => pins.find((n) => n.source_rate === rate);
  const here = check.check?.plans.find((p) => p.source_rate === readoutRate);
  const measuredHere = measured && measured.source_rate === readoutRate ? measured : null;
  const lat = measuredHere ? (measuredHere.latency_samples / measuredHere.output_rate) * 1000 : here ? planLatencyMs(d, here.plan, readoutRate, quantum) : null;
  const kernel = here ? planLatencyMs(d, here.plan, readoutRate) : null;
  const block = kernel !== null && lat !== null ? lat - kernel : 0;
  const breakdown = kernel !== null && block > 0.05
    ? `Linear phase · ${kernel.toFixed(2)} ms\nFFT buffering · ${block.toFixed(2)} ms`
    : null;
  // The engine plans each rate where it would open this device.
  const ratio = here?.ratio ?? resolveRateRatio(target, readoutRate);
  return (
    <div className={"ups-plan" + (check.pending ? " pending" : "")} aria-live="polite" aria-busy={check.pending}>
      <div className="ups-plan-head">
        <Hint className="ups-plan-title" text="What the engine would build at each allowed source rate on this device: from its design check, before anything is designed">
          Cost per rate
        </Hint>
        {check.pending && <span className="hint">Checking…</span>}
        {check.failed && <span className="hint">The check failed: {check.failed}</span>}
        {ratio.up !== ratio.down && (
          <span className="hint" title={breakdown ?? (
              measuredHere
                ? "Measured by the engine for this design"
                : quantum === undefined
                  ? "Half the kernel only (linear phase), without the engine's processing block; the measurement gives the whole delay and the other phases"
                  : "Half the kernel (linear phase) plus the engine's processing block, as the live engine counts it; the measurement gives the other phases"
            )}>
            Latency at {fmtRate(readoutRate)}: {lat === null ? "measured once applied" : `${measuredHere ? "" : "≈ "}${fmtMs(lat)}${!measuredHere && quantum === undefined ? " (kernel only)" : ""}`}
          </span>
        )}
      </div>
      {rows.length > 0 ? (
        <table className="ups-plan-table">
          <thead>
            <tr>
              <th scope="col">Source</th>
              <th scope="col">Ratio</th>
              <th scope="col" title="Kernel taps on the filter's grid">
                Taps
              </th>
              <th scope="col" title="Memory the running filter keeps (both channels)">
                Memory
              </th>
              <th scope="col" title="Share of one CPU core one pipeline takes, as the engine prices it">
                CPU
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => (
              <Fragment key={r.rate}>
                <tr className={[r.rate === readoutRate ? "here" : "", r.over ? "over" : "", r.fallback ? "fallback" : ""].filter(Boolean).join(" ") || undefined}>
                  <td title={pinAt(r.rate)?.message}>
                    {r.rateText}
                    {pinAt(r.rate) && " *"}
                  </td>
                  <td>{r.ratioText}</td>
                  <td title={r.fallback ? `Recommended's: ${r.tapsTip}` : r.tapsTip}>{r.tapsText}</td>
                  <td title={r.memoryTip}>{r.memoryText}</td>
                  <td title={r.cpuTip}>{r.cpuText}</td>
                </tr>
                {r.fallback && (
                  <tr className="ups-plan-fallback">
                    <td colSpan={5}>{r.fallback}</td>
                  </tr>
                )}
              </Fragment>
            ))}
          </tbody>
        </table>
      ) : (
        check.check && check.check.errors.length === 0 && <span className="hint">No allowed source rate is resampled with this rate setting.</span>
      )}
      {pins.length > 0 && d.kind === "windowed_sinc" && d.cutoff.mode === "band" && d.cutoff.passband_end_hz != null && (
        <span className="hint" title={pins.map((n) => n.message).join("\n")}>
          * {fmtInt(d.cutoff.passband_end_hz)} Hz does not fit the band at {pins.map((n) => fmtRate(n.source_rate)).join(", ")}: the passband ends at {d.cutoff.passband_end.toFixed(3)} × Nyquist there.
        </span>
      )}
    </div>
  );
}

import { modelNotice } from "../../lib/harmonics/modelNotice";
import { useId, useState } from "react";
import type { CircuitModel, CircuitSolverRate } from "../../api/generated";
import { Info } from "../../components/Icons";
import { Seg } from "../../components/Seg";
import { fmtRate } from "../../lib/format";
import { useApp } from "../../store/store";

/** The lowest fixed tier each circuit runs at; mirrors
 * `CircuitModel::min_solver_rate` in the protocol crate. Auto never goes
 * below it and the daemon refuses a lower tier. */
const SOLVER_FLOORS: Partial<Record<CircuitModel["kind"], CircuitSolverRate>> = { ss_feedback: "standard", custom: "standard" };
const FIXED_TIERS: CircuitSolverRate[] = ["low", "standard", "high", "highest"];

export function solverFloor(kind: CircuitModel["kind"]): CircuitSolverRate {
  return SOLVER_FLOORS[kind] ?? "low";
}

/** `rate`, or Auto when it is a fixed tier below the circuit's floor (a
 * coupled partner's tier, or a family change). */
export function rateForCircuit(kind: CircuitModel["kind"], rate: CircuitSolverRate): CircuitSolverRate {
  const at = FIXED_TIERS.indexOf(rate);
  return at >= 0 && at < FIXED_TIERS.indexOf(solverFloor(kind)) ? "auto" : rate;
}

const TIER_LABELS: Partial<Record<CircuitSolverRate, string>> = { low: "Low", standard: "Standard", high: "High", highest: "Highest" };

export function SolverRateRow({ rate, kind, targetHz, disabled, onChange }: { rate: CircuitSolverRate; kind: CircuitModel["kind"]; targetHz?: number; disabled: boolean; onChange: (rate: CircuitSolverRate) => void }) {
  const [info, setInfo] = useState(false);
  const infoId = useId();
  const outputHz = useApp((s) => s.status?.output_rate);
  const target = rate === "output" ? outputHz || targetHz : targetHz;
  const fallbackHz = useApp((s) => {
    const status = s.status;
    const report = status?.overload;
    return status?.state === "playing" && status.active_sink === "dsp" &&
      report?.applied && report.source_rate === status.graph_rate && report.output_rate === status.output_rate
      ? report.solver_rate_hz
      : undefined;
  });
  const reducedCap = useApp((s) => s.status?.class_ab_work_cap === "reduced");
  const floorNotice = useApp((s) => s.blindRun?.phase === "running" || s.status?.ab?.blind ? undefined : s.status?.circuit_floor?.message);
  const floor = FIXED_TIERS.indexOf(solverFloor(kind));
  const tier = (value: CircuitSolverRate, title?: string): [CircuitSolverRate, string, string?, boolean?] =>
    FIXED_TIERS.indexOf(value) < floor
      ? [value, TIER_LABELS[value] ?? value, `This circuit needs the ${TIER_LABELS[FIXED_TIERS[floor]]} tier or higher.`, true]
      : [value, TIER_LABELS[value] ?? value, title];
  return (
    <>
      <div className="row">
        <span className="k">Solver rate</span>
        <Seg<CircuitSolverRate>
          label="Solver rate"
          value={rate}
          disabled={disabled}
          onChange={onChange}
          options={[
            tier("low", "Some circuits can introduce audible artifacts at this rate."),
            tier("standard"),
            tier("high"),
            tier("highest", "High CPU load can cause dropouts."),
            ["auto", "Auto"],
            ["output", "Match output"],
          ]}
        />
        <button type="button" className="icon-btn" aria-label="About solver rate" aria-controls={infoId} aria-expanded={info} onClick={() => setInfo(!info)}>
          <Info />
        </button>
        {target !== undefined && (
          <span className="hint" role="status">
            {fmtRate(target)} target
            {rate === "auto" && fallbackHz !== undefined ? ` / ${fmtRate(fallbackHz)} applied` : targetHz !== undefined ? ` / ${fmtRate(targetHz)} applied` : ""}
          </span>
        )}
      </div>
      {reducedCap && kind === "ss_feedback" && (
        <p className="stage-note" role="status">Class AB solver work reduced</p>
      )}
      {floorNotice && FIXED_TIERS.indexOf(solverFloor(kind)) > 0 && (
        <div className="notice warn" role="status">
          <span>{modelNotice(floorNotice)}</span>
        </div>
      )}
      <p className="stage-note" id={infoId} hidden={!info}>
        Low normally runs at 88.2 or 96 kHz, Standard 176.4 or 192 kHz, High 352.8 or 384 kHz, and Highest 705.6 or 768 kHz. Some circuits have a minimum tier: the class AB feedback amp runs at Standard or higher, so Low is not available for it. Auto starts at Standard, never goes below a circuit&apos;s minimum, and can lower qualified solver rates under sustained playback pressure. If this computer cannot run a circuit at its minimum, the engine says so instead of lowering it; its fitted parametric model runs much lighter. Match output runs every circuit at the upsampling output rate, and is refused when that rate is below the circuit&apos;s minimum. High output rates can increase CPU load.
      </p>
    </>
  );
}

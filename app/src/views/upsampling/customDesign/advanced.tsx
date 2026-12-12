// Advanced kernel fields: window sampling, phase method, kept samples, the
// accepted ratios, decimation length, the arithmetic path and the peak.

import { useId } from "react";
import type { FieldError, FilterDesign, PhaseMethod, Sampling, UpsamplerResponse, Window } from "../../../api/types";
import { NumField } from "../../../components/NumField";
import { Seg } from "../../../components/Seg";
import { whyFor } from "../../../components/Why";
import { clamp, fmtInt } from "../../../lib/format";
import {
  groupErrors,
  isKernel,
  isStepped,
  setPath,
  setPhaseMethod,
  PATH_LABEL,
  WINDOW_LABEL,
  type KernelDesign,
} from "../../../lib/upsampling/filterDesign";
import { FieldErrors, Row, RowPair } from "./parts";
import type { Edit } from "./types";

const SAMPLING_TIPS: Record<Sampling, string> = {
  periodic: "Periodic: the window divides by N, as the presets' Kaiser, flat-top and Hann windows do",
  symmetric: "Symmetric: the window divides by N − 1, exactly symmetric about the centre (needed for a zero-reflection phase)",
  integer_centre: "Integer centre: the presets' Gaussian, centred on a whole tap",
};

export function AdvancedDesign({ design: d, onEdit, off, errors, measured }: { design: FilterDesign; onEdit: Edit; off: boolean; errors: readonly FieldError[]; measured: UpsamplerResponse | null }) {
  const groups = groupErrors(errors);
  const peak = measured?.plan?.bounded_peak_db;
  if (!isKernel(d)) return null;
  const k = d;
  const sinc = k.kind === "windowed_sinc" ? k : null;
  const w = sinc?.window ?? null;
  const samplings: Sampling[] = w?.type === "gaussian" && "alpha" in w ? ["symmetric", "integer_centre"] : w?.type === "dpss" ? ["symmetric"] : ["periodic", "symmetric"];
  const keepWhy =
    k.kind === "lanczos"
      ? "A Lanczos kernel's zeros are off the input grid."
      : k.kind === "optimal"
        ? "An optimal low-pass is not a Nyquist filter: its zeros are off the input grid."
      : k.phase.type !== "linear"
        ? "Needs linear phase."
        : sinc && (sinc.cutoff.mode !== "fraction" || sinc.cutoff.value !== 1)
          ? "Needs the Fraction cutoff at 1.0."
          : null;
  const dec = k.decimation;
  const perInputTaps = sinc && sinc.length.rule === "per_input" && !isStepped(sinc.length.taps) ? sinc.length.taps : 255;
  const rates = k.rates;
  const fb = rates?.fallback_window ?? null;
  return (
    <>
      <RowPair>
        {w && (
          <Row label="Window sampling" title="How the window is sampled over the kernel's taps: part of the arithmetic">
            <Seg<Sampling> label="Window sampling" value={w.sampling} disabled={off} onChange={(sampling) => onEdit({ ...sinc!, window: { ...w, sampling } as Window })} options={samplings.map((s) => [s, s === "integer_centre" ? "Integer centre" : s === "periodic" ? "Periodic" : "Symmetric", SAMPLING_TIPS[s]])} />
          </Row>
        )}
        <Row label="Phase method" title={k.phase.type === "linear" ? "How a minimum or intermediate phase is made (linear phase has none)" : "How a minimum or intermediate phase is made"}>
          <Seg<PhaseMethod>
            label="Phase method"
            value={k.phase.type === "linear" ? null : k.phase.method}
            disabled={off || k.phase.type === "linear"}
            onChange={(m) => onEdit(setPhaseMethod(k, m))}
            options={[
              ["reflect", "Zero reflection (checked)", "Reflects the kernel's zeros inside the unit circle and checks the result: the Custom method, on the standard and FIR paths"],
              ["cepstral", "Cepstral", "Builds the phase from the log spectrum: the presets' method"],
            ]}
          />
        </Row>
      </RowPair>
      <FieldErrors errors={groups.phase?.filter((e) => e.path.includes("method"))} />
      <RowPair>
        <Row label="Original samples" title="Whether every input sample passes through unchanged (a Nyquist filter)">
          <KeepCheck checked={k.preserve_samples} off={off} blocked={!k.preserve_samples ? keepWhy : null} onChange={(preserve_samples) => onEdit({ ...k, preserve_samples })} />
        </Row>
        <Row label="Ratios" title="Which ratios the design accepts; at others the engine refuses it">
          <Seg<"default" | "any" | "upsampling" | "integer">
            label="Accepted ratios"
            value={rates === null ? "default" : rates.accept}
            disabled={off}
            onChange={(a) => onEdit({ ...k, rates: a === "default" ? null : { accept: a, fallback_window: fb } })}
            options={[
              ["default", "Default", "What the design's own fields allow: integer for a constant-time length; upsampling for Lanczos, per-rate values and kept samples; any otherwise"],
              ["any", "Any", "Any ratio, fractional and decimating included"],
              ["upsampling", "Upsampling only", "Only ratios that raise the rate"],
              ["integer", "Integer only", "Only whole multiples of the source rate"],
            ]}
          />
        </Row>
      </RowPair>
      <FieldErrors errors={groups.samples} />
      <Row label="Decimation" title="How the length follows when the output rate is below the source rate">
        <Seg<"scale" | "keep">
          label="Decimation length"
          value={dec.length}
          disabled={off}
          onChange={(m) => onEdit({ ...k, decimation: m === "keep" ? { length: "keep" } : { length: "scale", odd: "down", base_taps: null } })}
          options={[
            ["scale", "Scale", "Scale the length with the decimation, so the transition stays as steep relative to the output's Nyquist (the presets)"],
            ["keep", "Keep", "Keep the length as set (the standard path)"],
          ]}
        />
        {dec.length === "scale" && (
          <>
            <Seg<"down" | "up">
              label="Odd length"
              value={dec.odd}
              disabled={off}
              onChange={(odd) => onEdit({ ...k, decimation: { ...dec, odd } })}
              options={[
                ["down", "Round down", "An even scaled length loses a tap"],
                ["up", "Round up", "An even scaled length gains a tap"],
              ]}
            />
            <label className="ups-check" title="Scale another length than the design's own when decimating (taps per input sample)">
              <input type="checkbox" checked={dec.base_taps !== null} disabled={off} onChange={(e) => onEdit({ ...k, decimation: { ...dec, base_taps: e.target.checked ? perInputTaps : null } })} />
              <span>Own base</span>
            </label>
            {dec.base_taps !== null && (
              <NumField className="ups-num ups-num-short" label="Base" value={dec.base_taps} disabled={off} format={(v) => fmtInt(v)} title="The length scaled when decimating, taps per input sample (1 to 65,535)" onCommit={(v) => onEdit({ ...k, decimation: { ...dec, base_taps: Math.round(clamp(v, 1, 65535)) } })} />
            )}
          </>
        )}
      </Row>
      <FieldErrors errors={groups.decimation} />
      {fb && (
        <Row label="Fallback window" title="A window that replaces the design's own at some ratios">
          <span className="hint">
            {WINDOW_LABEL[fb.window.type]}
            {fb.window.type === "kaiser" && fb.window.beta !== null ? ` β ${Number(fb.window.beta.toFixed(3))}` : ""} {fb.when === "not_multiple" ? "when the output is not a multiple of the source" : "when decimating"}
          </span>
          <button type="button" className="btn small" disabled={off} title="Use the design's own window at every ratio" onClick={() => onEdit({ ...k, rates: { accept: rates?.accept ?? "any", fallback_window: null } })}>
            Remove
          </button>
        </Row>
      )}
      <FieldErrors errors={groups.rates} />
      <Row label="Arithmetic" title="Selects the arithmetic the kernel is built with. Some choices also change gain, symmetry and delay: see the readouts">
        <select className="plain" aria-label="Arithmetic path" disabled={off} value={k.numerics.path} title="The kernel builder: Standard is today's Custom path (exactly symmetric, checked phase); the others are the presets' own builders, kept bit for bit" onChange={(e) => onEdit(setPath(k, e.target.value as KernelDesign["numerics"]["path"]))}>
          {(Object.keys(PATH_LABEL) as (keyof typeof PATH_LABEL)[]).map((p) => (
            <option key={p} value={p}>
              {PATH_LABEL[p]}
            </option>
          ))}
        </select>
        <Seg
          label="Grid cutoff"
          value={k.numerics.grid_cutoff}
          disabled={off}
          onChange={(grid_cutoff) => onEdit({ ...k, numerics: { ...k.numerics, grid_cutoff } })}
          options={[
            ["scaled", "Scaled", "On a fractional grid, scale the cutoff by the ratio (the presets)"],
            ["design_ratio", "Design ratio", "Design the kernel as at the larger term of the ratio, then scale it (the standard path)"],
          ]}
        />
      </Row>
      <FieldErrors errors={groups.numerics} />
      {peak !== undefined && (
        <div className="ups-adv-readout" title="The largest output a full-scale input can produce through this kernel (bounded-input worst case), from the engine's measurement">
          Peak for a full-scale input: {peak >= 0 ? "+" : "−"}
          {Math.abs(peak).toFixed(1)} dB
        </div>
      )}
    </>
  );
}

function KeepCheck({ checked, off, blocked, onChange }: { checked: boolean; off: boolean; blocked: string | null; onChange: (on: boolean) => void }) {
  const id = useId();
  const why = whyFor(id, !off && !!blocked, blocked);
  const title = "A Nyquist filter: every original sample passes through unchanged. −6 dB at the source Nyquist, so images of the very top of the band are only partly rejected.";
  return (
    <span className="why-wrap">
      <label className={"ups-check" + (off || blocked ? " disabled" : "")} title={blocked ?? title}>
        <input type="checkbox" checked={checked} disabled={off} {...why.attrs} onChange={(e) => !blocked && onChange(e.target.checked)} />
        <span>Keep them unchanged</span>
      </label>
      {why.tip}
    </span>
  );
}

import type { ReactNode } from "react";
import type { HarmonicsApproximation as Approximation, HarmonicsLayer, HarmonicsPreset, OutputStage } from "../../api/generated";
import { layerFromPreset, layerModified, layerName, layerPresetId, removeLayer, resetLayer, withLayer } from "../../lib/effects";
import { type LayerSettings } from "../../lib/harmonics/harmonicsDevices";
import { newPpSupply } from "../../lib/harmonics/harmonicsCircuitAssembly";
import { Plus } from "../../components/Icons";
import { ClipEditor, CrossoverEditor, LoadLawEditor } from "./HarmonicsChebyshevEditors";
import { CircuitFitAccuracy, CircuitFitControls, fitStale, rangeNote, type useCircuitFit } from "./HarmonicsCircuitFit";
import { CurveEditor } from "./HarmonicsCurveEditor";
import { DynamicsEditor } from "./HarmonicsDynamicsEditor";
import type { LayerEdit } from "./HarmonicsEdit";
import { ExactValues, type ExactGroup } from "./HarmonicsExactSettings";
import { FluxEditor } from "./HarmonicsFluxEditor";
import { fmtCircuitResistor, OutputNetworkFields } from "./HarmonicsOutputStage";
import { HarmonicsPicker, pickerMatches } from "./HarmonicsPickers";
import { HarmonicsPpSupply } from "./HarmonicsPpSupply";
import { HysteresisEditor } from "./HarmonicsTapeEditor";
import { TiltEditor } from "./HarmonicsTiltEditor";

/** What a hand edit leaves in a fitted approximation's limitations (the fit's accuracy no longer holds). */
export const EDITED_FROM_FIT = "These fitted parameters were edited. Fit from circuit to measure a new approximation.";

export function manuallyEdited(approximation: Approximation): Approximation {
  if (!approximation.circuit_fit) return approximation;
  const { accuracy: _accuracy, across_volume_overdrive: _overdrive, ...fit } = approximation.circuit_fit;
  return { ...approximation, circuit_fit: { ...fit, edited: true, across_volume_clean: false, limitations: [EDITED_FROM_FIT] } };
}

export const editedFromFit = (approximation: Approximation | undefined) =>
  !!approximation?.circuit_fit?.edited || !!approximation?.circuit_fit?.limitations.includes(EDITED_FROM_FIT);

/** Hover text for the across-volume check the fitter runs at 1 kHz. */
export const VOLUME_CHECK_HINT = "The fitter checks the model at 1 kHz across the volume: the level within 0.5 dB and H2 to H5 within 1 dB of the circuit.";

/** The fitter's across-volume result shown in the app: the clean range (up to nominal level or the clip). */
export function volumeChecks(fit: NonNullable<Approximation["circuit_fit"]>): { label: string; ok: boolean; hint: string; detail?: string }[] {
  if (fit.source_hash.startsWith("quick-v1-")) return [];
  const checks = [{ label: "Clean range", ok: !!fit.across_volume_clean, hint: "From 30 dB down up to nominal level, or the clip if it comes first." }];
  return checks.map((c) => (c.ok ? c : { ...c, detail: rangeNote(fit, c.label) }));
}

/** Hover text of a fit row: what it checks, and that it describes the last fit when that is out of date. */
export const fitRowTitle = (text: string, stale: boolean) =>
  stale ? `From the last fit, before the circuit or load changed. ${text}` : text;

/** A stock curve to start an approximation from (a device without a circuit to fit). */
export function ApproximationPicker({ presets, blocked, onPick, onCancel }: {
  presets: readonly HarmonicsPreset[];
  blocked?: (layer: HarmonicsLayer) => string | undefined;
  onPick: (layer: HarmonicsLayer) => void;
  onCancel: () => void;
}) {
  return <HarmonicsPicker title="Start from a stock parametric model" searchLabel="Search stock parametric models" onCancel={onCancel}>
    {(query) => {
      const matches = presets.filter((preset) => pickerMatches(query, preset.name));
      return matches.length ? matches.map((preset) => {
        const layer = layerFromPreset(preset);
        const reason = blocked?.(layer);
        return <button type="button" className="harm-system" key={preset.id} data-approximation-part={preset.id}
          disabled={!!reason} title={reason} onClick={() => onPick(layer)}>{preset.name}</button>;
      }) : <p className="stage-note">No matching parametric models.</p>;
    }}
  </HarmonicsPicker>;
}

/** A fitted load's name as the fitter writes it ("Flat 32 Ω") in the app's wording. */
export const fitLoadLabel = (name: string) =>
  name.replace(/^Flat ([0-9.]+) Ω$/, (_, ohm: string) => `Flat (resistor), ${fmtCircuitResistor(Number(ohm))}`);

/** Why a fit no longer matches: its load when that is what changed. */
export function staleOrigin(fitLoad: string | undefined, currentLoad: string | undefined): string {
  if (fitLoad && currentLoad !== undefined && fitLoad !== currentLoad) return `Fitted into ${fitLoadLabel(fitLoad)}, not this load`;
  if (fitLoad && currentLoad !== undefined) return "Fitted from earlier settings of this circuit or its wiring";
  return "Fitted from an earlier version of this circuit or its load";
}

/** Where the approximation came from, how close it is, and Refit. */
export function ApproximationHeader({ device, approximation, hasCircuit, into, fitLoad, controller, disabled, isolated, presets }: {
  device?: string;
  approximation: Approximation;
  hasCircuit: boolean;
  /** What the device feeds (the fit's load when it is current). */
  into: string;
  /** The current load named as the fitter names it (undefined: not comparable). */
  fitLoad?: string;
  controller: ReturnType<typeof useCircuitFit>;
  disabled: boolean;
  isolated: boolean;
  presets: readonly HarmonicsPreset[];
}) {
  const fit = approximation.circuit_fit;
  const pending = !!device && controller.pendingDevice === device;
  const source = device ? controller.sources?.[device] : undefined;
  const stale = fitStale(controller, device, approximation);
  const edited = editedFromFit(approximation);
  const first = approximation.layers[0];
  const stock = first && layerPresetId(first) ? presets.find((p) => p.id === layerPresetId(first)) : undefined;
  const quick = fit?.source_hash.startsWith("quick-v1-");
  const origin = quick
    ? `Quick fit into ${fit?.load_name ?? "the measured load"}. Import again to fit a different load.`
    : fit ? stale ? staleOrigin(fit.load_name, fitLoad) : hasCircuit ? `Fitted from this device's circuit into ${into}` : "Fitted from a circuit"
    : stock ? `Stock parametric model: ${stock.name}` : first?.kind === "hysteresis" ? "Tape model" : "Built by hand";
  return (
    <div className="approx-head">
      {!pending && <div className="approx-source">
        <h3 title={origin} className={stale ? "warn-t" : undefined}>
          {stale ? "Refit needed" : quick ? "Quick fit" : fit ? "Circuit fit" : origin}
        </h3>
        {edited && <span className="tag mod" title="Hand edits replace the fitted values; Refit measures the circuit again.">Edited</span>}
        {!fit && stock && first && layerModified(first, presets) && <span className="tag mod">Modified</span>}
      </div>}
      {!pending && fit && !quick && <details className="harm-advanced">
        <summary>Fit details</summary>
        <p className="stage-note">{origin}</p>
        <dl className={"approx-facts" + (stale ? " stale" : "")}>
        {fit.accuracy && <div><dt>Accuracy</dt><dd><CircuitFitAccuracy fit={fit} source={source} /></dd></div>}
        {volumeChecks(fit).map((c) => (
          <div key={c.label} title={fitRowTitle(`${VOLUME_CHECK_HINT} ${c.hint}`, stale)}>
            <dt>{c.label}</dt><dd>{c.detail ?? "Within target"}</dd>
          </div>
        ))}
        </dl>
      </details>}
      {hasCircuit && device && <CircuitFitControls device={device} approximation={approximation} controller={controller} disabled={disabled}
        isolated={isolated} label={fit ? "Refit" : "Fit from circuit"} />}
    </div>
  );
}

type Part = { key: string; title: string; hint?: string; action?: ReactNode; body: ReactNode };

/** The transformer core a curve gets when it is added: push-pull for a push-pull curve. */
function corePreset(presets: readonly HarmonicsPreset[], layers: readonly HarmonicsLayer[]) {
  const pp = layers.some((l) => l.kind === "chebyshev" && l.bias?.topology === "push_pull");
  return presets.find((p) => p.id === (pp ? "pp_output_transformer" : "output_transformer"))
    ?? presets.find((p) => p.layer.kind === "flux" && !!p.layer.transformer);
}

/**
 * The approximation as one model: its parts side by side in columns (the
 * curve, against frequency, under load, the clip, the output network, the
 * transformer core and the push-pull supply when present), their exact
 * values below in the same order.
 */
export function HarmonicsApproximation({ approximation, os, setOs, dcBlock, presets, disabled, set, end, header }: {
  approximation: Approximation;
  os?: OutputStage;
  setOs: (fn: (s: OutputStage) => OutputStage, mode?: "drag" | "commit") => void;
  dcBlock: boolean;
  presets: HarmonicsPreset[];
  disabled: boolean;
  set: (fn: (current: Approximation) => Approximation, mode?: "drag" | "commit") => void;
  end: () => void;
  header: ReactNode;
}) {
  const stage: LayerSettings = { dc_block: dcBlock, layers: approximation.layers, output_stage: os };
  const edit: LayerEdit = (fn, mode) => set((bank) => ({
    ...bank, layers: fn({ ...stage, layers: bank.layers }).layers,
  }), mode);
  const layers = stage.layers;
  const curves = layers.flatMap((layer, index) => layer.kind === "chebyshev" ? [{ layer, index }] : []);
  const several = curves.length > 1;
  const supplyAvailable = !!os && curves.length === 1;
  const core = corePreset(presets, layers);
  const canAddCore = curves.length > 0 && !layers.some((l) => l.kind === "flux") && !!core && layers.length < 16;
  const layerChange = (index: number): ExactGroup["onChange"] => (fn) => edit((c) => withLayer(c, index, (l) => fn(l) as HarmonicsLayer));
  const off = (layer: HarmonicsLayer, index: number) => !layer.enabled && (
    <button type="button" className="btn small" disabled={disabled} title="This part is bypassed (an older setting)"
      onClick={() => edit((c) => withLayer(c, index, (l) => ({ ...l, enabled: true })))}>Turn on</button>
  );

  const parts: Part[] = [];
  const groups: ExactGroup[] = [];
  for (const [n, { layer, index }] of curves.entries()) {
    if (layer.kind !== "chebyshev") continue;
    const tag = several ? ` ${n + 1}` : "";
    const presetId = layerPresetId(layer);
    const preset = presetId ? presets.find((p) => p.id === presetId) : undefined;
    const reset = preset && layerModified(layer, presets) && (
      <button type="button" className="btn small" disabled={disabled} title={`Back to the ${preset.name} settings`}
        onClick={() => edit((c) => withLayer(c, index, (l) => resetLayer(l, presets)))}>Reset to stock</button>
    );
    parts.push(
      { key: `curve-${index}`, title: `Curve${tag}`, hint: several ? layerName(layer, presets) : undefined, action: off(layer, index) || reset,
        body: <CurveEditor index={index} layer={layer} disabled={disabled} edit={edit} end={end} /> },
      { key: `freq-${index}`, title: `Against frequency${tag}`, body: <TiltEditor index={index} layer={layer} disabled={disabled} edit={edit} end={end} /> },
      { key: `load-${index}`, title: `Under load${tag}`, body: <DynamicsEditor index={index} layer={layer} layers={layers} presets={presets} disabled={disabled} edit={edit} end={end} /> },
      { key: `clip-${index}`, title: `Clip${tag}`, body: <>
        <ClipEditor index={index} layer={layer} disabled={disabled} edit={edit} end={end} />
        <CrossoverEditor index={index} layer={layer} disabled={disabled} edit={edit} end={end} />
      </> },
    );
    const change = layerChange(index);
    groups.push(
      { title: `Curve${tag}`, value: layer, keys: ["levels_db", "drive_db", "amount", "invert_even"], onChange: change },
      { title: `Against frequency${tag}`, value: layer, keys: ["tilt"], onChange: change },
      { title: `Under load${tag}`, value: layer, keys: ["sag", "shared_supply", "bias"], onChange: change },
      { title: `Clip${tag}`, value: layer, keys: ["clip", "crossover"], onChange: change },
    );
  }
  if (os) {
    const { source_ohm: _source, ...network } = os;
    parts.push({ key: "network", title: "Output network", body: <>
      <OutputNetworkFields os={os} disabled={disabled} set={setOs} end={end} />
      {os.enabled && curves.map(({ layer, index }) => layer.kind === "chebyshev" &&
        <LoadLawEditor key={index} index={index} layer={layer} disabled={disabled} edit={edit} end={end} />)}
    </> });
    groups.push({ title: "Output network", value: network, onChange: (fn) => setOs((s) => {
      const { source_ohm, ...current } = s;
      return { ...(fn(current) as typeof current), source_ohm };
    }) });
    for (const { layer, index } of curves) {
      if (layer.kind === "chebyshev" && layer.load_law) groups.push({ title: `Load law${several ? ` ${curves.findIndex((c) => c.index === index) + 1}` : ""}`, value: layer, keys: ["load_law"], onChange: layerChange(index) });
    }
  }
  layers.forEach((layer, index) => {
    if (layer.kind === "flux") {
      parts.push({ key: `core-${index}`, title: "Transformer core", hint: layerName(layer, presets),
        action: off(layer, index) || <button type="button" className="btn small" disabled={disabled} onClick={() => edit((c) => removeLayer(c, index))}>Remove</button>,
        body: <FluxEditor index={index} layer={layer} output={os} disabled={disabled} edit={edit} end={end} /> });
      groups.push({ title: "Transformer core", value: layer, onChange: layerChange(index) });
    } else if (layer.kind === "hysteresis") {
      parts.push({ key: `tape-${index}`, title: "Tape", hint: layerName(layer, presets), action: off(layer, index),
        body: <HysteresisEditor index={index} layer={layer} disabled={disabled} edit={edit} end={end} /> });
      groups.push({ title: "Tape", value: layer, onChange: layerChange(index) });
    }
  });
  if (approximation.pp_supply) {
    const removeSupply = () => set((bank) => {
      const { pp_supply: _supply, ...rest } = bank;
      return rest;
    });
    parts.push({ key: "supply", title: "Push-pull supply",
      action: <button type="button" className="btn small" disabled={disabled} onClick={removeSupply}>Remove</button>,
      body: <HarmonicsPpSupply supply={approximation.pp_supply} disabled={disabled} apply={(pp_supply) => set((bank) => ({ ...bank, pp_supply }))} /> });
    groups.push({ title: "Push-pull supply", value: approximation.pp_supply, onChange: (fn) => set((bank) => bank.pp_supply ? { ...bank, pp_supply: fn(bank.pp_supply) as typeof bank.pp_supply } : bank) });
  }
  const adds = (canAddCore || (supplyAvailable && !approximation.pp_supply)) && (
    <div className="approx-adds">
      <span className="k">Optional parts</span>
      {canAddCore && core && <button type="button" className="btn small" disabled={disabled}
        title={`${core.name}: the output transformer's core, its distortion rising toward the bass`}
        onClick={() => edit((c) => {
          const at = Math.max(...curves.map(({ index }) => index)) + 1;
          return { ...c, layers: [...c.layers.slice(0, at), layerFromPreset(core), ...c.layers.slice(at)] };
        })}><Plus /> Transformer core</button>}
      {supplyAvailable && !approximation.pp_supply && <button type="button" className="btn small" disabled={disabled}
        title="Model a push-pull amp's power supply: the rail sags with the output current"
        onClick={() => set((bank) => ({ ...bank, pp_supply: newPpSupply() }))}><Plus /> Push-pull supply</button>}
    </div>
  );
  return (
    <div role="group" aria-label="Parametric" className="approx">
      {header}
      <div className="approx-parts">
        {parts.map((part) => (
          <section className="approx-part" key={part.key} aria-label={part.title}>
            <div className="approx-part-head">
              <h4>{part.title}</h4>
              {part.hint && <span className="hint">{part.hint}</span>}
              {part.action && <span className="approx-part-action">{part.action}</span>}
            </div>
            {part.body}
          </section>
        ))}
      </div>
      {adds}
      <div className="approx-foot">
        <ExactValues groups={groups} disabled={disabled} />
      </div>
    </div>
  );
}

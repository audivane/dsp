import { modelNotice } from "../../lib/harmonics/modelNotice";
import { Power } from "../../components/Icons";
import { RECOMMENDED_TARGET } from "../../lib/upsampling/upsamplerRecommended";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { RateTarget, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse } from "../../api/types";
import { Seg } from "../../components/Seg";
import { fmtInt, fmtMs, fmtRate, fmtRateShort } from "../../lib/format";
import { isResampling, rateRatioText, upsamplingLatencyMs } from "../../lib/summary";
import {
  MAX_PLOT_HEIGHT,
  PLOT_HEIGHT_KEYS,
  UPS_IMPULSE_DEFAULT_HEIGHT,
  UPS_IMPULSE_MIN_HEIGHT,
  UPS_TRANS_DEFAULT_HEIGHT,
  UPS_TRANS_MIN_HEIGHT,
  usePersistentHeight,
} from "../../lib/plot/plotHeight";
import { sameView, viewForCrossing, type ViewRange } from "../../lib/plot/plotView";
import { cutoffTips, fmtHzStat, fmtRipple, responsePlotTop, windowRequestFor } from "../../lib/upsampling/upsamplerPlot";
import { fallbackNowNote, perRateNote } from "../../lib/upsampling/filterDesign";
import { chosenPreviewRate, dacRates, deviceLandingNote, deviceResampleNote, landsLowerNote, isUnmeasuredRatio, viewSourceRate } from "../../lib/upsampling/upsamplerRate";
import { convertedRates, previewRates } from "../../lib/device/rates";
import { buildEnvelope, impulseFrame } from "../../lib/plot/impulsePlot";
import { store, useApp } from "../../store/store";
import { FilterControls, RateControls, type RateLive } from "./UpsamplingControls";
import { FilterCompare } from "./FilterCompare";
import type { BoxAxis, DragMode } from "../plot/ZoomPlot";
import { useCoarsePointer } from "../../lib/touch/zoomTools";
import { UpsamplingTransitionPlot, transitionFrame } from "./UpsamplingTransitionPlot";
import { UpsamplingImpulsePlot } from "./UpsamplingImpulsePlot";
import { useResponseWindow, useUpsamplingResponse } from "./upsamplingResponse";
import { PresetControl } from "../../components/PresetMenu";
import { useLayoutClass } from "../../lib/layoutClass";
import { Hint } from "../../components/Hint";
import { UpsamplingPlotSlot } from "./UpsamplingPlotSlot";
import { useLayoutHeight, withView, type PlotId } from "./plotSlot";
import { cascadeReadout, draftDiffers, isTunable, previewMatches, previewRequest, stageInputRate, type CascadeReadout } from "../../lib/upsampling/tunableCascade";

export function UpsamplingView() {
  const st = store();
  const u = useApp((s) => s.config?.chain.upsampler);
  const statusState = useApp((s) => s.status?.state);
  const rawGraphRate = useApp((s) => s.status?.graph_rate);
  const effectiveDefaultRate = useApp((s) => s.status?.effective_default_rate ?? null);
  const statusRateRatio = useApp((s) => s.status?.rate_ratio ?? null);
  const statusOutputRate = useApp((s) => s.status?.output_rate ?? null);
  const perRate = perRateNote(useApp((s) => s.status?.upsampler_rates));
  const fallbackNow = useApp((s) => s.status?.upsampler_fallback_now ?? null);
  const fallbackNowText = fallbackNowNote(fallbackNow);
  const deviceCaps = useApp((s) => s.status?.device_caps ?? null);
  const deviceRates = useMemo(() => (deviceCaps ? deviceCaps.rates.filter((c) => c.formats.length > 0).map((c) => c.rate) : null), [deviceCaps]);
  // What the engine can open the DAC at with the configured formats.
  const formats = useApp((s) => s.config?.formats);
  const dac = useMemo(() => dacRates(deviceCaps, formats ?? []), [deviceCaps, formats]);
  const activeSink = useApp((s) => s.status?.active_sink ?? null);
  // A reopen (filter length, ratio...) reports "switching" for a moment: keep
  // the last rate so the readout, plot and measurement do not jump to another
  // rate and back.
  const effectiveRates = useApp((s) => s.status?.effective_rates);
  // The engine's fallback after a DSP overload (the saved setting is kept).
  const overload = useApp((s) => s.status?.overload ?? null);
  const allowedRates = useApp((s) => s.config?.rate.allowed_rates);
  const quantum = useApp((s) => s.config?.quantum);
  const rates = useMemo(() => previewRates(effectiveRates, allowedRates), [effectiveRates, allowedRates]);
  const heldRate = useRef<number | null>(null);
  const playingRate = viewSourceRate({ state: statusState, graphRate: rawGraphRate, effectiveDefaultRate, held: heldRate.current, rates });
  if (statusState !== "switching") heldRate.current = playingRate;
  // "Preview at" is only a view: a pick that is no longer offered (the rate
  // was turned off on the Device page) falls back to following playback.
  const [pickedRate, setPickedRate] = useState<number | null>(null);
  const chosenRate = chosenPreviewRate(pickedRate, rates);
  useEffect(() => {
    if (pickedRate !== null && chosenRate === null) setPickedRate(null);
  }, [pickedRate, chosenRate]);
  const sourceRate = chosenRate ?? playingRate;
  const playingNow = statusState === "playing" && rawGraphRate ? rawGraphRate : null;
  const [recentPlayingRate, setRecentPlayingRate] = useState<number | null>(() =>
    statusState === "playing" && rawGraphRate && rawGraphRate > 0 ? rawGraphRate : null,
  );
  useEffect(() => {
    if (statusState === "playing" && rawGraphRate && rawGraphRate > 0) {
      setRecentPlayingRate(rawGraphRate);
    }
  }, [statusState, rawGraphRate]);

  const [mode, setMode] = useState<DragMode>("box");
  const [boxAxis, setBoxAxis] = useState<BoxAxis>("x");
  const [views, setViews] = useState<Record<PlotId, ViewRange | null>>({ trans: null, imp: null });
  const [selected, setSelected] = useState<number | null>(null);
  // Compact and medium: one plot slot with a switch (plotSlot.ts).
  const layout = useLayoutClass();
  const narrow = layout !== "wide";
  const compact = layout === "compact";
  const coarse = useCoarsePointer();
  const [slot, setSlot] = useState<PlotId>("trans");
  const savedTransHeight = usePersistentHeight({
    storageKey: PLOT_HEIGHT_KEYS.upsTrans,
    defaultHeight: UPS_TRANS_DEFAULT_HEIGHT,
    minHeight: UPS_TRANS_MIN_HEIGHT,
    maxHeight: MAX_PLOT_HEIGHT,
  });
  const savedImpHeight = usePersistentHeight({
    storageKey: PLOT_HEIGHT_KEYS.upsImpulse,
    defaultHeight: UPS_IMPULSE_DEFAULT_HEIGHT,
    minHeight: UPS_IMPULSE_MIN_HEIGHT,
    maxHeight: MAX_PLOT_HEIGHT,
  });
  const transHeight = useLayoutHeight(savedTransHeight, layout, "trans");
  const impHeight = useLayoutHeight(savedImpHeight, layout, "imp");

  const pipelines = useApp((s) => (s.config?.ab ? 4 : 2));
  // The engine resolves the target where it would open this device for the
  // source rate (it may cap the ratio to what the DAC plays, or not offer
  // the rate at all): at the rate playing now that is what runs.
  const engineLive = (statusState === "playing" || statusState === "ready") && activeSink !== "direct";
  // During an overload fallback the engine runs a lighter setting than this
  // one: the plots then show the saved setting, labelled as such.
  // Upsampling off: the plots preview the filter at the Recommended rate.
  const offPreview = u?.target === "off";
  const offTarget = useApp((s) => s.upsOffTarget);
  const savedU = u && offPreview ? { ...u, target: offTarget ?? RECOMMENDED_TARGET } : (u ?? null);
  // A tunable cascade: its draft is previewed before it plays, and one of
  // its stages can be shown alone (as the list designs it, at its own rates).
  const upsDraft = useApp((s) => s.upsDraft);
  const draftDesign = upsDraft?.design ?? null;
  const tunableDraft = isTunable(draftDesign) && draftDiffers(draftDesign, u?.design) ? draftDesign : null;
  const shownTunable = isTunable(draftDesign) ? draftDesign : u && !u.preset && isTunable(u.design) ? u.design : null;
  const [stageSel, setStageSel] = useState<number | null>(null);
  const stage = shownTunable && stageSel !== null && stageSel < shownTunable.stages.length ? stageSel : null;
  const preview = shownTunable ? previewRequest(shownTunable, sourceRate, stage) : null;
  const previewing = preview !== null && (tunableDraft !== null || stage !== null);
  // The measurement is keyed by the config's values (`useUpsamplingResponse`).
  const measuredU: UpsamplerConfig | null = previewing && savedU ? { ...savedU, preset: null, design: preview.design } : savedU;
  const measureStage = previewing && preview ? preview.stage : null;
  // The device's landings change with the device, its formats and the allowed rates.
  const deviceKey = deviceCaps ? `${deviceCaps.device}:${deviceCaps.rates.map((c) => c.rate).join(",")}:${(formats ?? []).join(",")}:${(allowedRates ?? []).join(",")}` : "";
  const measure = useCallback((config: UpsamplerConfig | null, rate: number, window?: ResponseWindowRequest, stage?: number | null) =>
    st.upsamplerResponse(config, rate, window, stage), [st]);
  const { response, responseKey, current, loading, err, retry, fetchWindow } = useUpsamplingResponse(measuredU, deviceKey, sourceRate, measure, measureStage);

  // A new source rate or ratio changes the axes: start from the home views.
  const frameKey = response ? `${response.source_rate}/${response.output_rate}` : "";
  useEffect(() => {
    setViews({ trans: null, imp: null });
    setSelected(null);
  }, [frameKey]);

  const frames = useMemo(() => (response ? { trans: transitionFrame(response), imp: impulseFrame(response.impulse, response.impulse_peak) } : null), [response]);
  const viewOf = (id: PlotId) => views[id] ?? frames?.[id].home ?? { x0: 0, x1: 1, y0: -150, y1: 0 };
  const transView = viewOf("trans");
  const impView = viewOf("imp");
  const envelope = useMemo(() => (response ? buildEnvelope(response.impulse) : null), [response]);

  const zoomed = (id: PlotId) => !!frames && views[id] !== null && !sameView(views[id]!, frames[id].home);
  const wanted = response && zoomed("trans") ? windowRequestFor(transView, "lin", responsePlotTop(response)) : null;
  const window = useResponseWindow(response, responseKey, !loading && current, wanted, fetchWindow);

  if (!u) return null;
  const set = (p: Partial<UpsamplerConfig>, ok?: string) => st.setUpsampler(p, ok);
  const off = u.target === "off";
  const r = response;
  const ratioOff = r ? !isResampling(r.rate_ratio) : off;
  // The plots show the filter the engine runs (the rate and ratio playing
  // now), or only a preview of the target on this device (the saved setting
  // while an overload fallback runs instead).
  const liveShown =
    r !== null && current && !previewing && !offPreview && !overload && engineLive && rawGraphRate === r.source_rate && !!statusRateRatio && statusRateRatio.up === r.rate_ratio.up && statusRateRatio.down === r.rate_ratio.down;
  const landings = r?.device_landings ?? [];
  const converted = convertedRates(landings);
  const landingNote = current && stage === null ? deviceLandingNote(landings.find((l) => l.source_rate === sourceRate), measuredU?.target ?? "off") : null;
  const applyBest = (target: RateTarget) => (offPreview ? st.setUpsOffTarget(target) : void set({ target }));
  const savedShown = overload !== null;
  const savedWhy = "not what plays now: after a DSP overload the engine runs a lighter setting until you change this one (see the notice above)";
  const previewWhy = !engineLive
    ? "the engine is not running the DSP path now"
    : rawGraphRate && rawGraphRate !== sourceRate
      ? `the engine plays ${fmtRate(rawGraphRate)} now`
      : offPreview
        ? "upsampling is off"
        : statusRateRatio
          ? `the engine runs ${rateRatioText(statusRateRatio)} now`
          : "the engine has not reported what it runs yet";
  const latMs = r ? upsamplingLatencyMs(measuredU ?? u, r.source_rate, r, r.plan ?? null, quantum) : null;
  const tips = cutoffTips(sourceRate, r && r.source_rate === sourceRate ? r : null, u.design?.kind === "windowed_sinc" ? u.design.cutoff.mode : undefined);
  const knownSourceRate = chosenRate ?? (statusState === "playing" && rawGraphRate && rawGraphRate > 0 ? rawGraphRate : recentPlayingRate);
  const readoutSourceRate = knownSourceRate ?? playingRate;
  const notes: string[] = [];
  // A selected target the DAC cannot take: one note with the reason (the
  // format) and where the engine lands, instead of the bare cap note.
  const lower = off ? null : landsLowerNote(u.target, dac, engineLive && statusOutputRate ? statusOutputRate : null);
  const devNote =
    !off && engineLive && rawGraphRate && statusRateRatio
      ? deviceResampleNote({ graphRate: rawGraphRate, outputRate: statusOutputRate ?? rawGraphRate, ratio: statusRateRatio, target: u.target, deviceRates })
      : null;
  if (devNote) notes.push(devNote);
  const live: RateLive = {
    live: !off && engineLive && !!rawGraphRate,
    graphRate: rawGraphRate ?? 0,
    outputRate: statusOutputRate ?? 0,
    ratio: statusRateRatio,
    dac,
    lower,
  };
  const setView = (id: PlotId) => (v: ViewRange) => setViews((prev) => withView(prev, id, v));
  const badge = r
    ? {
        live: liveShown,
        label: liveShown ? "Playing now" : previewing && !current ? "Last measured" : stage !== null ? `Stage ${stage + 1} alone` : previewing ? "Draft preview" : savedShown ? "Saved setting" : "Target preview",
        title: previewing && !current
          ? "The rows as they are now are not measured yet (or the engine refused them): this is the last measurement"
          : stage !== null
          ? `Stage ${stage + 1} alone: a ×2 filter from its own input rate, ${fmtRate(r.source_rate)} here; what plays is the whole list`
          : previewing
          ? "Draft preview: the rows in the editor, measured by the engine; what plays stays until you apply them"
          : liveShown
          ? "Measured from what the engine runs now, as its status reports it"
          : savedShown
            ? `Saved setting: what this setting designs for a ${fmtRate(r.source_rate)} source; ${savedWhy}`
            : `Target preview: what this setting runs for a ${fmtRate(r.source_rate)} source${landings.length > 0 ? " on this DAC" : ""}; ${previewWhy}`,
      }
    : { live: false, label: "", title: "" };
  const canReset = zoomed("trans") || zoomed("imp");
  const onCrossing = (i: number) => {
    if (!r || !frames) return;
    setSelected(i);
    setViews((prev) => withView(prev, "trans", viewForCrossing(r.crossings, i, frames.trans.limits)));
  };
  const resetAll = () => {
    setViews({ trans: null, imp: null });
    setSelected(null);
  };

  return (
    <section className="view ups-view" aria-labelledby="ups-title">
      <div className="view-head">
        <button className="pwr stage-pwr" aria-pressed={!off} aria-label="Upsampling on" title={off ? "Turn upsampling on" : "Turn upsampling off (the settings are kept)"} onClick={() => st.setUpsamplingEnabled(off)}>
          <Power />
        </button>
        <h1 id="ups-title">Upsampling</h1>
        <span className={"tag" + (off ? "" : " on")}>{off ? "Off" : "On"}</span>
        {!off && fallbackNow?.fallback && (
          <span className="tag mod" title={fallbackNowText ?? undefined}>
            {fallbackNow.fallback.action === "recommended" ? "Recommended" : "Fallback"} at {fmtRateShort(fallbackNow.source_rate)}
          </span>
        )}
        <span className="preview-at">
          <Hint className="preview-label" id="ups-preview-label" text="The source rate the readouts and plots below are shown for. Only a view: it changes nothing in the engine.">
            Preview at
          </Hint>
          {compact ? (
            <select
              className="plain preview-select"
              aria-label="Preview at source rate"
              value={sourceRate}
              onChange={(e) => {
                const rate = Number(e.target.value);
                setPickedRate(rate === playingNow ? null : rate);
              }}
            >
              {!rates.includes(sourceRate) && (
                <option value={sourceRate} disabled>
                  {fmtRateShort(sourceRate)}
                </option>
              )}
              {rates.map((rate) => {
                const to = converted.get(rate);
                return (
                  <option key={rate} value={rate}>
                    {fmtRate(rate)}
                    {rate === playingNow ? " / playing" : ""}
                    {to ? ` / converted to ${fmtRate(to)}` : ""}
                  </option>
                );
              })}
            </select>
          ) : (
          <Seg
            className="preview-seg"
            label="Preview at source rate"
            value={sourceRate}
            onChange={(rate) => setPickedRate(rate === playingNow ? null : rate)}
            options={rates.map((rate) => {
              const to = converted.get(rate);
              const title = rate === playingNow ? "Playing now" : to ? `PipeWire converts ${fmtRate(rate)} to ${fmtRate(to)} before Audivane on this DAC` : `Show the filter for a ${fmtRate(rate)} source`;
              return [rate, fmtRateShort(rate), title, false, to ? "converted" : undefined];
            })}
          />
          )}
          {playingNow !== null && sourceRate !== playingNow && (
            <button type="button" className="preview-playing" title="Follow the playing rate again" onClick={() => setPickedRate(null)}>
              Playing: {fmtRateShort(playingNow)}
            </button>
          )}
        </span>
        {loading && (
          <span className="ups-loading" role="status">
            Measuring…
          </span>
        )}
        <span className="spacer" />
        <div className="ups-head-actions">
          {u && <FilterCompare u={u} />}
          <PresetControl part="upsampling" />
        </div>
      </div>

      {!off && fallbackNowText && !overload && (
        <div className="notice warn ups-overload" role="status" title="The rate playing now plays a fallback; the other rates play your filter. Your settings are kept as they are.">
          <span>{fallbackNowText}</span>
        </div>
      )}

      {overload && (
        <div
          className="notice warn ups-overload"
          role="status"
          title="The engine measured more work than real time allows and runs a lighter setting until you change the upsampler. The settings below are what you chose; they are saved as they are."
        >
          <span>{modelNotice(overload.message)}</span>
        </div>
      )}

      <div className="panel">
        <RateControls u={u} set={set} live={live} notes={notes} allowedRates={allowedRates ?? []} pipelines={pipelines} />
        <div className="ups-sep" />
        <FilterControls
          u={u}
          set={set}
          allowedRates={allowedRates ?? []}
          measured={current ? r : null}
          tips={tips}
          readoutRate={readoutSourceRate}
          readoutAssumed={knownSourceRate === null}
          pipelines={pipelines}
          previewError={previewing ? err : null}
        />
      </div>

      {err && !isUnmeasuredRatio(err) && !(previewing && /^(?:chain\.)?(?:upsampler\.)?design\b/i.test(err)) && (
        <div className="notice warn ups-err" role="alert">
          <span>{err}</span>
          <button type="button" className="btn small" onClick={retry}>
            Retry
          </button>
        </div>
      )}

      {perRate && !off && (
        <div className="notice ups-device-note" role="status" title="The engine admits a filter that fits the source rate playing and builds a lighter one, before it opens, at the rates over the CPU budget (or where it overloaded). Back at a rate it fits, this filter runs again.">
          <span>{perRate}</span>
        </div>
      )}

      {landingNote && (
        <div className="notice ups-device-note" role="status">
          <span>{landingNote.text}</span>
          {landingNote.best && (
            <>
              <span className="hint">{landingNote.best.text}</span>
              <button type="button" className="btn small" title="Highest rate the DAC plays, crossing to the other rate family when that plays higher" onClick={() => applyBest(landingNote.best!.target)}>
                Use Best for DAC
              </button>
            </>
          )}
        </div>
      )}

      {shownTunable && !off && (
        <div className="tc-show">
          <Hint className="tc-show-k" text="The response and impulse of the whole list, or of one stage alone">
            Show
          </Hint>
          <Seg<number>
            label="Show the response of"
            value={stage ?? -1}
            onChange={(v) => setStageSel(v < 0 ? null : v)}
            options={[
              [-1, "Combined", "The whole list, as it plays"],
              ...shownTunable.stages.map((_, i): [number, string, string] => [i, `Stage ${i + 1}`, `Stage ${i + 1} alone, as the list designs it, measured as a ×2 filter from its own input rate (${fmtRate(stageInputRate(sourceRate, i))})`]),
            ]}
          />
        </div>
      )}

      {r && frames && !landingNote?.converted && (
        <>
          <div className={"ups-plots" + (current ? "" : " stale")} aria-busy={!current}>
            {narrow ? (
              <UpsamplingPlotSlot
                slot={slot}
                onSlot={setSlot}
                compact={compact}
                grip={!coarse}
                r={r}
                badge={badge}
                mode={mode}
                boxAxis={boxAxis}
                setMode={setMode}
                setBoxAxis={setBoxAxis}
                canReset={canReset}
                onReset={resetAll}
                trans={{ window, frame: frames.trans, view: transView, height: transHeight, selected, onView: setView("trans"), onCrossing }}
                imp={{ envelope, frame: frames.imp, view: impView, height: impHeight, onView: setView("imp") }}
              />
            ) : (
              <>
                <UpsamplingTransitionPlot
                  r={r}
                  window={window}
                  frame={frames.trans}
                  view={transView}
                  height={transHeight}
                  mode={mode}
                  boxAxis={boxAxis}
                  badge={badge}
                  selected={selected}
                  canReset={canReset}
                  onView={setView("trans")}
                  onCrossing={onCrossing}
                  onReset={resetAll}
                  setMode={setMode}
                  setBoxAxis={setBoxAxis}
                />
                <UpsamplingImpulsePlot
                  r={r}
                  envelope={envelope}
                  frame={frames.imp}
                  view={impView}
                  height={impHeight}
                  mode={mode}
                  boxAxis={boxAxis}
                  onView={setView("imp")}
                />
              </>
            )}
          </div>

          {compact ? (
            <>
            <details className="ups-fold ups-stats-fold">
              <summary>
                <span className="ups-fold-title">Statistics</span>
                <span className="ups-stats-key">{ratioOff ? "Off" : `${r.stopband_atten_db.toFixed(1)} dB atten.`} / {latMs === null ? "-" : fmtMs(latMs)}</span>
              </summary>
              <FilterFacts r={r} ratioOff={ratioOff} latMs={latMs} tip={liveShown ? "Measured" : savedShown ? "Saved setting" : "Target preview"} />
              {shownTunable && stage === null && current && preview && previewMatches(r, preview) && <TunableFacts readout={cascadeReadout(r)} part="facts" />}
            </details>
            {shownTunable && stage === null && current && preview && previewMatches(r, preview) && <TunableFacts readout={cascadeReadout(r)} part="warning" />}
          </>
          ) : (
            <>
              <FilterFacts r={r} ratioOff={ratioOff} latMs={latMs} tip={liveShown ? "Measured" : savedShown ? "Saved setting" : "Target preview"} />
              {shownTunable && stage === null && current && preview && previewMatches(r, preview) && <TunableFacts readout={cascadeReadout(r)} />}
            </>
          )}

          <p className="ups-caption">Measured with a full-scale impulse through the engine&apos;s own filter.</p>
          {r.design?.kind === "block_fft" && (
            <p
              className="ups-caption"
              title="Block FFT is not time-invariant: these curves are its response to an impulse at the start of a block, so they show how much it changes across a block, not how a steady tone images. Its brick wall sits at the source Nyquist, so the stopband starts a tenth above it, where the images are."
            >
              Block FFT: response at one block position. A steady tone&apos;s images come out far lower.
            </p>
          )}
        </>
      )}
      {err && isUnmeasuredRatio(err) && (
        <p className="ups-unmeasured" role="status">
          {err}
        </p>
      )}
    </section>
  );
}

/** The measured filter's statistics. */
function FilterFacts({ r, ratioOff, latMs, tip }: { r: UpsamplerResponse; ratioOff: boolean; latMs: number | null; tip: string }) {
  return (
    <div className="facts ups-facts" aria-label="Measured filter statistics">
      <div className="fact">
        <div className="k">Output rate</div>
        <div className="v">{ratioOff ? `Off / ${fmtRate(r.output_rate)}` : `${rateRatioText(r.rate_ratio)} / ${fmtRate(r.output_rate)}`}</div>
      </div>
      <div className="fact" title="Largest minus smallest level below 90% of the source Nyquist">
        <div className="k">Passband ripple</div>
        <div className="v">{ratioOff ? "0 dB" : fmtRipple(r.passband_ripple_db)}</div>
      </div>
      <div className="fact" title="From here to the output Nyquist the response stays at or below the stopband attenuation">
        <div className="k">Stopband from</div>
        <div className="v">{ratioOff ? "-" : `${fmtHzStat(r.stopband_start_hz, 1)} Hz`}</div>
      </div>
      <div className="fact" title="Worst level from the stopband start to the output Nyquist">
        <div className="k">Stopband atten.</div>
        <div className="v">{ratioOff ? "-" : `${r.stopband_atten_db.toFixed(1)} dB`}</div>
      </div>
      <div className="fact" title={`${tip}: ${fmtInt(r.latency_samples)} samples at ${fmtRate(r.output_rate)}`}>
        <div className="k">Latency</div>
        <div className="v">{latMs === null ? "-" : fmtMs(latMs)}</div>
      </div>
    </div>
  );
}

/** What the engine says about a designed tunable list as a whole (its `plan.tunable`). */
function TunableFacts({ readout: t, part }: { readout: CascadeReadout | null; part?: "facts" | "warning" }) {
  if (!t) return null;
  return (
    <>
      {part !== "warning" && <div className="facts ups-facts tc-facts" aria-label="Tunable cascade readouts">
        <div className="fact" title="The weakest depth the adjustable rows ask for, and the row that asks it">
          <div className="k">Depth asked</div>
          <div className="v">{t.requested ? `${fmtTrim(t.requested.db)} dB / stage ${t.requested.stage + 1}` : "Fixed rows"}</div>
        </div>
        <div className={"fact" + (t.short ? " warn" : "")} title="The shallowest image from the source Nyquist to the output Nyquist, as the engine designed the list, and the stage whose stopband limits it">
          <div className="k">Worst image</div>
          <div className="v">{`−${t.image.db.toFixed(1)} dB at ${fmtKhz(t.image.hz)} / stage ${t.image.stage + 1}`}</div>
        </div>
        <div className="fact" title="Largest deviation from 0 dB through the lowest passband end of the rows; the row with that end limits the band">
          <div className="k">Passband to {fmtKhz(t.pass.edgeHz)}</div>
          <div className="v">{`${fmtRipple(t.pass.db)} / stage ${t.pass.stage + 1}`}</div>
        </div>
        <div className="fact" title="The highest peak a full-scale input can reach through the whole list (its bounded-input peak)">
          <div className="k">Peak bound</div>
          <div className="v">{`${t.boundedPeakDb >= 0 ? "+" : "−"}${Math.abs(t.boundedPeakDb).toFixed(2)} dB`}</div>
        </div>
        <div className="fact" title="The delay the engine adds for the whole list, filters and buffering">
          <div className="k">Delay</div>
          <div className="v">{fmtMs(t.delayMs)}</div>
        </div>
      </div>}
      {part !== "facts" && t.imageWarning && (
        <div className="notice warn tc-image-warn" role="status">
          <span>{t.imageWarning}</span>
        </div>
      )}
    </>
  );
}

const fmtTrim = (v: number) => String(Number(v.toFixed(2)));
const fmtKhz = (hz: number) => `${Number((hz / 1000).toFixed(2))} kHz`;

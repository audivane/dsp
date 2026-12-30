/** The harmonics page: assembles the circuit, layers, analysis and graphs. */

import { ReportEditor, type EditorState } from "./EditorPending";
import { editorComparisonKey } from "./editorComparison";
import { CustomDemand } from "./custom/CustomDemand";
import { Hint } from "../../components/Hint";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { HarmonicsConfig, HarmonicsSystem } from "../../api/types";
import { CompareButton, InlineError, MissingNotice, useStageMissing } from "../../components/StageParts";
import { ChevronDown, Power } from "../../components/Icons";
import { PresetControl } from "../../components/PresetMenu";
import { fmtDb, fmtRate } from "../../lib/format";
import { cpuProjectionWarning } from "../../lib/cpuProjection";
import { deepEqual } from "../../lib/chain";
import { clipPointText, loadCalibrationText, upstreamLimited, volumePosition } from "../../lib/harmonics/signalPath";
import { configFromSystem, defaultHarmonics, harmonicsDeviceName, harmonicsOn, loadsOf, rememberedLoads, rememberLoads, stageModified, stageSystem } from "../../lib/effects";
import { blankHarmonics, pathFromConfig, type HarmonicsPath } from "../../lib/harmonics/harmonicsDevices";
import { coverageWith } from "../../lib/harmonics/listen";
import { HARM_PLOT_DEFAULT_HEIGHT, HARM_PLOT_HEIGHT_KEY, HARM_PLOT_MAX_HEIGHT, HARM_PLOT_MIN_HEIGHT, loadHarmUnit, saveHarmUnit, type HarmUnit } from "../../lib/harmonics/harmonicsPlot";
import { liveHistory } from "../../lib/harmonics/harmonicsLive";
import { usePersistentHeight, type PersistentHeightState } from "../../lib/plot/plotHeight";
import { store, useApp } from "../../store/store";
import { SignalPath, type Sel } from "./HarmonicsSignalPath";
import { useDacHeadroom } from "../../components/useLimiterMeter";
import { usePlacement } from "./HarmonicsPlacement";
import type { Edit } from "./HarmonicsEdit";
import { AnalysisPanel } from "./HarmonicsAnalysis";
import { SystemPicker } from "./HarmonicsPickers";
import { shownFrame, useHarmonicsLive } from "../../lib/harmonics/useHarmonicsLive";
import { useLiveGraphs } from "./HarmonicsLiveGraphs";
import { LiveHistoryChart } from "./HarmonicsLiveHistory";
import { LiveSpectrum } from "./HarmonicsLiveSpectrum";
import { HISTORY_DEFAULT_HEIGHT, HISTORY_HEIGHT_KEY, HISTORY_MIN_HEIGHT, LIVE_DEFAULT_HEIGHT, LIVE_HEIGHT_KEY, MovedNote, NarrowGraph, OnTopButton, PrimarySlot, SPECTRUM_DEFAULT_HEIGHT, SPECTRUM_HEIGHT_KEY, UnitSeg, loadNarrowGraph, loadPrimary, narrowGraphHeight, savePrimary, saveNarrowGraph, type GraphId } from "./HarmonicsPageLayout";
import { useLayoutClass } from "../../lib/layoutClass";
import { PlotResize } from "./HarmonicsPlots";
import { useMusicFollow, useReadout } from "./HarmonicsReadout";
import { SpectrumSection, useSpectrumState } from "./HarmonicsSpectrumPlot";
import { FreqSection, LevelSection } from "./HarmonicsSweepSections";

export function HarmonicsView() {
  const st = store();
  const layout = useLayoutClass();
  const narrow = layout !== "wide";
  const installed = useApp((s) => s.config?.chain.harmonics);
  const systems = useApp((s) => s.harmonicsSystems);
  // Save committed listener loads only. A rejected import or a system's own
  // carried load (e.g. a headphone amp's built-in load) must not replace one.
  useEffect(() => {
    if (!installed) return;
    const carried = installed.system ? systems?.find((s) => s.id === installed.system && s.carries_load) : undefined;
    if (carried && deepEqual(loadsOf(installed), loadsOf(carried.config))) return;
    rememberLoads(loadsOf(installed, rememberedLoads()));
  }, [installed, systems]);
  const draft = useApp((s) => s.stageDrafts.harmonics);
  const presets = useApp((s) => s.harmonicsPresets);
  const circuitPresets = useApp((s) => s.harmonicsCircuitPresets) ?? [];
  const missing = useStageMissing("harmonics");
  const cfg = st.stage("harmonics");
  const on = harmonicsOn(cfg);
  const cpuWarning = useApp((s) => cpuProjectionWarning(s.status));
  const loadHeld = useApp((s) => s.status?.load_calibration_held_generation !== undefined);
  const shown: HarmonicsConfig = cfg ?? defaultHarmonics();
  const path = pathFromConfig(shown);
  const origin = useApp((s) => s.harmonicsEditorOrigin);
  const [pickingSystem, setPickingSystem] = useState<HarmonicsSystem | true | null>(null);
  useEffect(() => {
    void st.loadHarmonicsPresets().catch(() => undefined);
    void st.loadHarmonicsSystems().catch(() => undefined);
    void st.loadHarmonicsCircuitPresets().catch(() => undefined);
  }, [st]);
  const sweepFreq = useApp((a) => a.harmGraph.sweepFreq);
  const sweepLevel = useApp((a) => a.harmGraph.sweepLevel);
  const setSweepFreq = (f: number) => st.setHarmGraph({ sweepFreq: f });
  const setSweepLevel = (l: number) => st.setHarmGraph({ sweepLevel: l });
  const { readout, error, updating, conditions, sameProbe } = useReadout(shown, missing, sweepFreq, sweepLevel);
  const [unit, setUnitState] = useState<HarmUnit>(loadHarmUnit);
  const setUnit = (u: HarmUnit) => {
    setUnitState(u);
    saveHarmUnit(u);
  };

  const edit: Edit = (fn, mode = "commit") => st.editStage("harmonics", (c) => fn(c ?? { ...defaultHarmonics(), enabled: false }), mode);
  const end = () => st.endStageDrag("harmonics");
  const list = presets ?? [];
  const asOn = useMemo(() => ({ ...shown, enabled: true }), [shown]);
  const spec = useSpectrumState(asOn, list, circuitPresets, missing);
  // A blind test, run here or by another client: the live view, its marks and other live cues pause (they would give the side away).
  const blind = useApp((a) => a.blindRun?.phase === "running" || !!a.status?.ab?.blind);
  const live = useHarmonicsLive(!missing && !blind);
  const nowFrame = !blind && live.frame?.state === "playing" ? live.frame : null;
  const liveFrame = shownFrame(live, blind);
  const livePlaying = liveFrame?.state === "playing" ? liveFrame : null;
  const liveG = useLiveGraphs();
  const follow = useMusicFollow(blind ? null : live.frame, blind, updating);
  const followSpec = useApp((a) => a.harmGraph.followSpec);
  const followLevel = useApp((a) => a.harmGraph.followLevel);
  const followFreq = useApp((a) => a.harmGraph.followFreq);
  const plotH = usePersistentHeight({ storageKey: HARM_PLOT_HEIGHT_KEY, defaultHeight: HARM_PLOT_DEFAULT_HEIGHT, minHeight: HARM_PLOT_MIN_HEIGHT, maxHeight: HARM_PLOT_MAX_HEIGHT });
  // The other graphs' heights in the column, each its own (the slot on top has one of its own).
  const liveH = usePersistentHeight({ storageKey: LIVE_HEIGHT_KEY, defaultHeight: LIVE_DEFAULT_HEIGHT, minHeight: HARM_PLOT_MIN_HEIGHT, maxHeight: HARM_PLOT_MAX_HEIGHT });
  const historyH = usePersistentHeight({ storageKey: HISTORY_HEIGHT_KEY, defaultHeight: HISTORY_DEFAULT_HEIGHT, minHeight: HISTORY_MIN_HEIGHT, maxHeight: HARM_PLOT_MAX_HEIGHT });
  const specH = usePersistentHeight({ storageKey: SPECTRUM_HEIGHT_KEY, defaultHeight: SPECTRUM_DEFAULT_HEIGHT, minHeight: HARM_PLOT_MIN_HEIGHT, maxHeight: HARM_PLOT_MAX_HEIGHT });
  const inCol = (size: PersistentHeightState, fallback: number, label: string) => ({ height: size.height ?? fallback, resize: <PlotResize size={size} label={label} /> });
  const [primary, setPrimaryState] = useState<GraphId | null>(loadPrimary);
  const setPrimary = (id: GraphId | null) => {
    setPrimaryState(id);
    savePrimary(id);
  };
  const unitSeg = <UnitSeg unit={unit} setUnit={setUnit} />;
  // Compact and medium: one graph at a time, at a fixed height, picked on its own (the desktop's slot and heights stay as they are).
  const [narrowGraph, setNarrowGraphState] = useState<GraphId>(loadNarrowGraph);
  const setNarrowGraph = (id: GraphId) => {
    setNarrowGraphState(id);
    saveNarrowGraph(id);
  };
  /**
   * One graph, in the column (`slot` undefined: its own height and resize,
   * a button to put it on top) or in the slot on top (the slot's height and
   * resize handle). Its state lives here or in the store, so it carries over.
   */
  const graph = (id: GraphId, slot?: { height: number; resize: ReactNode; narrow?: boolean }): ReactNode => {
    const head = slot ? undefined : <OnTopButton id={id} onClick={() => setPrimary(id)} />;
    const sweeps = () => slot ?? inCol(plotH, HARM_PLOT_DEFAULT_HEIGHT, "Resize the harmonics sweeps' height");
    switch (id) {
      case "live": {
        const { height, resize } = slot ?? inCol(liveH, LIVE_DEFAULT_HEIGHT, "Resize the live spectrum's height");
        return <LiveSpectrum frame={liveFrame} g={liveG} height={height} resize={resize} head={head} />;
      }
      case "history": {
        const { height, resize } = slot ?? inCol(historyH, HISTORY_DEFAULT_HEIGHT, "Resize the history's height");
        return <LiveHistoryChart frame={liveFrame} version={live.version} g={liveG} height={height} resize={resize} head={head} onTop={!!slot} narrow={!!slot?.narrow} />;
      }
      case "spectrum": {
        const { height, resize } = slot ?? inCol(specH, SPECTRUM_DEFAULT_HEIGHT, "Resize the distortion spectrum's height");
        return (
          <SpectrumSection
            s={spec}
            unit={unit}
            height={height}
            resize={resize}
            head={head}
            follow={{ mode: followSpec, status: follow, set: (m) => st.setHarmGraph({ followSpec: m }) }}
          />
        );
      }
      case "level":
        return <LevelSection readout={readout} sweepFreq={sweepFreq} setSweepFreq={setSweepFreq} unit={unit} {...sweeps()} head={head} now={nowFrame} follow={{ on: followLevel, status: follow, set: (v) => st.setHarmGraph({ followLevel: v }) }} />;
      case "freq":
        return <FreqSection readout={readout} sweepLevel={sweepLevel} setSweepLevel={setSweepLevel} unit={unit} {...sweeps()} head={head} now={nowFrame} follow={{ on: followFreq, status: follow, set: (v) => st.setHarmGraph({ followFreq: v }) }} />;
    }
  };
  /** A graph in the column, in its card, or a one-line note while it is on top. */
  const inColumn = (id: GraphId): ReactNode => {
    if (primary === id) return <MovedNote id={id} onBack={() => setPrimary(null)} />;
    const node = graph(id);
    return node ? <div className="harm-card">{node}</div> : null;
  };
  /** What the slot shows when its graph has nothing to draw yet. */
  const slotEmpty = (id: GraphId): string | null => {
    if (id === "live" || id === "history") {
      if (blind) return "Hidden during the blind test: a live readout would give the side away.";
      if (id === "live" && !livePlaying && !liveG.last.current) return "Nothing has played since the page opened.";
      if (id === "history" && !liveFrame && liveHistory.points.length === 0) return "Nothing has played since the page opened.";
      return null;
    }
    if (id === "spectrum") return null;
    return null;
  };

  const [editorVersion, setEditorVersion] = useState(0);
  // Counts system loads and resets at once (not on the next render), so a device gesture still settling sees the replacement.
  const generation = useRef(0);
  const loadSystem = (s: HarmonicsSystem | null) => {
    generation.current += 1;
    // A system fills Recording to the power amp; the listener's load of its jack level stays unless the system carries its own.
    edit((c) => {
      if (!s) return blankHarmonics(c.enabled);
      const loads = loadsOf(c, rememberedLoads());
      rememberLoads(loads);
      return configFromSystem(s, s.config.enabled, loads);
    });
    st.set({ harmonicsEditorOrigin: s ? { config: s.config, system: s, deviceIds: {} } : null });
    setEditorVersion((v) => v + 1);
    setPickingSystem(null);
  };
  const matchedSystem = stageSystem(shown, systems);
  // The system the config was loaded from (the config names it), else the one it was opened from or matches.
  const named = shown.system ? systems?.find((s) => s.id === shown.system) : undefined;
  const system = named ?? (origin ? origin.system ?? stageSystem(origin.config, systems) : matchedSystem);
  useEffect(() => {
    if (matchedSystem && st.getState().harmonicsEditorOrigin === undefined) {
      st.set({ harmonicsEditorOrigin: { config: matchedSystem.config, system: matchedSystem, deviceIds: {} } });
    }
  }, [matchedSystem, st]);
  const systemChanged = system ? stageModified(shown, system) : false;
  const deviceCount = path?.devices.length ?? 0;
  const hasSettings = stageModified(shown, { id: "", name: "", gear: "", sound: "", config: blankHarmonics(shown.enabled) });
  const sel = useSelection(path);
  const { learned } = useDacHeadroom();
  // Main as shown (a draft while a write is on its way); a refused write falls back to the engine's level.
  useApp((s) => s.volumeDraft);
  useApp((s) => s.status?.volume);
  useApp((s) => s.volumeFresh);
  const mainView = st.volumeView();
  const main = { db: mainView?.level.volume_db ?? null, pending: !!mainView && !("instance" in mainView.from) };
  const placement = usePlacement({
    stage: shown,
    latest: () => st.stage("harmonics") ?? { ...defaultHarmonics(), enabled: false },
    edit,
    main,
    coverage: (harmonics) => {
      const s = st.getState();
      // Without a status A/B could be on or off: no claim.
      if (!s.status) return null;
      return coverageWith(s.config?.chain, s.config?.ab, !!s.status.ab?.enabled, harmonics);
    },
    learnedDb: blind ? 0 : learned,
    nameOf: (device) => harmonicsDeviceName(device, list, circuitPresets),
  });
  const position = volumePosition(shown);
  const custom = path?.devices.some((d) => d.kind === "amplifier" && d.active_model === "circuit" && d.circuit?.model.kind === "custom");
  const [editor, setEditor] = useState<EditorState | null>(null);
  const fresh = !updating && !error && !readout?.stale && !loadHeld && draft === undefined;
  const probeReady = sameProbe && !error && !readout?.stale && !loadHeld && draft === undefined;
  const clipDb = probeReady ? readout?.amp_clip_db : undefined;
  const probe = probeReady && !blind ? readout?.clip_probe : undefined;
  const measured = probe ? probe.status === "crossing" || probe.status === "no_crossing" : clipDb != null;
  const clip = clipPointText(clipDb, position, probe);
  const probeInfo = probe ? `${probe.channels === 2 ? "Stereo" : probe.channels + " ch"} at ${fmtRate(probe.rate_hz)}` : "";
  const clipHint = `The knob position where a full-scale test tone reaches 0.5 dB of compression, including the gain switch. ${probeInfo}`;
  const deviceLabel = (id: string) => {
    const device = path?.devices.find(d => d.id === id);
    return device ? harmonicsDeviceName(device, list, circuitPresets) : id;
  };
  // Side A's output calibration for the load in use (the page edits chain A).
  const loadCal = useApp((s) => loadCalibrationText(s.status?.load_calibration?.[0]));
  const level = readout?.level_failure ? "Unavailable" : readout ? `${fmtDb(readout.level_vs_off_db, 1)} dB` : "-";
  return (
    <section className="view harm-view" aria-labelledby="harm-title">
      <div className="view-head harm-head">
        {!missing && (
          <button className="pwr stage-pwr" aria-pressed={on} aria-label="Circuit Lab on" title={on ? "Turn Circuit Lab off" : "Turn Circuit Lab on"} onClick={() => st.setStageEnabled("harmonics", !on)}>
            <Power />
          </button>
        )}
        <h1 id="harm-title">Circuit Lab</h1>
        <span className={"tag" + (on ? " on" : "")}>{on ? "On" : "Off"}</span>
        <button type="button" className="btn sys-btn" disabled={missing} aria-expanded={!!pickingSystem} title={system ? `${system.gear}\n${system.sound}` : "Load a system preset: it fills Recording to the power amp, your load stays."}
          onClick={() => setPickingSystem(pickingSystem ? null : true)}>
          <span className="k">System</span>
          <span className="name">{system ? system.name : "Custom"}</span>
          {systemChanged && <span className="edited">edited</span>}
          <ChevronDown />
        </button>
        {systemChanged && system && (
          <button type="button" className="btn small" disabled={missing} title={`Restore the ${system.name} devices and settings (your load stays)`} onClick={() => setPickingSystem(system)}>
            Reset to system
          </button>
        )}
        {!missing && <CompareButton stage="harmonics" />}
        <div className="readouts">
          <div className="ro" title={"Small-signal level of this path against Circuit Lab off, with the volume taken out: what A/B level matching counts." +
            (loadCal ? " The load calibration is the gain at the path's end that keeps the system at unity on your load, measured in the background when the system, the load or the rate changes." : "")}>
            <Hint className="k" name="About Level vs Circuit Lab off" text={"Small-signal level of this path against Circuit Lab off, with the volume taken out: what A/B level matching counts." +
              (loadCal ? " The load calibration is the gain at the path's end that keeps the system at unity on your load, measured in the background when the system, the load or the rate changes." : "")}>Level vs bypass</Hint><span className="v">{level}</span>{loadCal && <span className="s">{loadCal}</span>}
          </div>
          <div className="ro ro-clip" title={clipHint}>
            <Hint className="k" name="About Clip point" text={clipHint}>Clip point</Hint><span className={"v" + (/\d/.test(clip.value) ? "" : " txt")}>{clip.value}</span><span className="s">{clip.sub}</span>
          </div>
        </div>
        <PresetControl part="harmonics" />
      </div>
      {missing && <MissingNotice id="harmonics" />}
      {!blind && cpuWarning && !custom && <div className="stage-note" role="status">{cpuWarning}</div>}
      {upstreamLimited(probe) && <div className="stage-note" role="status">
        {probe?.upstream_device ? deviceLabel(probe.upstream_device) : "The signal"} compresses before the volume control.
        {probe?.upstream_compression_db != null && ` The path loses up to ${fmtDb(probe.upstream_compression_db, 2, false)} dB at full input.`}
        {" "}Reduce drive before that point or move the volume earlier.
      </div>}
      {on && path && !missing && !blind && (
        <CustomDemand path={path} stage={shown} pending={draft !== undefined || main.pending}
          />
      )}
      {pickingSystem && <SystemPicker systems={systems ?? []} presets={list} loading={systems === null} deviceCount={deviceCount} hasSettings={hasSettings} initialSystem={pickingSystem === true ? null : pickingSystem} onPick={loadSystem} onCancel={() => setPickingSystem(null)} />}
      {path ? (
        <ReportEditor.Provider value={setEditor}>
          <SignalPath key={editorVersion} placement={placement} stage={shown} path={path} origin={origin}
            reidentify={(original, id) => {
              const latest = st.getState().harmonicsEditorOrigin;
              if (latest) st.set({ harmonicsEditorOrigin: { ...latest, deviceIds: { ...latest.deviceIds, [original]: id } } });
            }}
            presets={presets} circuitPresets={circuitPresets}
            solverRateHz={on && probeReady ? readout?.solver_rate_hz : undefined}
            disabled={missing} edit={edit} end={end} sel={sel.value} setSel={sel.set}
            systemName={system ? system.name : "Custom"} edited={systemChanged}
            clip={clip} probeInfo={probeInfo} measurements={probe?.devices}
            firstCompression={probe?.first_compression_device && deviceLabel(probe.first_compression_device)}
            fromDb={probeReady ? readout?.amp_protection_db : undefined} measured={measured} generation={generation}
            layout={layout} />
        </ReportEditor.Provider>
      ) : (
        <div className="panel">
          <p className="stage-note">The editor supports a single chain with one source, one volume and one output load. Crossovers and parallel outputs are unavailable.</p>
          <InlineError slot="harmonics" />
        </div>
      )}
      {primary && !missing && !narrow && (
        <PrimarySlot id={primary} onPick={setPrimary} unitSeg={primary === "spectrum" || primary === "level" || primary === "freq" ? unitSeg : null}>
          {(height, resize) => {
            const empty = slotEmpty(primary);
            return empty ? <p className="stage-note">{empty}</p> : graph(primary, { height, resize });
          }}
        </PrimarySlot>
      )}
      <div role="status" hidden={!loadHeld}>
        {loadHeld && <p className="stage-note">The current path is still playing. The new load fades in once measured.</p>}
      </div>
      <div className="harm-below">
        <AnalysisPanel
          baselineKey={editor && !blind && !missing ? editorComparisonKey(shown, editor.id, conditions) : undefined}
          baselineFresh={fresh && !main.pending && !!editor && !editor.pending}
          readout={readout}
          error={error}
          on={on}
          config={shown}
          presets={list}
          unit={unit}
          unitSeg={unitSeg}
          live={missing ? null : live}
          blind={blind}
          liveSpectrum={missing || blind || narrow ? null : inColumn("live")}
          history={missing || blind || narrow ? null : inColumn("history")}
          spectrum={missing || narrow ? null : inColumn("spectrum")}
          level={missing || narrow ? null : inColumn("level")}
          freq={missing || narrow ? null : inColumn("freq")}
          graph={missing || !narrow ? null : (
            <NarrowGraph id={narrowGraph} onPick={setNarrowGraph} unitSeg={narrowGraph === "spectrum" || narrowGraph === "level" || narrowGraph === "freq" ? unitSeg : null}>
              {slotEmpty(narrowGraph) !== null ? <p className="stage-note">{slotEmpty(narrowGraph)}</p>
                : graph(narrowGraph, { height: narrowGraphHeight(narrowGraph, typeof window === "undefined" ? 800 : window.innerHeight), resize: null, narrow: true })}
            </NarrowGraph>
          )}
        />
      </div>
    </section>
  );
}

/** The selected slot: the amp by default, falling back to it when the selected device goes away. */
function useSelection(path: HarmonicsPath | undefined): { value: Sel; set: (s: Sel) => void } {
  const [value, set] = useState<Sel | null>(null);
  const ids = path?.devices.map((d) => d.id) ?? [];
  const valid = value !== null && (!value.startsWith("dev:") || ids.includes(value.slice(4)));
  if (valid) return { value, set };
  const amp = path ? [...path.devices].reverse().find((d) => d.kind === "amplifier" && d.output.level === "speaker") ?? path.devices.at(-1) : undefined;
  return { value: amp?.id ? `dev:${amp.id}` : "source", set };
}

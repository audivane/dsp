import { useEffect, useState, type CSSProperties } from "react";
import type { StemName, StemsLayout, StemsModelInfo, StemsPrecision, StemsStatus } from "../../api/types";
import { Close } from "../../components/Icons";
import { Hint } from "../../components/Hint";
import { Seg } from "../../components/Seg";
import { StageHead } from "../../components/StageParts";
import { StemsModelMenu } from "./StemsModelMenu";
import {
  PRECISION_LABEL,
  PRECISION_TITLE,
  STEM_COLOR,
  STEM_LABEL,
  bank,
  control,
  defaultModel,
  dynamicsChip,
  dynamicsSummary,
  engineText,
  eqChip,
  layoutStems,
  modelPatch,
  remedy,
  residualOf,
  soloHolds,
  stateText,
  stereoChip,
  stereoSummary,
} from "../../lib/stems";
import { store, useApp } from "../../store/store";
import { StemEditor } from "./StemEditor";
import { StemStrip, type StemTab } from "./StemStrip";

const INTRO =
  "Splits the music into stems and remixes them before every other stage, for all outputs and both A/B sides. Adds a short fixed delay, about one audio block plus a few milliseconds, that players aware of it compensate for. Runs on this computer.";
const DIRECT_TITLE = "Audivane Direct plays bit-perfect, without the DSP: no stems there.";
const SIX_TITLE = "Drums, bass, vocals, guitar, piano and Other. More CPU.";
const RESIDUAL_TITLE = "What no stem carries: sound above the model's band and separation leftovers. Mute it with other stems to hear only the unmuted stems.";

/** How the daemon's crash-marker reason starts (the model was in use when the engine stopped). */
const CRASHED = "Audivane stopped unexpectedly";

const CHIP_SHORT: Record<StemsStatus["state"], string> = {
  off: "Off",
  loading: "Loading",
  warming: "Starting",
  active: "Active",
  fallback: "Catching up",
  overloaded: "Stopped",
  error: "Error",
  idle: "Waiting",
};
const CHIP_TONE: Record<StemsStatus["state"], string> = {
  off: "off",
  loading: "busy",
  warming: "busy",
  active: "ok",
  fallback: "warn",
  overloaded: "bad",
  error: "bad",
  idle: "idle",
};

/**
 * Stems as a mixer console: the model and how it runs across the top, one
 * channel strip per stem (and the residual) across the width, and the
 * selected strip's Stereo, EQ and Dynamics below.
 */
export function StemsView() {
  const st = store();
  useApp((s) => s.config?.stems);
  useApp((s) => s.stemsDraft);
  const status = useApp((s) => s.status?.stems ?? null);
  const models = useApp((s) => s.stemsModels);
  const error = useApp((s) => s.stemsError);
  const hasConfig = useApp((s) => s.config !== null);
  const direct = useApp((s) => s.status?.active_sink === "direct");
  const importDone = status?.import?.state === "done" ? status.import.id : null;
  const cfg = st.stemsConfig();
  const model = models?.find((m) => m.id === cfg.model) ?? null;
  useEffect(() => {
    void st.loadStemsModels();
  }, [st, importDone]);
  const [picked, setPicked] = useState<StemName>("vocals");
  const [tab, setTab] = useState<StemTab>("eq");

  const disabled = !hasConfig;
  const tensor = model?.stage1 === "r48" || model?.stage1 === "r45";
  const on = cfg.enabled;
  const help = remedy(status, models);
  const stems = layoutStems(cfg.layout);
  const selected = stems.includes(picked) ? picked : stems[0];
  const soloState = useApp((s) => s.stemsSolo);
  const solo = soloHolds(cfg, soloState) ? soloState.stems : null;

  const power = () => {
    if (!on && !cfg.model) {
      // Enabling needs a model: the first installed one, else an import.
      if (!models) return;
      const first = defaultModel(models);
      if (first) st.editStems({ enabled: true, ...modelPatch(models, first.id, cfg.layout) });
      else void st.importStemsModel();
      return;
    }
    st.editStems({ enabled: !on });
  };
  const open = (stem: StemName, t?: StemTab) => {
    setPicked(stem);
    if (t) setTab(t);
  };

  return (
    <section className="view stems-view" aria-labelledby="stems-title">
      <StageHead id="stems-title" title="Stems" on={on} onPower={disabled || (!on && !cfg.model && !models) ? undefined : power} powerTitle={INTRO} />
      {direct && (
        <div className="notice" title={DIRECT_TITLE}>
          No stems on Audivane Direct
        </div>
      )}
      <div className="panel stems-bar">
        <div className="stems-bar-group model">
          <Hint as="label" className="stems-bar-k" htmlFor="stems-model" text={INTRO} name="About Stems">
            Model
          </Hint>
          <StemsModelMenu models={models} selected={cfg.model ?? null} disabled={disabled} />
        </div>
        <div className="stems-bar-group">
          <span className="stems-bar-k">Stems</span>
          <Seg<StemsLayout>
            label="Stem layout"
            value={cfg.layout}
            disabled={disabled}
            onChange={(layout) => st.editStems({ layout })}
            options={[
              ["four", "4", layoutBlocked(model, "four") ?? "Drums, bass, vocals and other", !!layoutBlocked(model, "four")],
              ["six", "6", layoutBlocked(model, "six") ?? (tensor ? "Drums, bass, vocals, guitar, piano and Other." : SIX_TITLE), !!layoutBlocked(model, "six")],
            ]}
          />
        </div>
        {!tensor && <Precision status={status} value={cfg.precision ?? "auto"} disabled={disabled} />}
        <div className="spacer" />
        <MixActions disabled={disabled} solo={solo} />
        <StatusChip fixedPrecision={tensor} status={status} on={on} help={help} />
        {on && status && (status.state === "overloaded" || status.state === "error") && (
          <button className="btn small" onClick={() => st.retryStems()}>
            Retry
          </button>
        )}
      </div>
      {error && (
        <div className="inline-err" role="alert">
          <span>{error}</span>
          <button className="icon-btn" aria-label="Dismiss" onClick={() => st.clearStemsError()}>
            <Close />
          </button>
        </div>
      )}
      <div className="stems-console">
        <div className="panel stems-strips" role="group" aria-label="Stem mix" style={{ "--strips": stems.length + 1 } as CSSProperties}>
          {stems.map((stem) => (
            <Strip key={stem} stem={stem} selected={stem === selected} openTab={stem === selected ? tab : null} disabled={disabled} solo={solo} onOpen={open} />
          ))}
          <ResidualStrip disabled={disabled} />
        </div>
      </div>
      <div>
        <StemEditor stem={selected} color={STEM_COLOR[selected]} tab={tab} onTab={setTab} disabled={disabled} />
      </div>
    </section>
  );
}

/** The chip's state word: an off stage says why in two words (the tooltip has the rest). */
function chipState(s: StemsStatus | null): { text: string; tone: string } {
  const state = s?.state ?? "off";
  if (state === "overloaded") return { text: "Off: too slow", tone: "bad" };
  if (state === "error") return s?.error?.startsWith(CRASHED) ? { text: "Held", tone: "warn" } : { text: "Off: model error", tone: "bad" };
  return { text: CHIP_SHORT[state], tone: CHIP_TONE[state] };
}

/** State, delay, engine and what the runtime guard changed, one line; the reasons in its tooltip. */
function StatusChip({ status, on, help, fixedPrecision }: { fixedPrecision: boolean; status: StemsStatus | null; on: boolean; help: string | null }) {
  const { text, tone } = chipState(status);
  const live = on && status && status.state !== "overloaded" && status.state !== "error";
  const engine = live ? engineText(status?.engine, fixedPrecision) : null;
  const delay = live && status.latency_ms > 0 ? `${Math.round(status.latency_ms)} ms` : null;
  const adjusted = live ? (status.adjusted ?? null) : null;
  const lines = [stateText(status)];
  if (delay && status) {
    lines.push(`${delay} stage delay`);
    const worker = status.deadline_ms;
    if (worker > 0 && worker <= status.latency_ms) {
      lines.push(`${worker.toFixed(1)} ms worker buffer + ${(status.latency_ms - worker).toFixed(1)} ms model, resampling and guard`);
    }
    if (status.hop_ms_p99 > 0) lines.push(`${status.hop_ms_p99.toFixed(2)} ms per model hop (p99)`);
  }
  if (engine) lines.push(engine);
  if (adjusted) lines.push(`Adjusted: ${adjusted}`);
  if (status && status.misses > 0) lines.push(`Late blocks since enabling Stems: ${status.misses}`);
  if (help) lines.push(help);
  return (
    <Hint as="div" className={"stems-chip " + tone} aria-live="polite" text={lines.join("\n")} name="About the stems status">
      <span className="stems-chip-led" />
      <span className="stems-chip-state">{text}</span>
      {delay && <span className="stems-chip-part">{delay}</span>}
      {engine && <span className="stems-chip-part">{engine}</span>}
      {adjusted && <span className="stems-chip-part warn">adjusted</span>}
      {live && status.misses > 0 && <span className="stems-chip-part warn">late {status.misses}x</span>}
    </Hint>
  );
}

/**
 * How the native engine computes. A model on the reference runtime (not our
 * architecture, or a CPU without AVX2) always runs Full: it shows why and
 * the choice waits.
 */
function Precision({ status, value, disabled }: { status: StemsStatus | null; value: StemsPrecision; disabled: boolean }) {
  const st = store();
  const engine = status?.engine ?? null;
  const reference = engine?.kind === "tract";
  const why = engine?.reason ? (reference ? `Reference runtime: ${engine.reason}.` : `${engine.reason[0].toUpperCase()}${engine.reason.slice(1)}.`) : null;
  return (
    <div className="stems-bar-group">
      <Hint className="stems-bar-k" text={why ?? "How the separation computes"} name="About Precision">
        Precision
      </Hint>
      <Seg<StemsPrecision>
        label="Stems precision"
        value={value}
        disabled={disabled || reference}
        onChange={(precision) => st.editStems({ precision })}
        options={(["auto", "full", "efficient"] as StemsPrecision[]).map((p) => [p, PRECISION_LABEL[p], reference ? (engine?.reason ?? undefined) : PRECISION_TITLE[p]])}
      />
      {why && <span className="stem-warn-dot" title={why} />}
    </div>
  );
}

/** Why `layout` cannot play with `m`, if it cannot. */
function layoutBlocked(m: StemsModelInfo | null, layout: StemsLayout): string | null {
  if (!m || m.layouts.includes(layout)) return null;
  return `This model has no ${layout}-stem layout.`;
}

function Strip({ stem, selected, openTab, disabled, solo, onOpen }: { stem: StemName; selected: boolean; openTab: StemTab | null; disabled: boolean; solo: StemName[] | null; onOpen: (s: StemName, t?: StemTab) => void }) {
  const st = store();
  const cfg = st.stemsConfig();
  const c = control(cfg, stem);
  return (
    <StemStrip
      id={stem}
      name={STEM_LABEL[stem]}
      color={STEM_COLOR[stem]}
      gain={c.gain_db}
      muted={c.muted}
      soloed={!!solo?.includes(stem)}
      selected={selected}
      openTab={openTab}
      disabled={disabled}
      tag={null}
      chips={[
        { tab: "stereo", label: "Stereo", on: stereoChip(c.stereo), title: stereoSummary(c.stereo) ?? "Width, pan and crossfeed for this stem" },
        { tab: "eq", label: "EQ", on: eqChip(c.eq), title: eqChip(c.eq) ?? "Up to four bands for this stem" },
        { tab: "dynamics", label: "Dyn", on: dynamicsChip(c.dynamics), title: dynamicsSummary(c.dynamics) ?? (c.dynamics ? "Compressor bypassed" : "A compressor for this stem, after its EQ") },
      ]}
      onSelect={() => onOpen(stem)}
      onChip={(t) => onOpen(stem, t)}
      onGain={(v, mode) => st.editStem(stem, { gain_db: v }, mode)}
      onEnd={() => st.endStemsDrag()}
      onMute={() => st.editStem(stem, { muted: !c.muted })}
      onSolo={() => st.toggleStemSolo(stem)}
    />
  );
}

function ResidualStrip({ disabled }: { disabled: boolean }) {
  const st = store();
  const r = residualOf(st.stemsConfig());
  return (
    <StemStrip
      id="residual"
      name="Residual"
      title={RESIDUAL_TITLE}
      color={STEM_COLOR.residual}
      gain={r.gain_db}
      muted={r.muted}
      soloed={false}
      selected={false}
      disabled={disabled}
      tag={null}
      chips={null}
      onGain={(v, mode) => st.editResidual({ gain_db: v }, mode)}
      onEnd={() => st.endStemsDrag()}
      onMute={() => st.editResidual({ muted: !r.muted })}
    />
  );
}

/** Clear solo (while one runs) and Reset mix, in the header bar. */
function MixActions({ disabled, solo }: { disabled: boolean; solo: StemName[] | null }) {
  const st = store();
  const cfg = st.stemsConfig();
  const changed = Object.keys(bank(cfg, cfg.layout)).length > 0;
  return (
    <div className="stems-bar-group stems-actions">
      {solo && (
        <button className="btn small stems-clear-solo" disabled={disabled} title={`Soloed: ${solo.map((x) => STEM_LABEL[x]).join(", ")}. Clear to restore the mutes from before.`} onClick={() => st.clearStemsSolo()}>
          <Close />
          Clear solo
        </button>
      )}
      <button className="btn small" disabled={disabled || !changed} title="Every stem at 0 dB, unmuted, without EQ, stereo or dynamics changes" onClick={() => st.resetStems()}>
        Reset mix
      </button>
    </div>
  );
}

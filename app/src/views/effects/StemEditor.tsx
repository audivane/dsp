// The editor under the Stems console: the selected strip's Stereo, EQ and
// Dynamics, full width, in its colour.

import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import type { Band, StemCrossfeed, StemDynamics, StemName, StemStereo, StereoWidthShape } from "../../api/types";
import { DynIcon, EqIcon, StereoIcon } from "../../components/Icons";
import { Hint } from "../../components/Hint";
import { Seg } from "../../components/Seg";
import { NumField } from "../../components/StageParts";
import { ValueSlider } from "../../components/ValueSlider";
import {
  DEFAULT_STEM_DYNAMICS,
  STEM_CROSSFEEDS,
  STEM_DYN_ATTACK,
  STEM_DYN_KNEE,
  STEM_DYN_MAKEUP,
  STEM_DYN_RATIO,
  STEM_DYN_RELEASE,
  STEM_DYN_THRESHOLD,
  STEM_EQ_FREQ,
  STEM_EQ_GAIN,
  STEM_EQ_MAX_BANDS,
  STEM_EQ_Q,
  STEM_GR_METER_DB,
  STEM_LABEL,
  STEM_PAN,
  STEM_WIDTH,
  STEM_WIDTH_CORNER,
  chainsWithCrossfeed,
  compressorOut,
  control,
  dynamicsChip,
  eqChip,
  fmtGainReduction,
  fmtRatio,
  fmtStemPan,
  fmtStemWidth,
  newBand,
  stereoChip,
  stereoOf,
} from "../../lib/stems";
import { store, useApp } from "../../store/store";
import { BandStrip } from "../eq/BandStrip";
import { EqPlot, type EqBandLimits, type EqCurve } from "../eq/EqGraph";
import { DockedBandEditor } from "../eq/DockedBandEditor";
import { useLayoutClass } from "../../lib/layoutClass";
import { responseDb } from "../../lib/eq/eqmath";
import { DEMO_METERS, useDemoFrame, type StemTab } from "./StemStrip";

const range = (lo: number, hi: number, unit: string) => (v: number | null) => (v === null || v < lo || v > hi ? `${lo} to ${hi}${unit}` : null);

export function StemEditor({ stem, color, tab, onTab, disabled }: { stem: StemName; color: string; tab: StemTab; onTab: (t: StemTab) => void; disabled: boolean }) {
  const st = store();
  useApp((s) => s.stemsDraft);
  useApp((s) => s.config?.stems);
  const c = control(st.stemsConfig(), stem);
  const label = STEM_LABEL[stem];
  // Compact and medium: the tabs scroll sideways in their own row, with a fade where more are.
  const narrow = useLayoutClass() !== "wide";
  const tabRow = useRef<HTMLDivElement>(null);
  const fade = useScrollFade(tabRow, narrow);
  // The open tab stays in view in its row (the row scrolls, not the page).
  useEffect(() => {
    const row = tabRow.current;
    const el = row?.querySelector<HTMLElement>('[aria-selected="true"]');
    if (!narrow || !row || !el) return;
    const left = el.getBoundingClientRect().left - row.getBoundingClientRect().left + row.scrollLeft;
    if (left < row.scrollLeft) row.scrollLeft = left;
    else if (left + el.offsetWidth > row.scrollLeft + row.clientWidth) row.scrollLeft = left + el.offsetWidth - row.clientWidth;
  }, [narrow, tab, stem]);
  const tabs: [StemTab, string, string | null, typeof EqIcon][] = [
    ["stereo", "Stereo", stereoChip(c.stereo), StereoIcon],
    ["eq", "EQ", eqChip(c.eq), EqIcon],
    ["dynamics", "Dynamics", dynamicsChip(c.dynamics), DynIcon],
  ];
  return (
    <section className="panel stem-editor" style={{ "--stem": color } as CSSProperties} aria-label={`${label} editor`}>
      <div className="stem-editor-head">
        <div className="stem-editor-title">
          <span className="strip-dot" />
          <h2>{label}</h2>
        </div>
        <div ref={tabRow} className={"stem-tabs" + (fade.l ? " more-l" : "") + (fade.r ? " more-r" : "")} role="tablist" aria-label={`${label} sections`}>
          {tabs.map(([t, text, on, Icon]) => (
            <button key={t} id={`stem-tab-${t}`} role="tab" aria-selected={tab === t} aria-controls="stem-tabpanel" className={"stem-tab" + (on ? " on" : "")} title={on ? `${text} on: ${on}` : `${text} off`} onClick={() => onTab(t)}>
              <Icon className="stem-tab-i" />
              {text}
              <span className="stem-tab-led" aria-label={on ? "on" : "off"} />
              {on && <span className="stem-tab-sum">{on}</span>}
            </button>
          ))}
        </div>
      </div>
      <div className="stem-editor-body" id="stem-tabpanel" role="tabpanel" aria-labelledby={`stem-tab-${tab}`}>
        {tab === "stereo" && <StereoTab stem={stem} disabled={disabled} />}
        {tab === "eq" && <EqTab stem={stem} color={color} bands={c.eq ?? []} disabled={disabled} />}
        {tab === "dynamics" && <DynamicsTab stem={stem} dynamics={c.dynamics ?? null} disabled={disabled} />}
      </div>
    </section>
  );
}

/** Which ends of a sideways scroller have more to show, while `on`; none otherwise. */
function useScrollFade(ref: React.RefObject<HTMLElement | null>, on: boolean): { l: boolean; r: boolean } {
  const [fade, setFade] = useState({ l: false, r: false });
  useLayoutEffect(() => {
    const el = ref.current;
    if (!on || !el) {
      setFade((f) => (f.l || f.r ? { l: false, r: false } : f));
      return;
    }
    const update = () => {
      const l = el.scrollLeft > 2;
      const r = el.scrollLeft + el.clientWidth < el.scrollWidth - 2;
      setFade((f) => (f.l === l && f.r === r ? f : { l, r }));
    };
    update();
    el.addEventListener("scroll", update, { passive: true });
    const ro = new ResizeObserver(update);
    ro.observe(el);
    for (const c of el.children) ro.observe(c);
    return () => {
      el.removeEventListener("scroll", update);
      ro.disconnect();
    };
  }, [ref, on]);
  return fade;
}

/** A labelled control in the editor's grid. */
function Field({ k, title, children, wide }: { k: string; title?: string; children: ReactNode; wide?: boolean }) {
  return (
    <div className={"stem-field" + (wide ? " wide" : "")}>
      {title ? (
        <Hint className="stem-field-k" text={title} name={`About ${k}`}>
          {k}
        </Hint>
      ) : (
        <span className="stem-field-k">{k}</span>
      )}
      <div className="stem-field-v">{children}</div>
    </div>
  );
}

function StereoTab({ stem, disabled }: { stem: StemName; disabled: boolean }) {
  const st = store();
  const config = useApp((s) => s.config);
  const s = stereoOf(control(st.stemsConfig(), stem));
  const stacked = s.crossfeed !== "none" ? chainsWithCrossfeed(config) : [];
  const label = STEM_LABEL[stem];
  const edit = (patch: Partial<StemStereo>, mode: "commit" | "drag" = "commit") => st.editStemStereo(stem, patch, mode);
  const end = () => st.endStemsDrag();
  return (
    <div className="stem-tab-grid">
      <StereoField stereo={s} />
      <div className="stem-fields">
        <Field k="Width" title="0 % is mono, 100 % unchanged, 200 % twice the side level. The centre is untouched, so wider is also louder.">
          <ValueSlider
            label={`${label} width`}
            value={Math.round(s.width * 100)}
            min={STEM_WIDTH.min}
            max={STEM_WIDTH.max}
            step={1}
            disabled={disabled}
            format={() => fmtStemWidth(s.width)}
            detents={[{ value: 100, label: "100" }]}
            snap={3}
            onChange={(v, mode) => edit({ width: Math.min(STEM_WIDTH.max, Math.max(STEM_WIDTH.min, Math.round(v))) / 100 }, mode)}
            onEnd={end}
          />
        </Field>
        <Field k="Width shape" title="Above bass keeps the low end as it is and widens only above the corner">
          <Seg<StereoWidthShape>
            label={`${label} width shape`}
            value={s.width_shape}
            disabled={disabled}
            onChange={(width_shape) => edit({ width_shape })}
            options={[
              ["flat", "Flat", "The same width at every frequency"],
              ["above_bass", "Above bass", "Bass stays as it is; the width acts above the corner"],
            ]}
          />
          {s.width_shape === "above_bass" && (
            <span className="stem-inline">
              <NumField label="Corner" value={s.width_corner_hz} unit="Hz" digits={0} disabled={disabled} check={range(STEM_WIDTH_CORNER.min, STEM_WIDTH_CORNER.max, " Hz")} onCommit={(v) => v !== null && edit({ width_corner_hz: v })} />
            </span>
          )}
        </Field>
        <Field k="Pan" title="Balance: the other side falls off, and the near side rises up to +3 dB at the end">
          <ValueSlider
            label={`${label} pan`}
            value={Math.round(s.pan * 100)}
            min={STEM_PAN.min}
            max={STEM_PAN.max}
            step={1}
            disabled={disabled}
            format={() => fmtStemPan(s.pan)}
            detents={[{ value: 0, label: "C" }]}
            snap={3}
            onChange={(v, mode) => edit({ pan: Math.min(STEM_PAN.max, Math.max(STEM_PAN.min, Math.round(v))) / 100 }, mode)}
            onEnd={end}
          />
        </Field>
        <Field k="Crossfeed" title={stacked.length ? `Adds to the crossfeed ${stacked.join(" and ")} already applies` : "Blends some of each side into the other, for this stem only"}>
          <select className="plain" aria-label={`${label} crossfeed`} value={s.crossfeed} disabled={disabled} onChange={(e) => edit({ crossfeed: e.target.value as StemCrossfeed })}>
            {STEM_CROSSFEEDS.map((m) => (
              <option key={m.mode} value={m.mode} title={m.title}>
                {m.label}
              </option>
            ))}
          </select>
          {stacked.length > 0 && <span className="stem-warn-dot" title={`Adds to the crossfeed ${stacked.join(" and ")} already applies`} />}
        </Field>
        <div className="stem-field-actions">
          <button className="link-btn" disabled={disabled || !stereoChip(s)} onClick={() => edit({ width: 1, width_shape: "flat", width_corner_hz: 700, pan: 0, crossfeed: "none" })}>
            Reset stereo
          </button>
        </div>
      </div>
    </div>
  );
}

/** The stem's image between the speakers: a wedge as wide as its width, centred on its pan. */
function StereoField({ stereo }: { stereo: StemStereo }) {
  const W = 220;
  const H = 120;
  const cx = W / 2;
  const cy = H - 8;
  const r = 96;
  // Width 0 is a point at the pan, 100 % the full arc, 200 % past the speakers.
  const half = Math.min(1, stereo.width / 2) * 90;
  const centre = stereo.pan * 45;
  const a0 = ((centre - half - 90) * Math.PI) / 180;
  const a1 = ((centre + half - 90) * Math.PI) / 180;
  const p = (a: number, rr: number) => `${cx + rr * Math.cos(a)} ${cy + rr * Math.sin(a)}`;
  const wedge = `M ${cx} ${cy} L ${p(a0, r)} A ${r} ${r} 0 0 1 ${p(a1, r)} Z`;
  const mark = ((centre - 90) * Math.PI) / 180;
  return (
    <svg className="stem-stereo-field" viewBox={`0 0 ${W} ${H}`} role="img" aria-label={`Width ${fmtStemWidth(stereo.width)}, pan ${fmtStemPan(stereo.pan)}`}>
      <path className="arc" d={`M ${p(-Math.PI, r)} A ${r} ${r} 0 0 1 ${p(0, r)}`} />
      <path className="arc faint" d={`M ${p(-Math.PI * 0.75, r)} L ${cx} ${cy} L ${p(-Math.PI * 0.25, r)}`} />
      <path className="wedge" d={wedge} />
      <line className="pan" x1={cx} y1={cy} x2={cx + (r + 6) * Math.cos(mark)} y2={cy + (r + 6) * Math.sin(mark)} />
      <text x={6} y={H - 2}>
        L
      </text>
      <text x={W - 6} y={H - 2} textAnchor="end">
        R
      </text>
      {stereo.crossfeed !== "none" && (
        <text x={cx} y={14} textAnchor="middle" className="xf">
          crossfeed
        </text>
      )}
    </svg>
  );
}

/** The stem EQ's limits (as `STEMS_EQ_*` in crates/protocol). */
const STEM_EQ_LIMITS: EqBandLimits = { freq: [STEM_EQ_FREQ.min, STEM_EQ_FREQ.max], dragGain: STEM_EQ_GAIN.max, typedGain: STEM_EQ_GAIN.max, q: [STEM_EQ_Q.min, STEM_EQ_Q.max] };
const STEM_EQ_SPAN = { lo: STEM_EQ_FREQ.min, hi: STEM_EQ_FREQ.max };

/** The Parametric EQ's graph and band chips, on this stem's bands. */
function EqTab({ stem, color, bands, disabled }: { stem: StemName; color: string; bands: Band[]; disabled: boolean }) {
  const st = store();
  const rate = useApp((s) => s.status?.graph_rate || 48000);
  const [sel, setSel] = useState(-1);
  // Edits start from the bands as stored now, not as last rendered (a drag runs ahead of the render).
  const current = () => control(st.stemsConfig(), stem).eq ?? [];
  const set = (next: Band[], mode: "drag" | "commit" = "commit") => st.editStem(stem, { eq: next }, mode);
  const edit = (i: number, patch: Partial<Band>, mode: "drag" | "commit" = "commit") => set(current().map((b, j) => (j === i ? { ...b, ...patch } : b)), mode);
  const add = (patch: Partial<Band> = {}) => {
    const now = current();
    if (now.length >= STEM_EQ_MAX_BANDS) return;
    set([...now, { ...newBand(now), ...patch }]);
    setSel(now.length);
  };
  const selected = sel < bands.length ? sel : -1;
  const editable = !disabled;
  // Compact and medium: touch rules on the graph and the band editor docked under it, as on the Parametric EQ page.
  const narrow = useLayoutClass() !== "wide";
  const layout = st.stemsConfig().layout;
  const selBand = narrow && editable && selected >= 0 ? bands[selected] : undefined;
  const curves = (fs: number, freqs: readonly number[]): EqCurve[] => (bands.length ? [{ db: responseDb(bands.filter((b) => b.enabled), 0, fs, freqs), color, width: 2.5, dash: [], alpha: 1 }] : []);
  const remove = (i: number) => {
    set(current().filter((_, j) => j !== i));
    setSel(-1);
  };
  return (
    <div className="stem-eq-tab">
      <div className="graph-wrap custom-h stem-eq-wrap">
        <div className="graph-stage">
          <EqPlot
            bands={bands}
            selected={selected}
            editable={editable}
            span={STEM_EQ_SPAN}
            fs={rate}
            limits={STEM_EQ_LIMITS}
            maxBands={STEM_EQ_MAX_BANDS}
            curves={curves}
            handlesActive={editable}
            banner={bands.length === 0 ? <div className="off-banner">{narrow ? <EmptyHint /> : "Double-click to add a band"}</div> : null}
            onSelect={setSel}
            onChange={edit}
            onAdd={add}
            onDelete={remove}
            onDragEnd={() => st.endStemsDrag()}
            {...(narrow ? { floatingEditor: false, touchRules: true, dragScope: `${layout}:${stem}` } : {})}
          />
        </div>
      </div>
      {selBand && (
        <DockedBandEditor
          // Another stem or band gets fresh fields: text typed but not committed never moves to another band.
          key={`${stem}:${selected}`}
          band={selBand}
          index={selected}
          channelNote=""
          limits={STEM_EQ_LIMITS}
          onChange={(patch) => edit(selected, patch)}
          onDelete={() => remove(selected)}
          onClose={() => setSel(-1)}
        />
      )}
      <BandStrip
        bands={bands}
        selected={selected}
        disabled={disabled}
        maxBands={STEM_EQ_MAX_BANDS}
        onSelect={setSel}
        onToggle={(i) => edit(i, { enabled: !current()[i]?.enabled })}
        onAdd={() => add()}
      />
    </div>
  );
}

/** The empty graph's hint in compact and medium: what adds a band with this pointer. */
function EmptyHint() {
  return (
    <>
      <span className="hint-fine">Double-click to add a band</span>
      <span className="hint-coarse">Touch and hold to add a band</span>
    </>
  );
}

function DynamicsTab({ stem, dynamics, disabled }: { stem: StemName; dynamics: StemDynamics | null; disabled: boolean }) {
  const st = store();
  const label = STEM_LABEL[stem];
  const d = dynamics ?? DEFAULT_STEM_DYNAMICS;
  const on = !!dynamics && dynamics.enabled;
  const edit = (patch: Partial<StemDynamics>, mode: "commit" | "drag" = "commit") => st.editStemDynamics(stem, patch, mode);
  const end = () => st.endStemsDrag();
  return (
    <div className="stem-tab-grid dyn">
      <div className="stem-dyn-visual">
        <TransferCurve d={d} on={on} />
        <GrMeter stem={stem} on={on} />
      </div>
      <div className="stem-fields">
        <Field wide k="Compressor" title="A compressor for this stem, after its EQ. No lookahead and no automatic makeup. While it compresses, late stems fade out and back in more slowly.">
          <Seg<"on" | "off">
            label={`${label} compressor`}
            value={on ? "on" : "off"}
            disabled={disabled}
            onChange={(v) => edit({ enabled: v === "on" })}
            options={[
              ["off", "Off"],
              ["on", "On"],
            ]}
          />
          {dynamics && (
            <button className="link-btn" disabled={disabled} onClick={() => st.editStemDynamics(stem, null)}>
              Remove
            </button>
          )}
        </Field>
        <Field k="Threshold" title="Level where compression starts, dBFS (the louder channel sets it)">
          <ValueSlider
            label={`${label} threshold`}
            value={d.threshold_db}
            min={STEM_DYN_THRESHOLD.min}
            max={STEM_DYN_THRESHOLD.max}
            step={0.5}
            disabled={disabled}
            format={(v) => `${v < 0 ? "−" : ""}${Math.abs(v).toFixed(1)} dB`}
            onChange={(v, mode) => edit({ threshold_db: Math.min(STEM_DYN_THRESHOLD.max, Math.max(STEM_DYN_THRESHOLD.min, Math.round(v * 2) / 2)) }, mode)}
            onEnd={end}
          />
        </Field>
        <Field k="Ratio" title="Input dB over the threshold for each dB out: 1:1 compresses nothing, 20:1 nearly limits">
          <ValueSlider
            label={`${label} ratio`}
            value={d.ratio}
            min={STEM_DYN_RATIO.min}
            max={STEM_DYN_RATIO.max}
            step={0.1}
            log
            disabled={disabled}
            format={(v) => fmtRatio(v)}
            onChange={(v, mode) => edit({ ratio: Math.min(STEM_DYN_RATIO.max, Math.max(STEM_DYN_RATIO.min, Math.round(v * 10) / 10)) }, mode)}
            onEnd={end}
          />
        </Field>
        <div className="stem-nums">
          <NumBox k="Attack" unit="ms" value={d.attack_ms} digits={1} lim={STEM_DYN_ATTACK} disabled={disabled} onCommit={(v) => edit({ attack_ms: v })} />
          <NumBox k="Release" unit="ms" value={d.release_ms} digits={0} lim={STEM_DYN_RELEASE} disabled={disabled} onCommit={(v) => edit({ release_ms: v })} />
          <NumBox k="Knee" unit="dB" value={d.knee_db} digits={1} lim={STEM_DYN_KNEE} disabled={disabled} onCommit={(v) => edit({ knee_db: v })} />
          <NumBox k="Makeup" unit="dB" value={d.makeup_db} digits={1} lim={STEM_DYN_MAKEUP} disabled={disabled} onCommit={(v) => edit({ makeup_db: v })} />
        </div>
      </div>
    </div>
  );
}

function NumBox({ k, unit, value, digits, lim, disabled, onCommit }: { k: string; unit: string; value: number; digits: number; lim: { min: number; max: number }; disabled: boolean; onCommit: (v: number) => void }) {
  return (
    <label className="stem-num">
      <span>{k}</span>
      <span className="stem-inline">
        <NumField label={k} value={value} unit={unit} digits={digits} disabled={disabled} check={range(lim.min, lim.max, ` ${unit}`)} onCommit={(v) => v !== null && onCommit(v)} />
      </span>
    </label>
  );
}

/** Input against output level, −60 to 0 dBFS, with the threshold marked. */
function TransferCurve({ d, on }: { d: StemDynamics; on: boolean }) {
  const S = 168;
  const P = 6;
  const pos = (db: number) => P + ((db + 60) / 60) * (S - 2 * P);
  const pts: string[] = [];
  for (let x = -60; x <= 0; x += 1) pts.push(`${pos(x)},${S - pos(Math.max(-60, Math.min(6, on ? compressorOut(d, x) : x)))}`);
  return (
    <svg className={"stem-transfer" + (on ? "" : " off")} viewBox={`0 0 ${S} ${S}`} role="img" aria-label={`Compressor curve: threshold ${d.threshold_db} dB, ratio ${fmtRatio(d.ratio)}`}>
      {[-48, -36, -24, -12].map((g) => (
        <g key={g} className="grid">
          <line x1={pos(g)} y1={P} x2={pos(g)} y2={S - P} />
          <line x1={P} y1={S - pos(g)} x2={S - P} y2={S - pos(g)} />
        </g>
      ))}
      <line className="unity" x1={pos(-60)} y1={S - pos(-60)} x2={pos(0)} y2={S - pos(0)} />
      <line className="thr" x1={pos(d.threshold_db)} y1={P} x2={pos(d.threshold_db)} y2={S - P} />
      <polyline className="curve" points={pts.join(" ")} />
      <text x={S - P} y={S - P - 4} textAnchor="end">
        in
      </text>
      <text x={P + 2} y={P + 10}>
        out
      </text>
    </svg>
  );
}

/** How far the compressor pulls the stem down now: the demo's own levels in the browser, the engine's otherwise. */
function GrMeter({ stem, on }: { stem: StemName; on: boolean }) {
  const reported = useApp((s) => s.status?.stems?.gain_reduction_db?.[stem] ?? null);
  const fill = useRef<HTMLDivElement>(null);
  const text = useRef<HTMLSpanElement>(null);
  const shown = useRef(0);
  useDemoFrame(stem, (f, dt) => {
    const gr = on && f ? f.gr : 0;
    // Rises at once and falls back with the compressor's release.
    const release = Math.max(0.03, (control(store().stemsConfig(), stem).dynamics?.release_ms ?? 150) / 1000);
    shown.current = gr > shown.current ? gr : gr + (shown.current - gr) * Math.exp(-dt / release);
    const v = Math.min(shown.current, STEM_GR_METER_DB);
    if (fill.current) fill.current.style.width = `${(v / STEM_GR_METER_DB) * 100}%`;
    if (text.current) text.current.textContent = on ? fmtGainReduction(v) : "off";
  });
  const value = on && reported !== null ? Math.min(reported, STEM_GR_METER_DB) : 0;
  return (
    <div className="stem-gr-meter">
      <div className="stem-gr-head">
        <span title="How far the compressor pulls this stem down">Gain reduction</span>
        <span className="mono" ref={text}>
          {on ? fmtGainReduction(reported) : "off"}
        </span>
      </div>
      <div className="stem-gr-track" role="meter" aria-label="Gain reduction" aria-valuemin={0} aria-valuemax={STEM_GR_METER_DB} aria-valuenow={value}>
        <div className="stem-gr-fill" ref={fill} style={DEMO_METERS ? undefined : { width: `${(value / STEM_GR_METER_DB) * 100}%` }} />
      </div>
      <div className="stem-gr-scale" aria-hidden>
        {[0, 6, 12, 18, 24].map((g) => (
          <span key={g}>{g === 0 ? "0" : `−${g}`}</span>
        ))}
      </div>
    </div>
  );
}

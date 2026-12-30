// Stem playback: names, ranges, the mix edits (solo writes mutes) and the
// texts the page, sidebar and signal path show. Ranges follow
// crates/protocol (ipc/stems.rs) and docs/control-plane.md.

import type {
  Band,
  CrossfeedConfig,
  EngineConfig,
  SetStemsParams,
  StemControl,
  StemCrossfeed,
  StemDynamics,
  StemName,
  StemStereo,
  StemsConfig,
  StemsEngineInfo,
  StemsFallback,
  StemsLayout,
  StemsModelInfo,
  StemsPrecision,
  StemsStatus,
} from "../api/types";
import { chainB } from "./ab/abPatch";
import { crossfeedActive } from "./crossfeedEffects";

/** Stem and residual level, dB: down to a guide level. */
export const STEM_GAIN = { min: -24, max: 6 } as const;
export const STEM_EQ_GAIN = { min: -12, max: 12 } as const;
export const STEM_EQ_FREQ = { min: 20, max: 20000 } as const;
export const STEM_EQ_Q = { min: 0.1, max: 10 } as const;
export const STEM_EQ_MAX_BANDS = 4;
/** Width in percent (side gain × 100; 100 unchanged). */
export const STEM_WIDTH = { min: 0, max: 200 } as const;
export const STEM_WIDTH_CORNER = { min: 200, max: 2000 } as const;
/** Pan in percent (−100 left, 100 right). */
export const STEM_PAN = { min: -100, max: 100 } as const;

/** Compressor ranges (as `STEMS_DYN_*` in crates/protocol). */
export const STEM_DYN_THRESHOLD = { min: -60, max: 0 } as const;
export const STEM_DYN_RATIO = { min: 1, max: 20 } as const;
export const STEM_DYN_ATTACK = { min: 0.1, max: 200 } as const;
export const STEM_DYN_RELEASE = { min: 5, max: 2000 } as const;
export const STEM_DYN_KNEE = { min: 0, max: 24 } as const;
export const STEM_DYN_MAKEUP = { min: 0, max: 24 } as const;
/** The gain reduction meter's full scale, dB. */
export const STEM_GR_METER_DB = 24;

export const DEFAULT_STEM_DYNAMICS: StemDynamics = {
  enabled: true,
  threshold_db: -18,
  ratio: 3,
  attack_ms: 10,
  release_ms: 150,
  knee_db: 6,
  makeup_db: 0,
};

export const DEFAULT_STEM_STEREO: StemStereo = { width: 1, width_shape: "flat", width_corner_hz: 700, pan: 0, crossfeed: "none" };

export const STEM_CROSSFEEDS: { mode: StemCrossfeed; label: string; title: string }[] = [
  { mode: "none", label: "None", title: "No crossfeed on this stem." },
  { mode: "bs2b_default", label: "bs2b Default", title: "700 Hz, 4.5 dB. A gentle blend." },
  { mode: "bs2b_chu_moy", label: "bs2b Chu Moy", title: "700 Hz, 6 dB. Closer to speakers in a room." },
  { mode: "bs2b_jan_meier", label: "bs2b Jan Meier", title: "650 Hz, 9.5 dB. The lightest blend." },
  { mode: "linkwitz", label: "Linkwitz", title: "796 Hz, 6 dB, 0.3 ms delay at low frequencies. Mono stays flat." },
];

export const STEM_LABEL: Record<StemName, string> = {
  drums: "Drums",
  bass: "Bass",
  vocals: "Vocals",
  guitar: "Guitar",
  piano: "Piano",
  other: "Other",
};

const FOUR: readonly StemName[] = ["drums", "bass", "vocals", "other"];
const SIX: readonly StemName[] = ["drums", "bass", "vocals", "guitar", "piano", "other"];

export function layoutStems(layout: StemsLayout): readonly StemName[] {
  return layout === "six" ? SIX : FOUR;
}

export const DEFAULT_STEMS: StemsConfig = { enabled: false, model: null, layout: "six", precision: "auto", four: {}, six: {}, fallback: "dry" };

export const PRECISION_LABEL: Record<StemsPrecision, string> = { auto: "Auto", full: "Full", efficient: "Efficient" };
export const PRECISION_TITLE: Record<StemsPrecision, string> = {
  auto: "Auto: Efficient, with more threads and then one more quantum of delay if it falls behind",
  full: "Full: reference quality, more CPU",
  efficient: "Efficient: about 3x less CPU, tiny differences",
};

/** The precision and engine running now, for the status line (null: none runs). */
export function engineText(e: StemsEngineInfo | null | undefined, fixedPrecision = false): string | null {
  if (!e) return null;
  const threads = e.threads === 1 ? "1 thread" : `${e.threads} threads`;
  if (fixedPrecision && e.kind === "native") return threads;
  return e.kind === "native" ? `${PRECISION_LABEL[e.precision]}, ${threads}` : `reference runtime, ${threads}`;
}

export const NEUTRAL: StemControl = { gain_db: 0, muted: false, eq: [] };

export function bank(cfg: StemsConfig, layout: StemsLayout = cfg.layout): Partial<Record<StemName, StemControl>> {
  return (layout === "six" ? cfg.six : cfg.four) ?? {};
}

export function control(cfg: StemsConfig, stem: StemName, layout: StemsLayout = cfg.layout): StemControl {
  return bank(cfg, layout)[stem] ?? NEUTRAL;
}

/** The residual's control (gain and mute only). */
export function residualOf(cfg: StemsConfig): StemControl {
  return cfg.residual ?? NEUTRAL;
}

/** Missing stems play silence (as `StemsConfig::silent_fallback`). */
export function silentFallback(cfg: StemsConfig): boolean {
  return cfg.fallback === "silence";
}

export const FALLBACK_LABEL: Record<StemsFallback, string> = { dry: "Source", silence: "Silence" };

function isNeutral(c: StemControl): boolean {
  return c.gain_db === 0 && !c.muted && !(c.eq ?? []).some((b) => b.enabled && b.gain_db !== 0) && stereoNeutral(c.stereo) && dynamicsNeutral(c.dynamics);
}

/** The compressor changes nothing (as `StemDynamics::is_neutral`): absent, off, or ratio 1 without makeup. */
export function dynamicsNeutral(d: StemDynamics | null | undefined): boolean {
  return !d || !d.enabled || (d.ratio === 1 && d.makeup_db === 0);
}

/**
 * `c` with its compressor patched (the rest kept). A stem without one
 * starts from the defaults; `null` removes it. A bypassed one is kept.
 */
export function withDynamics(c: StemControl, patch: Partial<StemDynamics> | null): StemControl {
  const { dynamics: old, ...rest } = c;
  if (patch === null) return rest;
  return { ...rest, dynamics: { ...DEFAULT_STEM_DYNAMICS, ...(old ?? {}), ...patch } };
}

/** A short "on" summary of a stem's compressor, or null when none plays. */
export function dynamicsSummary(d: StemDynamics | null | undefined): string | null {
  if (dynamicsNeutral(d)) return null;
  const parts = [`${fmtDbValue(d!.threshold_db)}, ${fmtRatio(d!.ratio)}`];
  if (d!.makeup_db !== 0) parts.push(`makeup ${fmtDbValue(d!.makeup_db, true)}`);
  return parts.join(", ");
}

/** "4:1", "2.5:1". */
export function fmtRatio(r: number): string {
  return `${Number.isInteger(r) ? r : r.toFixed(1)}:1`;
}

function fmtDbValue(db: number, signed = false): string {
  const v = Number.isInteger(db) ? `${Math.abs(db)}` : Math.abs(db).toFixed(1);
  return `${db < 0 ? "−" : signed && db > 0 ? "+" : ""}${v} dB`;
}

/** The meter text for a gain reduction (dB, 0 or more). */
export function fmtGainReduction(db: number | null | undefined): string {
  return db === null || db === undefined ? "off" : db < 0.05 ? "0.0 dB" : `−${db.toFixed(1)} dB`;
}

/** Why a row is stored: neutral rows without a compressor are not (as `StemControl::is_unset`). */
export function isUnset(c: StemControl): boolean {
  return c.gain_db === 0 && !c.muted && !(c.eq ?? []).some((x) => x.enabled) && stereoNeutral(c.stereo) && !c.dynamics;
}

/** The stereo controls change nothing (as `StemStereo::is_neutral`). */
export function stereoNeutral(s: StemStereo | null | undefined): boolean {
  return !s || (s.width === 1 && s.pan === 0 && s.crossfeed === "none");
}

export function stereoOf(c: StemControl): StemStereo {
  return { ...DEFAULT_STEM_STEREO, ...(c.stereo ?? {}) };
}

/**
 * `c` with its stereo controls patched (the rest kept). Controls back at
 * their defaults are dropped; neutral but chosen ones (a shape at width
 * 100 %) are kept.
 */
export function withStereo(c: StemControl, patch: Partial<StemStereo>): StemControl {
  const next = { ...stereoOf(c), ...patch };
  const isDefault = (Object.keys(DEFAULT_STEM_STEREO) as (keyof StemStereo)[]).every((k) => next[k] === DEFAULT_STEM_STEREO[k]);
  const { stereo: _drop, ...rest } = c;
  return isDefault ? rest : { ...rest, stereo: next };
}

/** "100 %" (width as a percentage of the side gain). */
export function fmtStemWidth(width: number): string {
  return `${Math.round(width * 100)} %`;
}

/** "C", "L 30", "R 100". */
export function fmtStemPan(pan: number): string {
  const p = Math.round(pan * 100);
  return p === 0 ? "C" : `${p < 0 ? "L" : "R"} ${Math.abs(p)}`;
}

/** A short "on" summary of a stem's stereo controls, or null when neutral. */
export function stereoSummary(s: StemStereo | null | undefined): string | null {
  if (stereoNeutral(s)) return null;
  const parts: string[] = [];
  if (s!.crossfeed !== "none") parts.push(STEM_CROSSFEEDS.find((m) => m.mode === s!.crossfeed)?.label ?? s!.crossfeed);
  if (s!.width !== 1) parts.push(`width ${fmtStemWidth(s!.width)}`);
  if (s!.pan !== 0) parts.push(`pan ${fmtStemPan(s!.pan)}`);
  return parts.join(", ");
}

/**
 * The chains that already apply crossfeed (A, B under A/B, followers
 * whose own chain turns it on): per-stem crossfeed adds to theirs.
 */
export function chainsWithCrossfeed(cfg: EngineConfig | null | undefined): string[] {
  if (!cfg) return [];
  const xf = (c: CrossfeedConfig | null | undefined) => crossfeedActive(c) && c!.mode !== "none";
  const out: string[] = [];
  if (xf(cfg.chain.crossfeed)) out.push(cfg.ab ? "chain A" : "the output");
  if (cfg.ab && xf(chainB(cfg.ab, cfg.chain).crossfeed)) out.push("chain B");
  for (const f of cfg.outputs?.followers ?? []) {
    if (!f.enabled || !f.chain_patch || !("crossfeed" in f.chain_patch)) continue;
    const patch = f.chain_patch.crossfeed as Partial<CrossfeedConfig> | null;
    if (patch && xf({ ...(cfg.chain.crossfeed ?? {}), ...patch } as CrossfeedConfig)) {
      if (!out.includes("an extra output")) out.push("an extra output");
    }
  }
  return out;
}

export function clampGain(db: number): number {
  return Math.min(STEM_GAIN.max, Math.max(STEM_GAIN.min, db));
}

/** A new band for a stem's EQ: a flat peak where nothing else sits. */
export function newBand(existing: readonly Band[]): Band {
  const spots = [100, 1000, 4000, 250];
  const freq = spots.find((f) => !existing.some((b) => Math.abs(b.freq_hz - f) < 1)) ?? 1000;
  return { kind: "peaking", freq_hz: freq, gain_db: 0, q: 1, enabled: true };
}

/**
 * A solo in progress: the soloed stems and the mutes the mix had before,
 * restored when the solo clears. Solo writes mutes (the protocol has no
 * solo of its own): every other stem and the residual muted.
 */
export interface StemsSolo {
  layout: StemsLayout;
  stems: StemName[];
  before: Partial<Record<StemName | "residual", boolean>>;
}

/** The mutes a solo of `stems` writes hold now (else the solo has ended: a mute, a preset, the layout). */
export function soloHolds(cfg: StemsConfig, solo: StemsSolo | null): solo is StemsSolo {
  if (!solo || solo.layout !== cfg.layout || !solo.stems.length) return false;
  return layoutStems(cfg.layout).every((s) => control(cfg, s).muted === !solo.stems.includes(s)) && residualOf(cfg).muted;
}

/** The `set_stems` patch that gives each stem and the residual the mute in `muted` (only those that change). */
function mutesPatch(cfg: StemsConfig, muted: (s: StemName | "residual") => boolean): SetStemsParams {
  const controls: Partial<Record<StemName, StemControl>> = {};
  for (const s of layoutStems(cfg.layout)) {
    const c = control(cfg, s);
    if (c.muted !== muted(s)) controls[s] = { ...c, muted: muted(s) };
  }
  const r = residualOf(cfg);
  const patch: SetStemsParams = { bank: cfg.layout, controls };
  if (r.muted !== muted("residual")) patch.residual = { gain_db: r.gain_db, muted: muted("residual"), eq: [] };
  return patch;
}

/**
 * Solo `stem` on or off: the first solo remembers the mutes, more stems
 * join it, and the last one off restores the mutes. Returns the solo after
 * and the patch to send.
 */
export function soloToggle(cfg: StemsConfig, solo: StemsSolo | null, stem: StemName): { solo: StemsSolo | null; patch: SetStemsParams | null } {
  const active = soloHolds(cfg, solo) ? solo : null;
  if (!active) {
    const before: StemsSolo["before"] = { residual: residualOf(cfg).muted };
    for (const s of layoutStems(cfg.layout)) before[s] = control(cfg, s).muted;
    const next = { layout: cfg.layout, stems: [stem], before };
    return { solo: next, patch: mutesPatch(cfg, (s) => s !== stem) };
  }
  const stems = active.stems.includes(stem) ? active.stems.filter((s) => s !== stem) : layoutStems(cfg.layout).filter((s) => s === stem || active.stems.includes(s));
  if (!stems.length) return soloClear(cfg, active);
  return { solo: { ...active, stems }, patch: mutesPatch(cfg, (s) => !stems.includes(s as StemName)) };
}

/** End the solo: the mutes from before it. */
export function soloClear(cfg: StemsConfig, solo: StemsSolo | null): { solo: null; patch: SetStemsParams | null } {
  if (!soloHolds(cfg, solo)) return { solo: null, patch: null };
  return { solo: null, patch: mutesPatch(cfg, (s) => !!solo.before[s]) };
}

const STATE_TEXT: Record<StemsStatus["state"], string> = {
  off: "Off",
  loading: "Loading the model",
  warming: "Starting",
  active: "Active",
  fallback: "Catching up: the source plays unchanged",
  overloaded: "Stopped: the separation kept falling behind",
  error: "Error",
  idle: "Waiting for playback",
};

export function stateText(s: StemsStatus | null | undefined): string {
  if (s?.silent_fallback && s.state === "fallback") return "Catching up: silent until the stems return";
  if (s?.silent_fallback && s.state === "warming") return "Starting: silent until the stems are ready";
  return s ? STATE_TEXT[s.state] : "Off";
}

/** How the daemon's crash-marker reason starts (the model was in use when the engine stopped). */
const CRASHED = "Audivane stopped unexpectedly";

/** `t` as a sentence: capitalised, ending in a full stop. */
function sentence(t: string): string {
  const s = t.charAt(0).toUpperCase() + t.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

/** What to do about the state, if anything. */
export function remedy(s: StemsStatus | null | undefined, models: readonly StemsModelInfo[] | null): string | null {
  if (!s || !s.enabled) return null;
  if (!s.model) return "Choose a model to start.";
  if (models && !models.some((m) => m.id === s.model)) return "The chosen model is not installed. Import it again or choose another.";
  const m = models?.find((x) => x.id === s.model);
  if (m?.bundled && m.error) return `The built-in model is damaged (${m.error}).`;
  if (m?.error) return `The model's files changed (${m.error}). Import it again.`;
  if (s.state === "overloaded") return `${sentence(s.error ?? "too slow for this computer")} Close other heavy programs, then Retry.`;
  if (s.state === "error" && s.error?.startsWith(CRASHED)) return `${sentence(s.error)} Retry to load it.`;
  const again = m?.bundled ? "Retry, or reinstall the app." : "Retry, or import the model again.";
  if (s.state === "error") return s.error ? `${sentence(s.error)} ${again}` : again;
  if (s.state === "idle") return "Stems run on the Audivane DSP output with DSP on, for stereo sources.";
  return null;
}

/** The sidebar line. */
export function stemsSummary(cfg: StemsConfig | undefined, s: StemsStatus | null | undefined): string {
  if (!cfg?.enabled) return "Off";
  if (!cfg.model) return "No model chosen";
  const st = s?.state;
  if (st === "loading") return "Loading";
  if (st === "error") return "Error";
  if (st === "overloaded") return "Stopped (overload)";
  const changed = layoutStems(cfg.layout).filter((x) => !isNeutral(control(cfg, x)));
  const mix = changed.length === 0 ? "neutral mix" : `${changed.length} ${changed.length === 1 ? "stem" : "stems"} changed`;
  const delay = s && s.latency_ms > 0 ? ` / ${Math.round(s.latency_ms)} ms` : "";
  return `${cfg.layout === "six" ? "6" : "4"} stems / ${mix}${delay}`;
}

export function fmtStemGain(c: StemControl): string {
  if (c.muted) return "Muted";
  const g = c.gain_db;
  return g === 0 ? "0 dB" : `${g > 0 ? "+" : "−"}${Math.abs(g).toFixed(1)} dB`;
}

export function fmtBytes(n: number): string {
  return n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : `${Math.round(n / 1e6)} MB`;
}

/** A flat installation shares Small's ID and may contain any supported model. */
export function bundledTier(models: readonly StemsModelInfo[], model: StemsModelInfo): "Small" | "Medium" | "Quality" | null {
  if (!model.bundled) return null;
  if (model.id === "bundled-stems-quality") return "Quality";
  if (model.id === "bundled-stems-medium") return "Medium";
  return model.id === "bundled-stems" && models.some((m) => m.bundled && m.id === "bundled-stems-medium") ? "Small" : null;
}

/** Only used when enabling without a saved selection. */
export function defaultModel(models: readonly StemsModelInfo[]) {
  const usable = models.filter((m) => !m.error && m.layouts.length);
  return usable.find((m) => m.id === "bundled-stems") ?? usable.find((m) => m.bundled) ?? usable[0];
}

/** The `set_stems` patch that selects model `id`: a model without the
 * current layout also switches to its first one. */
export function modelPatch(
  models: readonly StemsModelInfo[] | null | undefined,
  id: string,
  layout: StemsLayout,
): Pick<SetStemsParams, "model" | "layout" | "enabled"> {
  if (!id) return { model: "", enabled: false };
  const layouts = models?.find((m) => m.id === id)?.layouts ?? [];
  return layouts.length && !layouts.includes(layout) ? { model: id, layout: layouts[0] } : { model: id };
}

/** `patch` applied to `cfg` as the daemon applies `set_stems`. */
export function applyStemsPatch(cfg: StemsConfig, patch: SetStemsParams): StemsConfig {
  const next: StemsConfig = { ...cfg, four: { ...(cfg.four ?? {}) }, six: { ...(cfg.six ?? {}) } };
  if (patch.enabled !== undefined) next.enabled = patch.enabled;
  if (patch.model !== undefined) next.model = patch.model === "" ? null : patch.model;
  if (patch.layout !== undefined) next.layout = patch.layout;
  if (patch.precision !== undefined) next.precision = patch.precision;
  if (patch.fallback !== undefined) next.fallback = patch.fallback;
  if (patch.residual !== undefined) {
    if (isUnset(patch.residual)) delete next.residual;
    else next.residual = patch.residual;
  }
  const which = patch.bank ?? next.layout;
  const b = which === "six" ? next.six! : next.four!;
  if (patch.reset) for (const k of Object.keys(b)) delete b[k as StemName];
  for (const [k, c] of Object.entries(patch.controls ?? {})) {
    if (!c) continue;
    // Neutral controls are not stored (as the daemon does); a bypassed compressor is.
    if (isUnset(c)) delete b[k as StemName];
    else b[k as StemName] = c;
  }
  return next;
}

/** Each stem's accent colour, used for its strip, meter, chips and editor. */
export const STEM_COLOR: Record<StemName | "residual", string> = {
  drums: "#ef7a5a",
  bass: "#9b7bea",
  vocals: "#2bb39a",
  guitar: "#e8a33d",
  piano: "#4fb3e8",
  other: "#e0598b",
  residual: "#8b8f99",
};

/** The Stereo chip's one-line summary ("W 120%", "Pan L 30", "bs2b"), or null when neutral. */
export function stereoChip(s: StemStereo | null | undefined): string | null {
  if (stereoNeutral(s)) return null;
  const parts: string[] = [];
  if (s!.width !== 1) parts.push(`W ${Math.round(s!.width * 100)}%`);
  if (s!.pan !== 0) parts.push(fmtStemPan(s!.pan));
  if (s!.crossfeed !== "none") parts.push(s!.crossfeed === "linkwitz" ? "Linkwitz" : "bs2b");
  return parts.join(" ");
}

/** The EQ chip's summary ("3 bands"), or null when no band changes anything. */
export function eqChip(bands: readonly Band[] | null | undefined): string | null {
  const on = (bands ?? []).filter((b) => b.enabled && b.gain_db !== 0).length;
  return on === 0 ? null : on === 1 ? "1 band" : `${on} bands`;
}

/** The Dynamics chip's summary ("−18 dB 3:1"), or null when the compressor does nothing. */
export function dynamicsChip(d: StemDynamics | null | undefined): string | null {
  if (dynamicsNeutral(d)) return null;
  return `${fmtDbValue(d!.threshold_db)} ${fmtRatio(d!.ratio)}`;
}

/** The compressor's static curve: output level (dB) for an input level, with its soft knee. */
export function compressorOut(d: StemDynamics, inDb: number): number {
  const over = inDb - d.threshold_db;
  const k = d.knee_db;
  let out: number;
  if (k > 0 && Math.abs(over) <= k / 2) out = inDb + ((1 / d.ratio - 1) * (over + k / 2) ** 2) / (2 * k);
  else if (over > 0) out = d.threshold_db + over / d.ratio;
  else out = inDb;
  return out + d.makeup_db;
}

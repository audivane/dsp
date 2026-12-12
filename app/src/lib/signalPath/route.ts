// The Main signal path, read-only: the fixed processing order from source to
// output, who owns each stage's settings with A/B on, and what the engine
// reports playing now. Pure: config, status and connection facts in, rows
// and details out.
//
// Order follows the engine: varispeed feeds both chains
// (daemon engine/processor), then per side DC block, pitch and stereo image
// (`Pipeline::start`), EQ with its preamp, tilt and tone, convolution,
// upsampling and Harmonics (dsp-core chain/pipeline.rs, tail.rs). With A/B
// on, the sides are aligned and mixed after Harmonics (chain/ab.rs), then the
// master gain, balance and mute, the shared limiter and the quantizer.
// Side B is chain A plus a merge patch (daemon control/ab_side.rs), or a
// stored preset that keeps A's rate target, limiter and output.

import type { AbConfig, ChainConfig, CircuitPreset, EngineConfig, EqProfile, HarmonicsPreset, OverloadReport, PresetPart, Status } from "../../api/types";
import type { ConnState } from "../../api/transport";
import type { ViewId } from "../../store/types";
import { abStoppedByOverload, describeB } from "../ab/abCompare";
import { convList, eqIsActive, irName } from "../chain";
import { crossfeedOn, crossfeedSummary } from "../crossfeedEffects";
import { dcBlockOn, dcBlockSummary, effectivePitchQuality, limiterSummary, PITCH_QUALITY, pitchActive, pitchSummary } from "../effects";
import { tiltStageSummary } from "../eq/tilt";
import { toneOn } from "../eq/tone";
import { fmtDb, fmtLevelDb, fmtMs, fmtRate, fmtSampleFormat } from "../format";
import { harmonicsOn, harmonicsSummary } from "../harmonics/harmonicsEffects";
import { positionText, volumePosition } from "../harmonics/signalPath";
import { verdict } from "../passthrough";
import { DITHER_TEXT, rateRatioText, upsamplingSummary } from "../summary";
import { fmtSpeedPercent } from "../varispeed";
import { fallbackNowNote } from "../../views/upsampling/customDesign/planPresentation";

export type PathStageId =
  | "source"
  | "varispeed"
  | "dc_block"
  | "pitch"
  | "crossfeed"
  | "eq"
  | "convolution"
  | "upsampling"
  | "harmonics"
  | "ab"
  | "volume"
  | "limiter"
  | "output";

/** The processing order, fixed: rows never move or disappear. */
export const PATH_ORDER: readonly PathStageId[] = [
  "source",
  "varispeed",
  "dc_block",
  "pitch",
  "crossfeed",
  "eq",
  "convolution",
  "upsampling",
  "harmonics",
  "ab",
  "volume",
  "limiter",
  "output",
];

export const PATH_NAME: Record<PathStageId, string> = {
  source: "Source",
  varispeed: "Varispeed",
  dc_block: "DC block",
  pitch: "Pitch",
  crossfeed: "Stereo image",
  eq: "Parametric EQ",
  convolution: "Convolution",
  upsampling: "Upsampling",
  harmonics: "Harmonics",
  ab: "A/B mix",
  volume: "Volume",
  limiter: "Limiter",
  output: "Output",
};

/** The stages each side runs on its own; the rest are shared by both. */
export const SIDE_STAGES: ReadonlySet<PathStageId> = new Set(["dc_block", "pitch", "crossfeed", "eq", "convolution", "upsampling", "harmonics"]);

export function isPathStage(v: unknown): v is PathStageId {
  return typeof v === "string" && (PATH_ORDER as readonly string[]).includes(v);
}

// ------------------------------------------------------------------ inputs

export interface PathInputs {
  config: EngineConfig;
  status: Status | null;
  conn: ConnState;
  /** The held config was read on this connection. */
  configCurrent: boolean;
  /** The held status was read on this connection. */
  statusCurrent: boolean;
  /** The held volume is this connection's (`volumeFresh`). */
  volumeFresh: boolean;
  /** A blind test runs here or on the daemon: nothing may tell the sides apart. */
  blind: boolean;
  harmonicsPresets?: readonly HarmonicsPreset[];
  circuitPresets?: readonly CircuitPreset[];
}

// ------------------------------------------------------------------ route

export type RouteMode = "dsp" | "direct" | "bypass";

/**
 * The A/B pair: not set up, set up but outside the route, only requested
 * (no live evidence), running, set up but not running yet, or stopped by
 * the overload fallback (accepted or running).
 */
export type PairState = "none" | "skipped" | "requested" | "running" | "starting" | "fallback_pending" | "fallback";

export interface Route {
  /** What plays (live) or would play (from the settings). */
  mode: RouteMode;
  /** Live claims are allowed: this connection's config and status, playing on Audivane. */
  live: boolean;
  /** Why there is no live evidence (null when live). */
  why: string | null;
  pair: PairState;
  /** The side heard now: null when unknown, without A/B, or hidden by a blind test. */
  monitor: "a" | "b" | null;
  /** The overload fallback in effect (only from this connection's status). */
  overload: OverloadReport | null;
  /** Side B is set up but the engine has not reported its resolved chain. */
  bUnavailable: boolean;
  blind: boolean;
  /** The bypass is the overload fallback's, not the user's. */
  overloadBypass: boolean;
}

/** Why the view may not claim what plays now, or null when it may. */
export function liveBlocker(i: Pick<PathInputs, "conn" | "configCurrent" | "statusCurrent" | "status">): string | null {
  const s = i.status;
  if (i.conn !== "up") return "Reconnecting to the engine.";
  if (!s || !i.statusCurrent || !i.configCurrent) return "Waiting for the engine's current state after reconnecting.";
  if (s.waiting_for_device) return "The output device is missing. The engine is waiting for it.";
  if (s.pipewire_reconnecting) return "The audio server is reconnecting.";
  if (s.state === "error") return s.error ? `The engine reports an error: ${s.error}` : "The engine reports an error.";
  if (s.state === "switching") return "The engine is switching its output.";
  if (s.state !== "playing") return "Nothing is playing.";
  if (s.active_sink !== "dsp" && s.active_sink !== "direct") return "Playback does not go through Audivane.";
  return null;
}

export function buildRoute(i: PathInputs): Route {
  const { config, status } = i;
  const why = liveBlocker(i);
  const live = why === null;
  // Only a live report on the DSP sink counts: an older one, or one kept
  // while idle or on Direct, can name a fallback that is not playing.
  const overload = live && status!.active_sink === "dsp" ? (status!.overload ?? null) : null;
  const overloadBypass = !!overload && overload.action === "bypass" && overload.applied;
  let mode: RouteMode;
  if (live && status!.active_sink === "direct") mode = "direct";
  else if (!config.dsp_enabled || (live && overloadBypass)) mode = "bypass";
  else mode = "dsp";
  const ab = config.ab;
  let pair: PairState;
  if (!ab) pair = "none";
  else if (mode !== "dsp") pair = "skipped";
  else if (overload && abStoppedByOverload(ab, overload)) pair = overload.applied ? "fallback" : "fallback_pending";
  else if (!live) pair = "requested";
  else if (status!.ab?.enabled) pair = "running";
  else pair = "starting";
  const monitor = pair === "running" && !i.blind && !status!.ab?.blind ? (status!.ab?.current ?? null) : null;
  return {
    mode,
    live,
    why,
    pair,
    monitor,
    overload,
    bUnavailable: !!ab && !ab.chain_b,
    blind: i.blind || !!(i.statusCurrent && status?.ab?.blind),
    overloadBypass: mode === "bypass" && overloadBypass && config.dsp_enabled,
  };
}

/** One line for the route, for the header. */
export function routeHeadline(r: Route): string {
  if (r.mode === "direct") return r.live ? "Playing through Audivane Direct" : "Audivane Direct";
  if (r.mode === "bypass") return r.overloadBypass ? "Overload fallback: bypass" : r.live ? "Playing with Bypass on" : "Bypass is on";
  if (!r.live) return "Main DSP path";
  return "Playing through the Main DSP path";
}

// ------------------------------------------------------------------ ownership

/** Who decides a side's setting: chain A, both sides, B following A, B's own patch, or B's preset. */
export type Owner = "a" | "shared" | "inherits" | "override" | "preset";

export const OWNER_TEXT: Record<Owner, string> = {
  a: "Chain A",
  shared: "Shared by A and B",
  inherits: "Follows A",
  override: "B's own",
  preset: "B's preset",
};

/** Side B's patch, when B is chain A plus a patch. */
function bPatch(ab: AbConfig | null | undefined): Record<string, unknown> | null {
  if (!ab || !("patch" in ab.b)) return null;
  const p = ab.b.patch;
  return p && typeof p === "object" && !Array.isArray(p) ? (p as Record<string, unknown>) : {};
}

function bIsPreset(ab: AbConfig | null | undefined): boolean {
  return !!ab && "chain" in ab.b;
}

/** The chain-config key each per-side stage lives under. */
const STAGE_KEY: Partial<Record<PathStageId, keyof ChainConfig>> = {
  dc_block: "dc_block",
  pitch: "pitch",
  crossfeed: "crossfeed",
  eq: "eq",
  convolution: "convolution",
  upsampling: "upsampler",
  harmonics: "harmonics",
  output: "output",
};

/**
 * Who owns side B's setting of a stage. From the patch's paths, not the
 * values: a patch key that happens to equal A is still B's own, and stops
 * following A's later edits. A preset B owns its stages except the rate
 * target, the limiter and the output, which stay A's.
 */
export function bOwner(ab: AbConfig | null | undefined, id: PathStageId): Owner {
  if (!ab) return "a";
  if (!SIDE_STAGES.has(id) && id !== "output") return "shared";
  if (bIsPreset(ab)) return id === "output" ? "shared" : "preset";
  const key = STAGE_KEY[id];
  const patch = bPatch(ab)!;
  if (id === "output") return key && key in patch ? "override" : "shared";
  // B's own room calibration (`calibration_b`, a bundle or none) is B's too.
  if (id === "convolution" && ab.calibration_b) return "override";
  return key && key in patch ? "override" : "inherits";
}

/** Plain names for the stage fields a patch can set. */
const FIELD_NAME: Record<string, string> = {
  enabled: "on or off",
  cutoff_hz: "cutoff",
  cents: "shift",
  semitones: "shift",
  reference_hz: "tuning",
  target_hz: "tuning",
  preset: "filter",
  design: "filter design",
  bits: "bit depth",
  volume_position: "volume point",
  devices: "devices",
  edges: "wiring",
};

/**
 * What side B sets itself in a stage, and what still follows A: the whole
 * stage (a replaced value, an array, a removal or a preset), or the fields
 * its merge patch names. Null without A/B or for a stage B cannot own.
 */
export function bOwnParts(config: EngineConfig, id: PathStageId): { whole: boolean; own: string[]; follow: string[] } | null {
  const ab = config.ab;
  if (!ab || !SIDE_STAGES.has(id)) return null;
  if (bIsPreset(ab)) return { whole: true, own: [], follow: [] };
  const patch = bPatch(ab)!;
  if (id === "eq") {
    if (!("eq" in patch)) return null;
    const parts = eqPartOwners(ab);
    const own = parts.filter((p) => p.owner === "override").map((p) => p.label.toLowerCase());
    const follow = parts.filter((p) => p.owner === "inherits").map((p) => p.label.toLowerCase());
    return { whole: follow.length === 0, own, follow };
  }
  if (id === "convolution") {
    const own: string[] = [];
    const follow: string[] = [];
    ("convolution" in patch ? own : follow).push("filters");
    if (ab.calibration_b) own.push("room calibration");
    else if (config.calibration) follow.push("room calibration");
    if (!own.length) return null;
    return { whole: follow.length === 0, own, follow };
  }
  const key = STAGE_KEY[id];
  if (!key || !(key in patch)) return null;
  const v = patch[key];
  if (v === null || typeof v !== "object" || Array.isArray(v)) return { whole: true, own: [], follow: [] };
  const own = [...new Set(Object.keys(v).map((k) => FIELD_NAME[k] ?? k.replace(/_/g, " ")))];
  return { whole: false, own, follow: ["its other settings"] };
}

function listText(xs: string[]): string {
  return xs.length <= 1 ? (xs[0] ?? "") : `${xs.slice(0, -1).join(", ")} and ${xs[xs.length - 1]}`;
}

/** The guidance line for B's own settings in a stage, scoped to what it actually sets. */
export function ownGuidance(parts: { whole: boolean; own: string[]; follow: string[] }): string {
  if (parts.whole) return "B sets this stage itself, even where the values match A. Editing A leaves B unchanged here.";
  const own = listText(parts.own);
  const follow = listText(parts.follow);
  const cap = follow.charAt(0).toUpperCase() + follow.slice(1);
  return `B sets its ${own} itself, even where the values match A. ${cap} follow A: editing ${parts.follow.length === 1 && parts.follow[0] === "its other settings" ? "them" : "those"} on A changes both sides.`;
}

/** The parts of the EQ a patch can take over separately. */
export const EQ_PARTS = [
  { label: "Bands", keys: ["bands", "linked_enabled"] },
  { label: "Preamp", keys: ["preamp_db"] },
  { label: "Left and right sections", keys: ["left", "right"] },
  { label: "Tilt", keys: ["tilt", "tilt_high"] },
  { label: "Tone", keys: ["tone"] },
] as const;

export interface EqPartOwner {
  label: string;
  owner: Owner;
}

/**
 * Side B's EQ, part by part. A patch replaces arrays whole (a `bands` key
 * owns every band) and leaves omitted parts following A; `eq: null` removes
 * B's EQ.
 */
export function eqPartOwners(ab: AbConfig | null | undefined): EqPartOwner[] {
  if (!ab) return EQ_PARTS.map((p) => ({ label: p.label, owner: "a" }));
  if (bIsPreset(ab)) return EQ_PARTS.map((p) => ({ label: p.label, owner: "preset" }));
  const patch = bPatch(ab)!;
  if (!("eq" in patch)) return EQ_PARTS.map((p) => ({ label: p.label, owner: "inherits" }));
  const eq = patch.eq;
  if (eq === null || typeof eq !== "object" || Array.isArray(eq)) return EQ_PARTS.map((p) => ({ label: p.label, owner: "override" }));
  const keys = Object.keys(eq);
  return EQ_PARTS.map((p) => ({ label: p.label, owner: (p.keys as readonly string[]).some((k) => keys.includes(k)) ? "override" : "inherits" }));
}

/** The engine's resolved side B, or null when it has not reported one. */
export function resolvedB(config: EngineConfig): ChainConfig | null {
  return config.ab?.chain_b ?? null;
}

// ------------------------------------------------------------------ summaries

export function eqSummary(eq: EqProfile | null | undefined): string {
  if (!eq || !eqIsActive(eq)) return eq ? "No change" : "Off";
  const parts: string[] = [];
  const n = eq.linked_enabled ?? true ? eq.bands.filter((b) => b.enabled).length : 0;
  if (n) parts.push(`${n} ${n === 1 ? "band" : "bands"}`);
  const lr = (["left", "right"] as const).filter((k) => eq[k]?.enabled).map((k) => (k === "left" ? "L" : "R"));
  if (lr.length) parts.push(`${lr.join("+")} sections`);
  if (eq.preamp_db !== 0) parts.push(`preamp ${fmtDb(eq.preamp_db)} dB`);
  const tilt = tiltStageSummary(eq);
  if (tilt) parts.push(tilt.toLowerCase().startsWith("tilt") ? tilt : `tilt ${tilt}`);
  if (toneOn(eq)) parts.push("tone");
  const s = parts.join(" · ");
  return s ? s.charAt(0).toUpperCase() + s.slice(1) : "On";
}

/**
 * The convolution of a chain: its own filters, and the room calibration's
 * tagged item where the daemon placed one (its `enabled` is the
 * calibration's switch on that side).
 */
export function convolutionSummary(chain: ChainConfig): string {
  const all = convList(chain);
  const items = all.filter((c) => !c.calibration);
  const cal = all.find((c) => c.calibration);
  const on = items.filter((c) => c.enabled);
  const own = !items.length ? null : !on.length ? "Filters off" : on.length === 1 ? irName(on[0]) : `${on.length} filters`;
  if (!cal) return own === "Filters off" ? "Off" : (own ?? "No filters");
  const calText = cal.enabled ? "room calibration" : "room calibration off";
  return own ? `${own} · ${calText}` : calText.charAt(0).toUpperCase() + calText.slice(1);
}

function convOn(chain: ChainConfig): boolean {
  return convList(chain).some((c) => c.enabled);
}

export function outputText(bits: number, dither: string): string {
  return `${bits}-bit, ${DITHER_TEXT[dither] ?? dither}`;
}

interface StageReading {
  on: boolean;
  summary: string;
}

/** A side's setting of a per-side stage, from that side's chain. */
export function sideReading(id: PathStageId, chain: ChainConfig, i: Pick<PathInputs, "harmonicsPresets" | "circuitPresets">): StageReading {
  switch (id) {
    case "dc_block":
      return { on: dcBlockOn(chain.dc_block), summary: dcBlockSummary(chain.dc_block) };
    case "pitch":
      return { on: pitchActive(chain.pitch), summary: pitchSummary(chain.pitch) };
    case "crossfeed":
      return { on: crossfeedOn(chain.crossfeed), summary: crossfeedSummary(chain.crossfeed) };
    case "eq":
      return { on: eqIsActive(chain.eq), summary: eqSummary(chain.eq) };
    case "convolution":
      return { on: convOn(chain), summary: convolutionSummary(chain) };
    case "upsampling":
      return { on: chain.upsampler.target !== "off", summary: upsamplingSummary(chain.upsampler) };
    case "harmonics":
      return { on: harmonicsOn(chain.harmonics), summary: harmonicsSummary(chain.harmonics, i.harmonicsPresets ?? [], i.circuitPresets ?? []) };
    case "output":
      return { on: true, summary: outputText(chain.output.bits, chain.output.dither) };
    default:
      return { on: true, summary: "" };
  }
}

// ------------------------------------------------------------------ rows

export type MarkTone = "warn" | "muted" | "info";

export interface Mark {
  text: string;
  tone: MarkTone;
}

export interface SideCell {
  on: boolean;
  summary: string;
  owner: Owner;
}

export interface PathRow {
  id: PathStageId;
  name: string;
  /** One stage for both sides. */
  shared: boolean;
  a: SideCell;
  /** Side B's cell for a per-side stage with A/B set up and B resolved. */
  b: SideCell | null;
  /** The route runs this stage (false: Direct or bypass skip it). */
  inPath: boolean;
  marks: Mark[];
}

function sharedCell(on: boolean, summary: string): SideCell {
  return { on, summary, owner: "shared" };
}

function stageMarks(id: PathStageId, r: Route, config: EngineConfig): Mark[] {
  const marks: Mark[] = [];
  const o = r.overload;
  if (o && o.action !== "none") {
    const pending = !o.applied;
    const hit =
      (id === "upsampling" && ["upsampler_off", "light_upsampler", "reverted", "recommended"].includes(o.action)) ||
      (id === "harmonics" && o.action === "circuit_solver_rate") ||
      (id === "varispeed" && o.action.startsWith("varispeed")) ||
      (id === "ab" && !!config.ab && abStoppedByOverload(config.ab, o) && r.mode === "dsp");
    if (hit) marks.push({ text: pending ? "Fallback pending" : "Fallback", tone: "warn" });
  }
  return marks;
}

/** Whether a stage runs on the route: Direct and bypass skip the chain and the limiter. */
export function stageInPath(id: PathStageId, r: Route): boolean {
  if (r.mode === "dsp") return true;
  return id === "source" || id === "volume" || id === "output";
}

export function buildRows(i: PathInputs, r: Route = buildRoute(i)): PathRow[] {
  const { config } = i;
  const a = config.chain;
  const b = resolvedB(config);
  const ab = config.ab;
  const showB = !!ab && !!b;
  return PATH_ORDER.map((id): PathRow => {
    const inPath = stageInPath(id, r);
    const marks = stageMarks(id, r, config);
    if (!inPath) marks.unshift({ text: r.mode === "direct" ? "Not in Direct" : "Bypassed", tone: "muted" });
    if (SIDE_STAGES.has(id)) {
      const ra = sideReading(id, a, i);
      const rb = showB ? sideReading(id, b!, i) : null;
      if (ab && !b) marks.push({ text: "B unavailable", tone: "warn" });
      return {
        id,
        name: PATH_NAME[id],
        shared: false,
        a: { ...ra, owner: "a" },
        b: rb ? { ...rb, owner: bOwner(ab, id) } : null,
        inPath,
        marks,
      };
    }
    let cell: SideCell;
    let bCell: SideCell | null = null;
    switch (id) {
      case "source":
        cell = sharedCell(true, config.rate.follow_source ? "Rate follows the source" : `Fixed at ${fmtRate(config.rate.default_rate)}`);
        break;
      case "varispeed": {
        const v = config.varispeed;
        const on = !!v?.enabled && Math.abs(v.speed - 1) > 1e-9;
        cell = sharedCell(on, !v?.enabled ? "Off" : on ? `Speed ${fmtSpeedPercent(v.speed)}` : "On · 100%");
        break;
      }
      case "ab":
        cell = sharedCell(!!ab, ab ? `B: ${describeB(ab).title}` : "Off");
        break;
      case "volume":
        cell = sharedCell(true, volumeSummary(i.status, i.volumeFresh));
        break;
      case "limiter":
        cell = sharedCell(limiterOn(a), limiterOn(a) ? limiterSummary(a.limiter) : "Off");
        break;
      default: {
        // Output: shared device and format; B may quantize with its own bits and dither.
        const ra = sideReading("output", a, i);
        cell = { ...ra, owner: ab ? "shared" : "a" };
        if (showB && bOwner(ab, "output") === "override") bCell = { ...sideReading("output", b!, i), owner: "override" };
        break;
      }
    }
    return { id, name: PATH_NAME[id], shared: true, a: cell, b: bCell, inPath, marks };
  });
}

function volumeSummary(status: Status | null, fresh: boolean): string {
  const v = status?.volume;
  if (!fresh || !v) return "In the top bar";
  if (v.muted) return "Muted";
  const bal = Math.abs(v.balance_db) >= 0.05 ? ` · balance ${fmtDb(v.balance_db)}` : "";
  return `${fmtLevelDb(v.volume_db)} dB${bal}`;
}

// ------------------------------------------------------------------ details

/** Where a link goes: an editor, Main's EQ explicitly, or A/B compare. */
export type LinkTarget = { kind: "view"; view: ViewId } | { kind: "main_eq" };

export interface DetailLink {
  label: string;
  target: LinkTarget;
  title?: string;
}

export interface Fact {
  label: string;
  value: string;
}

export interface SettingLine {
  label: string;
  a: string;
  /** B's value, when A/B is set up and the setting is per side. */
  b?: string;
  bOwner?: Owner;
}

export interface StageDetail {
  id: PathStageId;
  name: string;
  /** "Shared", "Chain A", "Per side". */
  scope: string;
  /** Requested settings: what the config says. */
  settings: SettingLine[];
  /** Where A's setting comes from (a preset, edited or not). */
  origin: string | null;
  /** B's parts, for the EQ. */
  parts: EqPartOwner[] | null;
  /** What the engine reports now; null when it may not be claimed (see `Route.why`). */
  evidence: Fact[] | null;
  /** Extra plain notes (route, fallback, ownership). */
  notes: string[];
  links: DetailLink[];
}

const PART_OF: Partial<Record<PathStageId, PresetPart>> = {
  eq: "eq",
  convolution: "convolution",
  crossfeed: "stereo",
  harmonics: "harmonics",
  upsampling: "upsampling",
  output: "output",
};

/** "From preset Studio" or "From preset Studio, edited since", or null. */
export function originText(id: PathStageId, i: Pick<PathInputs, "config" | "status" | "statusCurrent">): string | null {
  const part = PART_OF[id];
  if (!part) return null;
  const live = i.statusCurrent ? i.status?.part_presets?.find((p) => p.part === part) : undefined;
  if (live) return `From preset ${live.name}${live.modified ? ", edited since" : ""}`;
  const name = i.config.active_part_presets?.[part];
  return name ? `Last saved or loaded with preset ${name}` : null;
}

const EDITOR: Partial<Record<PathStageId, { view: ViewId; label: string }>> = {
  source: { view: "routing", label: "Open Routing" },
  varispeed: { view: "pitch", label: "Open Pitch and speed" },
  dc_block: { view: "dc_block", label: "Open DC block" },
  pitch: { view: "pitch", label: "Open Pitch" },
  crossfeed: { view: "crossfeed", label: "Open Stereo image" },
  convolution: { view: "conv", label: "Open Convolution" },
  upsampling: { view: "ups", label: "Open Upsampling" },
  harmonics: { view: "harmonics", label: "Open Harmonics" },
  ab: { view: "ab", label: "Open A/B compare" },
  limiter: { view: "limiter", label: "Open Limiter" },
  output: { view: "out", label: "Open Output" },
};

function linksFor(id: PathStageId, config: EngineConfig): DetailLink[] {
  const links: DetailLink[] = [];
  if (id === "eq") links.push({ label: "Open Main EQ", target: { kind: "main_eq" }, title: "Open the main output's EQ, whichever device the EQ page showed last" });
  else if (EDITOR[id]) links.push({ label: EDITOR[id]!.label, target: { kind: "view", view: EDITOR[id]!.view } });
  if (config.ab && id !== "ab" && (SIDE_STAGES.has(id) || (id === "output" && bOwner(config.ab, "output") === "override"))) {
    links.push({ label: "Side B in A/B compare", target: { kind: "view", view: "ab" }, title: "Side B is set in A/B compare" });
  }
  if (id === "output") links.push({ label: "Open Device", target: { kind: "view", view: "device" }, title: "The device, its format and any other devices playing along" });
  return links;
}

function ownerLine(label: string, ra: string, rb: string | undefined, owner: Owner | undefined): SettingLine {
  return rb === undefined ? { label, a: ra } : { label, a: ra, b: rb, bOwner: owner };
}

/** Facts and notes for the selected stage. */
export function stageDetail(id: PathStageId, i: PathInputs, r: Route = buildRoute(i)): StageDetail {
  const { config, status } = i;
  const a = config.chain;
  const ab = config.ab;
  const b = resolvedB(config);
  const showB = !!ab && !!b;
  const live = r.live && !!status;
  const s = status!;
  const settings: SettingLine[] = [];
  const evidence: Fact[] = [];
  const notes: string[] = [];
  const perSide = SIDE_STAGES.has(id);
  let scope = ab ? (perSide ? "Per side" : "Shared by A and B") : "Main output";
  let parts: EqPartOwner[] | null = null;

  if (perSide) {
    const ra = sideReading(id, a, i);
    const rb = showB ? sideReading(id, b!, i) : null;
    const owner = bOwner(ab, id);
    settings.push(ownerLine("Stage", ra.summary, rb?.summary, rb ? owner : undefined));
    if (ab && !b) notes.push("Side B is set up, but the engine has not reported its resolved settings. B's values are unavailable.");
    if (ab && b) {
      if (owner === "inherits") notes.push("B follows A here: an edit to A changes both sides.");
      else if (owner === "override") {
        const own = bOwnParts(config, id);
        if (own) notes.push(ownGuidance(own));
      }
      else if (owner === "preset") notes.push("B plays a stored preset, so this stage is the preset's own.");
    }
  }

  switch (id) {
    case "source": {
      settings.push({ label: "Rate", a: config.rate.follow_source ? "Follows the source" : `Fixed at ${fmtRate(config.rate.default_rate)}` });
      if (live) {
        evidence.push({ label: "Processing rate", value: fmtRate(s.graph_rate) });
        if (s.source_bits) evidence.push({ label: "Source word", value: `${s.source_bits}-bit` });
        evidence.push({ label: "Sink", value: s.active_sink === "direct" ? "Audivane Direct" : "Audivane DSP" });
        evidence.push({ label: "Quantum", value: `${s.quantum} frames` });
      }
      break;
    }
    case "varispeed": {
      const v = config.varispeed;
      settings.push({ label: "Speed", a: !v?.enabled ? "Off" : `${fmtSpeedPercent(v.speed)}${v.keep_pitch ? ", pitch kept" : ""}` });
      if (ab) notes.push("Varispeed runs once, before the sides split, so A and B always play at the same speed.");
      const vs = s?.varispeed;
      if (live && vs) {
        evidence.push({ label: "Running", value: vs.active ? `${fmtSpeedPercent(vs.speed)}${vs.ramping ? ", ramping" : ""}` : "Not active" });
        if (vs.held) evidence.push({ label: "Held", value: vs.held.replace(/_/g, " ") });
        if (vs.latency_frames > 0) evidence.push({ label: "Added delay", value: `${vs.latency_frames} frames` });
      }
      break;
    }
    case "pitch": {
      if (live) {
        const q = (c: ChainConfig) => PITCH_QUALITY[effectivePitchQuality(c.pitch.quality, s.graph_rate)].label;
        if (pitchActive(a.pitch)) evidence.push({ label: showB ? "A quality at this rate" : "Quality at this rate", value: q(a) });
        if (showB && pitchActive(b!.pitch)) evidence.push({ label: "B quality at this rate", value: q(b!) });
      }
      break;
    }
    case "eq": {
      parts = eqPartOwners(ab);
      if (!ab) parts = null;
      if (config.outputs?.followers?.length) notes.push("This is the main output's EQ. Other devices are in Device.");
      if (live) evidence.push({ label: "Processing rate", value: fmtRate(s.graph_rate) });
      break;
    }
    case "convolution": {
      // A's calibration plays on B unless `calibration_b` gives B its own
      // bundle (its master's switch) or none (no master).
      const cal = config.calibration;
      const calB = ab?.calibration_b;
      if (cal || calB) {
        const on = (i.statusCurrent ? s?.calibration?.enabled : undefined) ?? cal?.enabled ?? true;
        const aText = cal ? `${cal.label}${on ? "" : " (off)"}` : "None";
        const bText = !calB ? aText : calB.master ? `${calB.label ?? "B's own bundle"}${calB.master.enabled ? "" : " (off)"}` : "None";
        settings.push(ab ? { label: "Room calibration", a: aText, b: bText, bOwner: calB ? "override" : "inherits" } : { label: "Room calibration", a: aText });
      }
      if (live) {
        evidence.push({ label: "Convolution delay", value: fmtMs(s.conv_latency_ms) });
        notes.push("The convolution delay is reported on its own. Part of it is already in the chain delay, so the two do not add up.");
        for (const w of s.conv_warnings ?? []) if (!w.device) notes.push(ab && w.side === "b" ? `B: ${w.message}` : w.message);
      }
      break;
    }
    case "upsampling": {
      settings.push({ label: "Rate target", a: upsTargetText(a), ...(ab ? { b: upsTargetText(a), bOwner: "shared" as Owner } : {}) });
      if (ab) notes.push("A and B always share the rate target. Only the filter can differ.");
      if (live) {
        evidence.push({ label: "Rates", value: `${fmtRate(s.graph_rate)} to ${fmtRate(s.output_rate)}` });
        evidence.push({ label: "Ratio", value: rateRatioText(s.rate_ratio) });
        const side = r.monitor === "b" ? 1 : 0;
        const bridge = r.blind ? null : s.fractional_bridges?.[side];
        if (bridge) evidence.push({ label: "Fractional bridge", value: `via ${fmtRate(bridge.intermediate_rate)}` });
        const note = fallbackNowNote(s.upsampler_fallback_now);
        if (note) notes.push(note);
      }
      break;
    }
    case "harmonics": {
      const pos = (c: ChainConfig | null) => (c && harmonicsOn(c.harmonics) ? positionText(volumePosition(c.harmonics!)) : "No Harmonics");
      settings.push(ownerLine("Volume point", pos(a), showB ? pos(b) : undefined, showB ? bOwner(ab, id) : undefined));
      if (live) {
        const lc = s.load_calibration ?? [];
        const fmt = (x: (typeof lc)[number] | undefined) => (x ? `${fmtDb(x.load_calibration_db)} dB${x.load_calibration_pending ? ", measuring" : ""}` : null);
        const la = fmt(lc[0]);
        if (la) evidence.push({ label: ab && !r.blind ? "Load calibration A" : "Load calibration", value: la });
        const lb = fmt(lc[1]);
        if (lb && !r.blind) evidence.push({ label: "Load calibration B", value: lb });
        if (s.load_calibration_held_generation !== undefined) notes.push("A Harmonics change is waiting for its load calibration. The previous path keeps playing until it lands.");
        if (s.circuit_floor) notes.push(s.circuit_floor.message);
      }
      break;
    }
    case "ab": {
      scope = "Shared by A and B";
      if (!ab) {
        settings.push({ label: "Side B", a: "Not set up" });
        notes.push("Set up side B in A/B compare to hear two versions of the chain.");
        break;
      }
      const d = describeB(ab);
      settings.push({ label: "Side B", a: d.title });
      settings.push({ label: "Kind", a: d.detail });
      settings.push({ label: "Level match", a: levelModeText(ab) });
      if (r.bUnavailable) notes.push("The engine has not reported side B's resolved settings.");
      if (r.pair === "running" && live && s.ab) {
        if (!r.blind) evidence.push({ label: "Playing", value: s.ab.current === "b" ? "B" : "A" });
        evidence.push({ label: "Gain on A", value: `${fmtDb(s.ab.gain_a_db, 2)} dB` });
        evidence.push({ label: "Gain on B", value: `${fmtDb(s.ab.gain_b_db, 2)} dB` });
        evidence.push({ label: "Shared headroom", value: `${fmtDb(-s.ab.headroom_db, 2)} dB` });
        if (s.ab.error) notes.push(s.ab.error);
      }
      if (r.pair === "starting") notes.push("A/B is set up but the engine is not running side B yet.");
      break;
    }
    case "volume": {
      settings.push({ label: "Controls", a: "Volume, balance and mute are in the top bar" });
      const posA = harmonicsOn(a.harmonics) ? positionText(volumePosition(a.harmonics!)) : "At the end of the chain";
      const posB = showB ? (harmonicsOn(b!.harmonics) ? positionText(volumePosition(b!.harmonics!)) : "At the end of the chain") : undefined;
      settings.push(ownerLine("Where it acts", posA, posB, posB ? bOwner(ab, "harmonics") : undefined));
      if (r.mode !== "dsp") notes.push("Digital volume and balance still apply on this route.");
      const v = s?.volume;
      if (v && volumeKnown(i)) {
        evidence.push({ label: "Volume", value: v.muted ? "Muted" : `${fmtLevelDb(v.volume_db)} dB` });
        if (Math.abs(v.balance_db) >= 0.05) evidence.push({ label: "Balance", value: `${fmtDb(v.balance_db)} dB` });
        if (v.ceiling_db !== null) evidence.push({ label: "Ceiling", value: `${fmtLevelDb(v.ceiling_db)} dB` });
        if (r.mode !== "dsp" || !harmonicsOn(a.harmonics)) evidence.push({ label: "Digital gain", value: `${fmtLevelDb(v.software_db)} dB` });
        if (v.hardware_muted) notes.push("The DAC's own playback switch is off. Turn it on in the system mixer.");
      } else {
        notes.push("The level shows once the engine reports it on this connection.");
      }
      break;
    }
    case "limiter": {
      const lim = a.limiter;
      settings.push({ label: "Ceiling", a: limiterOn(a) ? limiterSummary(lim) : "Off" });
      if (!limiterOn(a)) notes.push("The limiter is off: no limiter and no virtual DAC headroom.");
      if (ab) notes.push("A and B share one limiter after the mix.");
      if (r.mode !== "dsp") notes.push(r.mode === "direct" ? "Direct plays without the limiter." : "Bypass plays without the limiter.");
      // Only Auto holds headroom: Limit and Off have none to report.
      if (live && r.mode === "dsp" && lim?.mode === "auto_headroom") evidence.push({ label: "Headroom held", value: `${fmtDb(s.limiter_held_db, 1, false)} dB` });
      break;
    }
    case "output": {
      const ra = sideReading("output", a, i);
      const bo = bOwner(ab, "output");
      const rb = showB ? sideReading("output", b!, i) : null;
      settings.push(ownerLine("Bits and dither", ra.summary, rb?.summary, rb ? bo : undefined));
      settings.push({ label: "Device", a: config.device });
      // Side attribution and crossfades only while the pair runs: Direct,
      // bypass, B still starting and the overload's A/B off all play A alone.
      const pairRunning = r.pair === "running";
      if (showB && rb && rb.summary !== ra.summary) {
        notes.push(
          pairRunning
            ? "A and B quantize differently. The output switches quantizer halfway through each crossfade."
            : "B is set to quantize differently. That applies only while the A/B pair runs.",
        );
      }
      if (live) {
        evidence.push({ label: "Format", value: fmtSampleFormat(s.format) });
        evidence.push({ label: "Output rate", value: fmtRate(s.output_rate) });
        // `dither_bits` is chain A's bits capped at the device word. B with its
        // own bits quantizes to its own, under the same cap.
        const bOwnBits = pairRunning && showB && bo === "override" && rb && b!.output.bits !== a.output.bits;
        if (s.dither_bits !== null) evidence.push({ label: bOwnBits ? "A dither depth" : "Dither depth", value: `${s.dither_bits}-bit` });
        const word = containerBits(s.format);
        if (bOwnBits && !r.blind && word !== null) evidence.push({ label: "B dither depth", value: `${Math.min(b!.output.bits, word)}-bit` });
        evidence.push({ label: "Total latency", value: fmtMs(s.latency_ms) });
        if (r.mode === "dsp") evidence.push({ label: "Chain delay", value: fmtMs(s.filter_latency_ms) });
        notes.push("Total latency already includes the chain delay. The values are shown apart, never added.");
        const v = verdict(s.passthrough);
        evidence.push({ label: "Samples", value: v.label });
        if (r.mode === "direct") {
          if (s.bypass_resampler?.active) notes.push("The engine converts the rate on this route, with the configured bits and dither.");
          else if (i.volumeFresh && s.volume && Math.abs(s.volume.software_db) > 1e-9) notes.push("Digital volume applies on Direct. Below 32 bits the output is dithered.");
        }
      }
      break;
    }
    default:
      break;
  }

  if (!stageInPath(id, r)) {
    notes.unshift(r.mode === "direct" ? "Direct skips this stage. Its settings are kept." : r.overloadBypass ? "The overload fallback bypasses this stage until a chain setting changes." : "Bypass skips this stage. Its settings are kept.");
  }
  if (r.overload && stageMarks(id, r, config).length) {
    notes.push(`${r.overload.applied ? "Fallback running" : "Fallback accepted, still landing"}: ${r.overload.message}`);
  }

  return {
    id,
    name: PATH_NAME[id],
    scope,
    settings,
    origin: originText(id, i),
    parts,
    // The level has its own gate (this connection's, not refused since): it reads while idle too.
    evidence: id === "volume" ? (volumeKnown(i) ? evidence : null) : live ? evidence : null,
    notes: notes.filter(Boolean),
    links: linksFor(id, config),
  };
}

/** The limiter runs unless an engine reports it `off` (a current one stores Off as Limit). */
function limiterOn(chain: ChainConfig): boolean {
  return chain.limiter?.mode !== "off";
}

/** The sample word of a device format, bits (null: unknown). */
function containerBits(f: string | null | undefined): number | null {
  if (!f) return null;
  if (f.startsWith("s16")) return 16;
  if (f.startsWith("s24")) return 24;
  if (f.startsWith("s32") || f.startsWith("f32")) return 32;
  return null;
}

function volumeKnown(i: PathInputs): boolean {
  return i.volumeFresh && i.statusCurrent && i.conn === "up" && !!i.status?.volume;
}

function upsTargetText(chain: ChainConfig): string {
  const t = chain.upsampler.target;
  if (t === "off") return "Off";
  return upsamplingSummary({ ...chain.upsampler }).split(" · ").pop() ?? "On";
}

function levelModeText(ab: AbConfig): string {
  switch (ab.level.mode) {
    case "manual":
      return `Manual, ${fmtDb(ab.level.offset_db, 2)} dB`;
    case "measured":
      return `Measured, ${fmtDb(ab.level.offset_db, 2)} dB`;
    case "off":
      return "Off";
    default:
      return "Analytic match";
  }
}

/** The stage to show when none is remembered, or the remembered one is not a stage. */
export function reconcileSelection(v: unknown): PathStageId {
  return isPathStage(v) ? v : "eq";
}

/** The stage `key` moves to from `from` (arrows, Home, End), or null. */
export function stepSelection(from: PathStageId, key: string): PathStageId | null {
  const i = PATH_ORDER.indexOf(from);
  switch (key) {
    case "ArrowDown":
      return PATH_ORDER[Math.min(PATH_ORDER.length - 1, i + 1)];
    case "ArrowUp":
      return PATH_ORDER[Math.max(0, i - 1)];
    case "Home":
      return PATH_ORDER[0];
    case "End":
      return PATH_ORDER[PATH_ORDER.length - 1];
    default:
      return null;
  }
}

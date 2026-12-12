// Effect-stage helpers and shared access to stage defaults and summaries.
// Ranges and formulas follow docs/control-plane.md and crates/dsp-core.

import type {
  ChainConfig,
  DcBlockConfig,
  DitherKind,
  EngineState,
  LimiterConfig,
  LimiterMode,
  LimiterStatus,
  PitchConfig,
  PitchQuality,
  VarispeedConfig,
} from "../api/types";
import { crossfeedOn } from "./crossfeedEffects";
import { fmtRate, fmtSignedFixed, fmtTrimmedFixed } from "./format";
import { harmonicsOn } from "./harmonics/harmonicsEffects";
import { fmtSpeedPercent } from "./varispeed";

export {
  BINAURAL_TRIM,
  CROSSFEED_CUTOFF,
  CROSSFEED_FEED,
  STEREO_WIDTH,
  CROSSFEED_MODES,
  CROSSFEED_MATCHED_CORRELATION,
  defaultCrossfeed,
  STEREO_WIDTH_DETENTS,
  STEREO_WIDTH_SHAPES,
  stereoWidth,
  stereoWidthLabel,
  stereoWidthSideDb,
  crossfeedActive,
  crossfeedParams,
  crossfeedOn,
  crossfeedLabel,
  crossfeedBinaural,
  crossfeedSummary,
  crossfeedLevelDb,
  crossfeedPeakDb,
  crossfeedLoudnessDb,
  crossfeedResponse,
} from "./crossfeedEffects";

export {
  HARMONIC_DB,
  HARMONIC_DRIVE,
  CLIP_HEADROOM,
  CLIP_KNEE,
  CROSSOVER_IDLE,
  CROSSOVER_FEEDBACK_DB,
  CROSSOVER_LOOP_HZ,
  FLUX_CORNER,
  FLUX_BOOST,
  FLUX_H3,
  FLUX_CAL_LEVEL,
  TRANSFORMER_GAP,
  TRANSFORMER_DC_BIAS,
  TRANSFORMER_HYSTERESIS,
  FLUX_CAL,
  HYSTERESIS_H3,
  HYSTERESIS_CAL,
  HYSTERESIS_EQ_HZ,
  HYSTERESIS_EQ_DB,
  HYSTERESIS_ASYMMETRY,
  TAPE_SPEEDS_IPS,
  TAPE_SOL_GAP_DB,
  TAPE_BIAS_DB,
  TAPE_HEAD_BUMP_DB,
  TAPE_HEAD_BUMP_HZ,
  TAPE_GAP_UM,
  TAPE_FORMULATIONS,
  TILT_LOW_HZ,
  TILT_HIGH_HZ,
  TILT_DB,
  TILT_SLOPES,
  TILT_LOW_DEFAULT_SLOPE,
  TILT_HIGH_DEFAULT_SLOPE,
  withShelfSlope,
  SAG_DB,
  BIAS_DEPTH,
  ENVELOPE_MS,
  HARMONIC_DEFAULT_SIGNS,
  DEFAULT_HARMONICS_PRESET,
  defaultHarmonics,
  layerFromPreset,
  configFromSystem,
  loadsOf,
  rememberedLoads,
  rememberLoads,
  stageSystem,
  layerPresetId,
  layerDiffers,
  stageModified,
  systemChain,
  defaultTilt,
  orderShelves,
  tiltFlat,
  defaultSag,
  defaultBias,
  SUPPLY_TYPICAL,
  defaultScreen,
  sagRailDb,
  sagScreenDb,
  sagOn,
  biasOn,
  layerSagDepth,
  layerDynamic,
  withSag,
  LOAD_EXPONENT,
  DEFAULT_LOAD_EXPONENT,
  LOAD_LAW_PROFILES,
  loadLawOn,
  loadLawEffectiveLow,
  matchLoadLawProfile,
  withLoadLaw,
  editLoadLaw,
  clipForDevice,
  withClip,
  withCrossover,
  withBias,
  tapeMachineDefaults,
  tapeEqsAt,
  tapeHeadBumpHz,
  hysteresisEqOn,
  defaultHysteresisEq,
  layerModified,
  resetLayer,
  LAYER_KINDS,
  layerName,
  withLayer,
  removeLayer,
  moveLayer,
  movedIndex,
  withOrderLevel,
  withOrderSign,
  withTilt,
  withOrderTilt,
  HARMONICS_READOUT_ORDERS,
  firstAliasedFreq,
  freqCurves,
  sweepCurves,
  harmonicsPeakDb,
  harmonicsOn,
  CIRCUIT_KINDS,
  harmonicsDeviceName,
  harmonicsSummary,
  sameJson,
} from "./harmonics/harmonicsEffects";
export type { KeptLoads, LoadLawProfile } from "./harmonics/harmonicsEffects";

// ---------------------------------------------------------------- ranges

export const DC_CUTOFF = { min: 1, max: 20, def: 5 } as const;
export const PITCH_CENTS = { min: -1200, max: 1200 } as const;
export const LIMITER_CEILING = { min: -6, max: 0, def: -0.5 } as const;
export const LIMITER_LOOKAHEAD = { min: 5, max: 20, def: 5 } as const;
export const LIMITER_RELEASE = { min: 10, max: 2000, def: 100 } as const;

// ---------------------------------------------------------------- DC block

export function dcBlockOn(c: DcBlockConfig | null | undefined): boolean {
  return !!c && (c.enabled ?? true);
}

export function dcBlockSummary(c: DcBlockConfig | null | undefined): string {
  if (!dcBlockOn(c)) return "Off";
  return `${fmtTrimmedFixed(c!.cutoff_hz)} Hz high-pass`;
}

/** Magnitude of the 2nd-order Butterworth high-pass at `f` (analog prototype; the engine prewarps), dB. */
export function dcBlockDb(cutoffHz: number, f: number): number {
  const r = Math.pow(f / cutoffHz, 4);
  return 10 * Math.log10(r / (1 + r));
}

// ---------------------------------------------------------------- pitch

export const PITCH_QUALITY: Record<PitchQuality, { label: string; latencyMs: number; title: string }> = {
  low: { label: "Low", latencyMs: 120, title: "Fastest: 120 ms window, 30 ms hop, least CPU. Adds an audible warble on pure tones (faint sidebands about 33 Hz either side, around −50 dB, and a few cents of pitch drift) and can smear transients. Fine for speech or a quick preview; High and Max are far cleaner." },
  high: { label: "High", latencyMs: 120, title: "The default: 120 ms window, 15 ms hop. Runs as Low above 192 kHz." },
  max: { label: "Max", latencyMs: 240, title: "240 ms window: the smoothest tone, twice the delay. Runs as High above 96 kHz." },
};

/** The quality the engine actually runs at a source rate (it steps down at high rates). */
export function effectivePitchQuality(q: PitchQuality, rate: number): PitchQuality {
  if (q === "max" && rate > 96000) return effectivePitchQuality("high", rate);
  if (q === "high" && rate > 192000) return "low";
  return q;
}

/** Effective shift in cents (same rule as `PitchConfig::effective_cents`). */
export function pitchCents(p: PitchConfig | null | undefined): number {
  if (!p) return 0;
  if (p.reference_hz != null && p.target_hz != null && p.reference_hz > 0 && p.target_hz > 0) {
    return 1200 * Math.log2(p.target_hz / p.reference_hz);
  }
  if (p.semitones != null) return p.semitones * 100;
  return p.cents;
}

/** Whether the shifter changes the sound (the engine's `is_active`): on, with a shift. */
export function pitchActive(p: PitchConfig | null | undefined): boolean {
  return !!p && p.enabled && pitchCents(p) !== 0;
}

export function pitchUsesTuning(p: PitchConfig | null | undefined): boolean {
  return !!p && p.reference_hz != null && p.target_hz != null;
}

/** "+3 st −14 ¢", "−50 ¢", "0". */
export function fmtCents(cents: number): string {
  const c = Math.round(cents * 10) / 10;
  if (c === 0) return "0 ¢";
  const st = Math.trunc(c / 100);
  const rest = Math.round((c - st * 100) * 10) / 10;
  const parts: string[] = [];
  if (st !== 0) parts.push(`${st > 0 ? "+" : "−"}${Math.abs(st)} st`);
  if (rest !== 0) parts.push(`${rest > 0 ? "+" : "−"}${fmtTrimmedFixed(Math.abs(rest))} ¢`);
  return parts.join(" ");
}

/** A shift as cents only (the other ways of stating it cleared). */
export function pitchWithCents(p: PitchConfig, cents: number): PitchConfig {
  const c = Math.max(PITCH_CENTS.min, Math.min(PITCH_CENTS.max, Math.round(cents * 10) / 10));
  return { ...p, cents: c, semitones: null, reference_hz: null, target_hz: null };
}

/** A shift as a tuning change, reference → target Hz. */
export function pitchWithTuning(p: PitchConfig, referenceHz: number, targetHz: number): PitchConfig {
  return { ...p, cents: 0, semitones: null, reference_hz: referenceHz, target_hz: targetHz };
}

/**
 * The same shift as a tuning change (reference 440 Hz), for the Tuning
 * editor. The shift and the on/off state stay exactly as they were.
 */
export function pitchAsTuning(p: PitchConfig): PitchConfig {
  if (pitchUsesTuning(p)) return p;
  const c = pitchCents(p);
  return { ...p, cents: 0, semitones: null, reference_hz: 440, target_hz: 440 * Math.pow(2, c / 1200) };
}

/** The same shift in cents, for the Cents editor; the on/off state stays. */
export function pitchAsCents(p: PitchConfig): PitchConfig {
  if (!pitchUsesTuning(p) && p.semitones == null) return p;
  // Rounded only to 1e-9 cents, which clears float noise from the Hz round trip
  // but keeps the shift that was playing (the field rounds for display only).
  const c = Math.max(PITCH_CENTS.min, Math.min(PITCH_CENTS.max, Math.round(pitchCents(p) * 1e9) / 1e9));
  return { ...p, cents: c, semitones: null, reference_hz: null, target_hz: null };
}

export function pitchSummary(p: PitchConfig | null | undefined): string {
  if (!p || !p.enabled) return "Off";
  const c = pitchCents(p);
  if (c === 0) return "On · no shift";
  const q = PITCH_QUALITY[p.quality]?.label ?? p.quality;
  if (pitchUsesTuning(p)) return `${fmtTrimmedFixed(p.reference_hz!)} → ${fmtTrimmedFixed(p.target_hz!)} Hz · ${q.toLowerCase()}`;
  return `${fmtCents(c)} · ${q.toLowerCase()}`;
}

/** The Pitch page's one switch reads on when either pitch shift or varispeed is on. */
export function pitchPageOn(p: PitchConfig | null | undefined, v: VarispeedConfig | null | undefined): boolean {
  return !!p?.enabled || !!v?.enabled;
}

/** The sidebar line for the Pitch page: the shift and the speed, when set. */
export function pitchPageSummary(p: PitchConfig | null | undefined, v: VarispeedConfig | null | undefined): string {
  if (!pitchPageOn(p, v)) return "Off";
  const parts: string[] = [];
  if (p?.enabled && pitchCents(p) !== 0) parts.push(pitchSummary(p));
  if (v?.enabled && Math.abs(v.speed - 1) > 1e-9) parts.push(`${parts.length ? "speed" : "Speed"} ${fmtSpeedPercent(v.speed)}`);
  return parts.length ? parts.join(" · ") : "On · no shift";
}

// ---------------------------------------------------------------- limiter

export function defaultLimiter(): LimiterConfig {
  return { mode: "auto_headroom", ceiling_dbfs: LIMITER_CEILING.def, lookahead_ms: LIMITER_LOOKAHEAD.def, release_ms: LIMITER_RELEASE.def };
}

/** The Limiter line: the ceiling and the virtual DAC headroom ("−0.5 dBTP, headroom Auto"). The limiter always runs: a missing config is the default, `off` plays as `limit`. */
export function limiterSummary(c: LimiterConfig | null | undefined): string {
  const lim = c ?? defaultLimiter();
  return `${fmtSignedFixed(lim.ceiling_dbfs)} dBTP, headroom ${lim.mode === "auto_headroom" ? "Auto" : "Off"}`;
}

/** The look-ahead delay the engine adds at an output rate: whole frames, rounded up. */
export function limiterDelay(lookaheadMs: number, outputRate: number): { frames: number; ms: number } {
  if (!(outputRate > 0)) return { frames: 0, ms: lookaheadMs };
  const frames = Math.ceil((outputRate * lookaheadMs) / 1000 - 1e-9);
  return { frames, ms: (frames / outputRate) * 1000 };
}

/** "onsets" in limit mode, "headroom steps" in auto mode. */
export function limiterEventLabel(mode: LimiterMode): string {
  return mode === "auto_headroom" ? "headroom steps" : "onsets";
}

// ---------------------------------------------------------------- dither

export interface DitherInfo {
  kind: DitherKind;
  label: string;
  group: "dither" | "shaping";
  text: string;
  /** Lowest output rate the mode is meant for, Hz, or null for any. */
  minRate: number | null;
  /** Rate advice in words, or null. */
  rateNote: string | null;
}

export const DITHERS: DitherInfo[] = [
  { kind: "none", label: "Off", group: "dither", text: "Plain rounding: the rounding error stays tied to the signal (low-level distortion).", minRate: null, rateNote: null },
  { kind: "tpdf", label: "TPDF", group: "dither", text: "Triangular dither: flat noise that does not follow the music. The safe default.", minRate: null, rateNote: null },
  { kind: "headroom_tpdf", label: "TPDF + headroom", group: "dither", text: "Triangular dither with 1 LSB of headroom kept free, so rounding never clips.", minRate: null, rateNote: null },
  { kind: "rectangular", label: "Rectangular", group: "dither", text: "Uniform dither: simple, with a higher noise floor than TPDF.", minRate: null, rateNote: null },
  { kind: "gaussian", label: "Gaussian", group: "dither", text: "Gaussian dither: quieter in silence, but the error depends a little on the signal.", minRate: null, rateNote: null },
  {
    kind: "highpass_tpdf",
    label: "High-pass TPDF",
    group: "dither",
    text: "Triangular dither with its noise moved up in frequency (the rounding error itself is not shaped).",
    minRate: 88200,
    rateNote: "Best at 88.2 kHz or higher.",
  },
  {
    kind: "shaped",
    label: "Classic shaped",
    group: "shaping",
    text: "The original noise shaper: adapts to the rate and pushes noise where hearing is least sensitive. Plain TPDF below 44.1 kHz. Most useful at 16 bits.",
    minRate: null,
    rateNote: null,
  },
  { kind: "feedback1", label: "Gentle", group: "shaping", text: "One-tap error feedback: a gentle cut of noise in the audio band.", minRate: 88200, rateNote: "Best at 88.2 kHz or higher." },
  { kind: "feedback5", label: "Broad", group: "shaping", text: "Five-tap error feedback: a broad cut of noise in the audio band (about 9 dB at 352.8 kHz).", minRate: 88200, rateNote: "Best at 88.2 kHz or higher." },
  {
    kind: "resonant5",
    label: "Resonant 5",
    group: "shaping",
    text: "Fifth-order shaper with two resonators: a deep cut in the audio band at very high rates.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher, strongest at 705.6 kHz; at lower rates it adds audible noise.",
  },
  {
    kind: "resonant9",
    label: "Resonant 9",
    group: "shaping",
    text: "Ninth-order shaper with two resonators: about 24 dB less audio-band noise at 352.8 kHz.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher; at 176.4 kHz it leaves a noise peak near 18 kHz.",
  },
  {
    kind: "integrator15",
    label: "Deep 15",
    group: "shaping",
    text: "Fifteenth-order shaper: the deepest audio-band cut (about 48 dB at 705.6 kHz), 16 LSB of headroom.",
    minRate: 352800,
    rateNote: "Needs 352.8 kHz or higher, preferably 705.6 kHz; below that it raises audible noise.",
  },
];

export function ditherInfo(kind: DitherKind): DitherInfo | undefined {
  return DITHERS.find((d) => d.kind === kind);
}

/** Advice when the output runs below the rate a mode is made for, or null. */
export function ditherRateWarning(kind: DitherKind, outputRate: number | null | undefined): string | null {
  const d = ditherInfo(kind);
  if (!d?.minRate || !outputRate || outputRate >= d.minRate) return null;
  return `${d.rateNote} The output runs at ${fmtRate(outputRate)} now.`;
}

// ---------------------------------------------------------------- the chain

/** Whether each new stage is doing anything (for the sidebar power buttons). */
export function stagesOn(chain: ChainConfig) {
  return {
    dc_block: dcBlockOn(chain.dc_block),
    // The power button shows `enabled`: on at 0 cents is on, as a no-op.
    pitch: !!chain.pitch?.enabled,
    crossfeed: crossfeedOn(chain.crossfeed),
    harmonics: harmonicsOn(chain.harmonics),
    limiter: !!chain.limiter && chain.limiter.mode !== "off",
  };
}

// ---------------------------------------------------------------- telemetry

/**
 * State text for the Limiter view's gain-reduction meter.
 *
 * The engine's `MeterBank` retains `limiter.active` from the last processed
 * block after playback stops, so pair it with `status.state === "playing"`
 * (when status is known) to distinguish audio flowing through the limiter
 * from stopped/idle states.
 */
export function limiterMeterState(
  lim: LimiterStatus | undefined,
  engineState: EngineState | undefined,
): { inPath: boolean; text: string } {
  if (!lim) return { inPath: false, text: "No reading yet" };
  const playing = engineState === undefined ? true : engineState === "playing";
  if (!lim.active || !playing) {
    return { inPath: false, text: "Not in the path (Direct, bypass or nothing playing)" };
  }
  const gr = Math.max(0, lim.gain_reduction_db);
  return {
    inPath: true,
    text: gr > 0.05 ? "Reducing" : "Playing, below the ceiling: no reduction",
  };
}

/** The largest value pushed within the last `windowMs` (a real rolling maximum). */
export class RollingMax {
  private items: { t: number; v: number }[] = [];
  constructor(private windowMs: number) {}
  push(t: number, v: number) {
    // Older values no larger than this one can never be the maximum again.
    while (this.items.length && this.items[this.items.length - 1].v <= v) this.items.pop();
    this.items.push({ t, v });
  }
  max(now: number): number {
    while (this.items.length && now - this.items[0].t > this.windowMs) this.items.shift();
    return this.items.length ? this.items[0].v : 0;
  }
}

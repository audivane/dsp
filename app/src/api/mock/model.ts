// The mock's model of the daemon's data: base chains, chain and A/B normalisation
// (Serde defaults), and the rate plans its device ladders try.

import { DEFAULT_CUSTOM_FIELDS, RECOMMENDED_PRESET, legacyToDesign, type LegacyCustomFields } from "./upsamplerAdapter";
import { DEVICES, HD650, IR_DIR, MOCK_LIMITS, RATES_44, RATES_48, RATES_HIGH, clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { MAX_INTEGER_RATIO, pastTermLimit, rateRatioOf, resolveRateRatio } from "../../lib/upsampling/upsamplerRate";
import { autoPreampDb } from "../../lib/eq/eqmath";
import { bandCount, convList, deepEqual, emptyEq, eqIsActive, normalizeEq } from "../../lib/chain";
import { catalogueDesign } from "./mockCatalogue";
import { crossfeedActive, defaultCrossfeed, defaultHarmonics } from "../../lib/effects";
import { isSameDevice } from "../../lib/device/devices";
import { materializeB, patchError, chainB as rawChainB } from "../../lib/ab/abPatch";
import { normalizeTilt } from "../../lib/eq/tilt";
import { presetRatioNeed } from "../../lib/upsampling/filterPresets";
import { sameDesign } from "../../lib/upsampling/filterDesign";
import type { AbB, AbConfig, Band, ChainConfig, DcBlockConfig, DeviceCapabilities, DeviceInfo, FilterDesign, FilterPreset, Preset, PresetPart, RateRatio, SampleFormat } from "../types";

export function eqProfile(name: string, bands: Band[]) {
  return { name, version: 2, preamp_db: Math.floor(autoPreampDb(bands, 48000) * 10) / 10 || 0, linked_enabled: true, bands: clone(bands) };
}

/** The preset a design is the expansion of (runtime kinds, unchanged copies), for the mock's model. */
export function modelPreset(d: FilterDesign | null): string | null {
  if (!d) return null;
  if (d.kind === "cascade") return ({ fir: "cascade_fir", fir_minimum: "cascade_fir_mp", fir_asymmetric: "cascade_fir_asym", frequency_sampled: "cascade_fft", elliptic: "cascade_elliptic", inverse_chebyshev: "cascade_inverse_chebyshev" } as const)[d.stage];
  if (d.kind === "interpolator") return d.method;
  if (d.kind === "block_fft") return "input" in d.block ? (d.overlap === "half" ? "block_fft_fast" : "block_fft") : "block_fft_large";
  if (!d.based_on || d.based_on === RECOMMENDED_PRESET) return null;
  const base = catalogueDesign(d.based_on);
  return base && sameDesign(base, d) ? d.based_on : null;
}

/** The demo's initial Custom upsampler: 4x Kaiser, cut off to stop at the Nyquist. */
export const DEMO_CUSTOM_FIELDS: LegacyCustomFields = { ...DEFAULT_CUSTOM_FIELDS, cutoff_mode: "nyquist_stop" };

/** The demo's initial chain: the crossfeed impulse response listed but off. */
export function baseChain(): ChainConfig {
  return {
    eq: eqProfile("HD650 AutoEQ", HD650),
    limiter: { mode: "off", ceiling_dbfs: -0.5, lookahead_ms: 5, release_ms: 100 },
    convolution: [
      { enabled: true, ir_path: IR_DIR + "Living room correction.wav", gain_db: 0, name: null },
      { enabled: false, ir_path: IR_DIR + "HD650 crossfeed.wav", gain_db: -1, name: null },
    ],
    pitch: { enabled: true, cents: 0, quality: "high" },
    upsampler: {
      target: { ratio: 4 },
      preset: null,
      design: legacyToDesign(DEMO_CUSTOM_FIELDS),
    },
    output: { bits: 24, dither: "tpdf" },
  };
}

/** `ChainConfig::default()` with an EQ: what `import_apo` stores. */
export function defaultChain(eq: ChainConfig["eq"]): ChainConfig {
  return {
    eq,
    limiter: { mode: "auto_headroom", ceiling_dbfs: -0.5, lookahead_ms: 5, release_ms: 100 },
    convolution: [],
    pitch: { enabled: true, cents: 0, quality: "high" },
    upsampler: {
      target: "off",
      preset: null,
      design: legacyToDesign(DEFAULT_CUSTOM_FIELDS),
    },
    output: { bits: 24, dither: "tpdf" },
  };
}

export function flatChain(): ChainConfig {
  const c = baseChain();
  return { ...c, eq: emptyEq("Flat"), convolution: [] };
}

export function capsFor(device: string): DeviceCapabilities | null {
  const card = DEVICES.find((d) => sameDevice(d, device))?.card ?? "";
  const row = (rate: number, formats: [SampleFormat, number | null][]) => ({ rate, formats: formats.map(([format, sbits]) => ({ format, sbits })) });
  const sorted = (rates: number[]) => [...rates].sort((a, b) => a - b);
  const width = card === "IFACE" ? 8 : 2;
  const caps = (rows: ReturnType<typeof row>[]): DeviceCapabilities => ({
    device,
    channels: width,
    channels_min: width,
    channels_max: width,
    rates: rows,
    rate_min: rows[0]?.rate ?? 0,
    rate_max: rows[rows.length - 1]?.rate ?? 0,
    formats: (["s16", "s24", "s24_3", "s32"] as SampleFormat[]).filter((f) => rows.some((r) => r.formats.some((c) => c.format === f))),
  });
  switch (card) {
    case "USBMAIN":
      return caps(
        sorted([...RATES_44, ...RATES_48]).map((r) =>
          row(r, [["s16", 16], ["s24", 24], ...(r <= 192000 ? ([["s24_3", 24]] as [SampleFormat, number][]) : []), ["s32", 24]]),
        ),
      );
    case "PCH":
      return caps([44100, 48000, 96000, 192000].map((r) => row(r, [["s16", 16], ["s24", 24], ["s32", 32]])));
    case "HDMI":
      return caps([44100, 48000, 96000, 192000].map((r) => row(r, [["s16", 16], ["s24", 24], ["s32", 24]])));
    case "Loopback":
      return caps(sorted([...RATES_44, ...RATES_48]).map((r) => row(r, [["s16", 16], ["s24", 24], ["s24_3", 24], ["s32", 32]])));
    case "SPK":
      return caps([row(48000, [["s16", 16]])]);
    case "USB48":
      return caps([row(48000, [["s16", 16], ["s24", 24], ["s32", 24]])]);
    case "IFACE":
      return caps([44100, 48000, 88200, 96000, 176400, 192000].map((r) => row(r, [["s32", 24]])));
    case "USB":
      return caps(
        sorted([...RATES_44, ...RATES_48, ...RATES_HIGH]).map((r) => row(r, [...(r <= 768000 ? ([["s16", 16], ["s24", 24]] as [SampleFormat, number][]) : []), ["s32", 32]])),
      );
    default:
      return null;
  }
}

/** Ratio ladder like io-alsa `ratio_ladder`. */
export function ladder(desired: number): number[] {
  const out: number[] = [];
  let r = Math.max(1, desired);
  for (;;) {
    out.push(r);
    if (r === 1) return out;
    r = (r & (r - 1)) === 0 ? r / 2 : r - 1;
  }
}

export const ONE: RateRatio = { up: 1, down: 1 };

export const outRate = (rate: number, r: RateRatio) => Math.round((rate * r.up) / r.down);
export const ratioStr = (r: RateRatio) => (r.down === 1 ? `x${r.up}` : `${r.up}/${r.down}`);

/** Whether the device plays `rate` in one of `formats` (empty: any). */
export function devicePlaysAt(caps: DeviceCapabilities, rate: number, formats: SampleFormat[]): SampleFormat | null {
  const at = caps.rates.find((r) => r.rate === rate);
  if (!at) return null;
  if (formats.length === 0) return at.formats[0]?.format ?? null;
  return formats.find((x) => at.formats.some((c) => c.format === x)) ?? null;
}

/**
 * The ratios an open tries for a target at `rate`, like io-alsa's ladders:
 * integer targets halve (powers of two) or step down to 1, a fractional or
 * decimating ratio is tried then 1, and `max_rate_any` follows its family
 * rule (README "Rate policy"), skipping what the chain cannot be built for.
 */
export function ratioCandidates(chain: ChainConfig, rate: number, caps: DeviceCapabilities | null, formats: SampleFormat[]): RateRatio[] {
  const t = chain.upsampler.target;
  const want = resolveRateRatio(t, rate);
  const pName = chain.upsampler.preset;
  const buildable = (r: RateRatio) => (r.down === 1 || !pastTermLimit(r, rate))
    && (!pName || pName === RECOMMENDED_PRESET || presetRatioNeed(pName as FilterPreset, r, MOCK_LIMITS.max_kernel_taps) === null);
  if (want.down !== 1) return [want, ONE].filter(buildable);
  if (t !== "off" && "max_rate_any" in t && caps) {
    const cap = t.max_rate_any;
    const plays = (r: number) => devicePlaysAt(caps, r, formats) !== null;
    const same: RateRatio[] = [];
    for (let k = MAX_INTEGER_RATIO; k >= 2; k--) if (rate * k <= cap && plays(rate * k)) same.push({ up: k, down: 1 });
    const fractional = [...RATES_44, ...RATES_48, ...RATES_HIGH]
      .filter((r) => r !== rate && r <= cap && plays(r))
      .sort((a, b) => b - a)
      .map((r) => rateRatioOf(rate, r))
      .filter((r) => r.down !== 1 && buildable(r));
    const other = fractional.filter((r) => r.up > r.down);
    const below = fractional.filter((r) => r.up < r.down);
    const sameBest = same.length ? rate * same[0].up : rate;
    const otherBest = other.length ? outRate(rate, other[0]) : 0;
    const cross = other.length > 0 && (same.length === 0 || otherBest >= 2 * sameBest);
    return cross ? [...other, ...same, ONE, ...below] : [...same, ...other, ONE, ...below];
  }
  return ladder(want.up).map((k) => ({ up: k, down: 1 }));
}

/** Like io-alsa `plan_open`: the first ratio on the ladder with a usable format. */
export function planOpen(caps: DeviceCapabilities, rate: number, candidates: RateRatio[], formats: SampleFormat[]): { ratio: RateRatio; format: SampleFormat } | null {
  for (const r of candidates.length ? candidates : [ONE]) {
    const f = devicePlaysAt(caps, outRate(rate, r), formats);
    if (f) return { ratio: r, format: f };
  }
  return null;
}

/** Like the daemon's `mark_active`: `hw:CARD=USB,DEV=0`, `hw:USB,0`, `hw:USB`, `hw:USB,0,0` and `hw:0,0` are one device. */
export function sameDevice(d: DeviceInfo, configured: string): boolean {
  return isSameDevice(d, configured);
}

export function pitchIsActive(p: ChainConfig["pitch"]): boolean {
  if (!p || !p.enabled) return false;
  if (p.reference_hz != null && p.target_hz != null && p.reference_hz > 0 && p.target_hz > 0) {
    return p.reference_hz !== p.target_hz;
  }
  if (p.semitones != null) return p.semitones !== 0;
  return p.cents !== 0;
}

/** Explicit fixed-coefficient dither modes run the quantizer on their own. */
export function ditherEnablesProcessing(d: ChainConfig["output"]["dither"]): boolean {
  return d !== "none" && d !== "tpdf" && d !== "shaped";
}

/** Mirrors `DcBlockConfig` serde decoding (object, sequence/array, or null/omitted). */
export function normalizeDcBlock(raw: unknown): DcBlockConfig | null {
  if (raw === null || raw === undefined) return null;
  if (Array.isArray(raw)) {
    if (raw.length > 2) {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block array must have at most 2 elements");
    }
    let enabled = true;
    if (raw.length >= 1) {
      if (typeof raw[0] !== "boolean") {
        throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block.enabled must be a boolean");
      }
      enabled = raw[0];
    }
    let cutoff_hz = 5.0;
    if (raw.length >= 2) {
      if (typeof raw[1] !== "number") {
        throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block.cutoff_hz must be a number");
      }
      cutoff_hz = raw[1];
    }
    return { enabled, cutoff_hz };
  }
  if (typeof raw !== "object") {
    throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block must be an object or null");
  }
  const r = raw as Record<string, unknown>;
  let enabled = true;
  if (r.enabled !== undefined) {
    if (typeof r.enabled !== "boolean") {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block.enabled must be a boolean");
    }
    enabled = r.enabled;
  }
  let cutoff_hz = 5.0;
  if (r.cutoff_hz !== undefined) {
    if (typeof r.cutoff_hz !== "number") {
      throw new DaemonError(ErrorCode.INVALID_PARAMS, "dc_block.cutoff_hz must be a number");
    }
    cutoff_hz = r.cutoff_hz;
  }
  return { enabled, cutoff_hz };
}

/** Serde defaults and the daemon's `normalize` of one stored chain. */
export function normalizeChainFields(raw: Partial<ChainConfig>): ChainConfig {
  const chain: ChainConfig = { ...defaultChain(null), ...raw };
  if (chain.dc_block !== undefined) chain.dc_block = normalizeDcBlock(chain.dc_block);
  // Serde field defaults: a patch like `{"crossfeed": {"enabled": true}}` on a
  // chain without the stage fills the rest in.
  if (chain.crossfeed) chain.crossfeed = { ...defaultCrossfeed(), ...(chain.crossfeed as Partial<NonNullable<ChainConfig["crossfeed"]>>) };
  if (chain.harmonics) chain.harmonics = { ...defaultHarmonics(), ...(chain.harmonics as Partial<NonNullable<ChainConfig["harmonics"]>>) };
  // A removed `Option` field (`{"design": null}` in a merge patch) reads back as None.
  if (chain.upsampler) chain.upsampler = { ...chain.upsampler, preset: chain.upsampler.preset ?? null, design: chain.upsampler.design ?? null };
  if (chain.pitch) chain.pitch = { enabled: true, cents: 0, quality: "high", ...(chain.pitch as Partial<NonNullable<ChainConfig["pitch"]>>) };
  if (chain.eq) chain.eq = normalizeEq(chain.eq);
  if (chain.eq?.tilt) chain.eq.tilt = normalizeTilt(chain.eq.tilt);
  if (chain.eq?.tilt_high) chain.eq.tilt_high = normalizeTilt(chain.eq.tilt_high);
  return chain;
}

/**
 * Mirrors Serde field defaults + the daemon's `set_ab` check and
 * `normalize_ab`: B is materialised from `b` and chain A. A full chain B
 * keeps its filter; its target, limiter and output follow chain A (`notes`
 * says so). A patch on a shared field is refused.
 */
export function normalizeAbWithChainA(raw: unknown, chainA: ChainConfig): { ab: AbConfig; notes: string[] } {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab must be an object or null");
  }
  const rawAb = raw as Partial<AbConfig>;
  const rawB = rawAb.b as unknown;
  if (typeof rawB !== "object" || rawB === null || Array.isArray(rawB) || (!("patch" in rawB) && !("chain" in rawB))) {
    throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab.b must be {patch} or {chain}");
  }
  const notes: string[] = [];
  let b: AbB;
  if ("chain" in rawB) {
    const chain = normalizeChainFields(clone((rawB as { chain: Partial<ChainConfig> }).chain));
    const changed = [
      !deepEqual(chain.upsampler.target, chainA.upsampler.target) && "upsampler.target",
      !deepEqual(chain.limiter, chainA.limiter) && "limiter",
      !deepEqual(chain.output, chainA.output) && "output",
    ].filter(Boolean);
    if (changed.length) notes.push(`side B's ${changed.join(" and ")} now follow chain A`);
    b = { chain: materializeB(chainA, { chain }) };
  } else {
    const patch = (rawB as { patch: unknown }).patch;
    const err = patchError(patch);
    if (err) throw new DaemonError(ErrorCode.INVALID_PARAMS, err);
    b = { patch: clone(patch) as AbB extends { patch: infer P } ? P : never };
  }
  const chain_b = normalizeChainFields(materializeB(chainA, b));
  const level: AbConfig["level"] =
    rawAb.level === undefined
      ? { mode: "analytic", weighting: "k" }
      : rawAb.level.mode === "analytic"
        ? { mode: "analytic", weighting: rawAb.level.weighting ?? "k" }
        : clone(rawAb.level);
  const headroom: AbConfig["headroom"] = rawAb.headroom === undefined ? { mode: "auto" } : clone(rawAb.headroom);
  const ab: AbConfig = { b, chain_b, level, headroom };
  if (typeof rawAb.label === "string") ab.label = rawAb.label;
  return { ab, notes };
}

/** Chain B as the daemon deserialises it: materialised, then Serde's field defaults. */
export function chainB(ab: AbConfig, a: ChainConfig): ChainConfig {
  return normalizeChainFields(rawChainB(ab, a));
}

/** Mirrors `ChainConfig::is_passthrough` in the daemon. */
export function chainIsPassthrough(chain: ChainConfig): boolean {
  const eqActive = eqIsActive(chain.eq);
  const conv = convList(chain).some((c) => c.enabled);
  const dcBlockActive = chain.dc_block != null && (chain.dc_block.enabled ?? true);
  return (
    !dcBlockActive &&
    !crossfeedActive(chain.crossfeed) &&
    !eqActive &&
    !conv &&
    !pitchIsActive(chain.pitch) &&
    !(chain.harmonics?.enabled ?? false) &&
    (chain.limiter?.mode ?? "off") === "off" &&
    chain.upsampler.target === "off" &&
    !ditherEnablesProcessing(chain.output.dither)
  );
}

export function bandsCountOfChain(chain: ChainConfig): number {
  return bandCount(chain.eq);
}

export type MockPreset = Preset & { modified_unix: number };

export function presetKey(part: PresetPart | undefined, name: string): string {
  return `${part ?? ""}/${name}`;
}

// Upsampling: the mock's filter design model, response plots and rate admissions.

import { MOCK_LIMITS } from "./fixtures";
import { bandRate, chainMaxBlock, upsamplerEngineBlock } from "../../lib/upsampling/filterDesign";
import { catalogueDesign } from "./mockCatalogue";
import { kaiserAttenuationDb, nyquistStopCutoff } from "../../lib/upsampling/upsamplerLimits";
import { modelPreset, outRate } from "./model";
import { presetCutoffFraction, presetEntry, presetRationalTaps, presetTapsPerInput, rationalPipelines } from "../../lib/upsampling/filterPresets";
import { rateAdmissions } from "./cpuBudget";
import { resolveRateRatio } from "../../lib/upsampling/upsamplerRate";
import { type LegacyUpsampler, RECOMMENDED_PRESET, fromUpsamplerConfig } from "./upsamplerAdapter";
import { type MockCheckContext, bandPassbandEnd, checkDesign as mockCheckDesign, designFallbacks as mockDesignFallbacks } from "./mockDesignCheck";
import type { DesignPlan, FilterDesign, FilterPhase, FilterPreset, RateAdmission, RateRatio, UpsamplerConfig, UpsamplerResponse } from "../types";
import type { MockDaemon } from "./daemon";
import { tunableMagnitude, tunableMockDesign } from "./mockTunable";

/** A design as the mock pictures it (see `MockDaemon.design`). */
export interface MockDesign {
  ratio: RateRatio;
  taps: number;
  phase: FilterPhase;
  cutoff: number;
  atten: number;
  beta: number;
  tw: number;
  /** Output frames. */
  latency: number;
  /** A band design's edges, as fractions of the lower Nyquist. */
  band?: { pass: number; stop: number };
}

/** Rough stopband depth of each preset family, dB (README), for the mock's plots. */
export const PRESET_ATTEN_DB: Record<string, number> = {
  gaussian: 142,
  flattop: 210,
  chebyshev: 190,
  kaiser: 200,
  halfband: 145,
  lanczos: 90,
  nuttall: 110,
  hann: 120,
  leaky: 112,
  cascade: 100,
  interp: 60,
  block: 70,
};

export const upsamplerMethods = {
  /** The error budget an automatic design aims at, dB (`match_output` from chain A's output, like the daemon). */
  autoBudgetDb(cfg: LegacyUpsampler): number {
    const b = cfg.auto_taps;
    if (!b) return kaiserAttenuationDb(cfg.kaiser_beta);
    if (b !== "match_output") return b.db;
    const bits = Math.min(24, this.config.chain.output.bits);
    const dithered = this.config.chain.output.dither !== "none";
    return Math.min(6.02 * bits + 1.76 - (dithered ? 4.7712 : 0), dithered ? 141.47 : 146.24);
  },
  /**
   * Roughly what the engine builds for `cfg` from `sourceRate` at `ratio`:
   * enough for plausible plots, latency and load, not the real design.
   * `taps` is on the intermediate grid (the output rate for integer ratios),
   * `cutoff` a fraction of the lower of the two Nyquists, `tw` in Hz.
   */
  design(cfg: UpsamplerConfig, sourceRate: number, ratio: RateRatio = resolveRateRatio(cfg.target, sourceRate)): MockDesign {
    const out = outRate(sourceRate, ratio);
    const edge = Math.min(sourceRate, out) / 2;
    const block = ratio.down === 1 && ratio.up > 1
      ? upsamplerEngineBlock(this.config.quantum, sourceRate) * ratio.up
      : 0;
    const latencyFor = (taps: number, phase: FilterPhase) =>
      (phase === "linear" ? Math.floor((taps - 1) / 2 / ratio.down) : phase === "intermediate" ? Math.floor((0.375 * taps) / ratio.down) : 0) + block;
    if (cfg.design?.kind === "tunable_cascade" && !modelPreset(cfg.design)) return tunableMockDesign(cfg.design, sourceRate, block);
    const modelled = cfg.preset ?? modelPreset(cfg.design);
    if (modelled && modelled !== RECOMMENDED_PRESET) {
      const preset = modelled as FilterPreset;
      const p = presetEntry(preset);
      const t = ratio.down === 1 ? presetTapsPerInput(preset, sourceRate, ratio.up, out) : presetRationalTaps(preset, sourceRate, ratio);
      const taps = t * ratio.up * (p?.phase === "intermediate" && ratio.down !== 1 ? 4 : 1);
      const phase = p?.phase ?? "linear";
      const atten = PRESET_ATTEN_DB[p?.family ?? "gaussian"] ?? 140;
      const tw = Math.max(0.5, Math.min(0.24 * edge, (9 * 2 * edge) / Math.max(2, t)));
      return { ratio, taps, phase, cutoff: presetCutoffFraction(preset, sourceRate), atten, beta: 0, tw, latency: latencyFor(taps, phase) };
    }
    const lu = fromUpsamplerConfig(cfg);
    const scale = Math.max(ratio.up, ratio.down);
    const window = lu.window === "gaussian" ? 2 : 1;
    const mixed = lu.phase === "intermediate" && lu.phase_mix > 0 && lu.phase_mix < 1;
    if (lu.auto_taps || lu.cutoff_mode === "band") {
      const atten = lu.auto_taps ? this.autoBudgetDb(lu) : lu.band.attenuation_db;
      const pass = bandPassbandEnd(lu.band, bandRate(sourceRate, ratio));
      const delta = Math.max(0.005, lu.band.stopband_start - pass);
      const k = Math.ceil(((atten - 7.95) / (14.36 * delta)) * window);
      let taps = Math.min(4_194_304, 2 * k * scale + 1);
      if (mixed) taps = Math.round(taps * 1.45);
      const beta = atten > 50 ? 0.1102 * (atten - 8.7) : 0.5842 * Math.pow(atten - 21, 0.4) + 0.07886 * (atten - 21);
      const tw = Math.max(0.5, delta * edge);
      const cutoff = (pass + lu.band.stopband_start) / 2;
      const band = { pass, stop: pass + delta };
      return { ratio, taps, phase: lu.phase, cutoff, atten, beta, tw, latency: latencyFor(taps, lu.phase), band };
    }
    const base = lu.taps_unit === "input" ? lu.taps * ratio.up : ratio.down > 1 ? lu.taps * ratio.down : lu.taps;
    const taps = mixed ? Math.round(base * 1.45) : base;
    const cutoff = lu.cutoff_mode === "nyquist_stop" ? nyquistStopCutoff(base, ratio.up, lu.kaiser_beta) : Math.max(0.5, Math.min(1, lu.cutoff));
    const tw = Math.max(0.5, Math.min(0.24 * edge, ((lu.kaiser_beta + 2) / (Math.PI * Math.max(256, base / window))) * sourceRate * ratio.up * 2.5));
    // Stop at Nyquist reaches its full depth by the source Nyquist, as the
    // engine's design does: drawn as a band ending there, centred on the cutoff.
    const band = lu.cutoff_mode === "nyquist_stop" ? { pass: Math.max(0.5, 2 * cutoff - 1), stop: 1 } : undefined;
    return { ratio, taps, phase: lu.phase, cutoff, atten: kaiserAttenuationDb(lu.kaiser_beta), beta: lu.kaiser_beta, tw, latency: latencyFor(taps, lu.phase), band };
  },
  /** Smooth analytic stand-in for the measured magnitude (dB) of a design. */
  mockMagnitude(cfg: UpsamplerConfig, sourceRate: number): (f: number) => number {
    const src = Math.max(1, Math.round(sourceRate));
    const ratio = resolveRateRatio(cfg.target, src);
    if (ratio.up === ratio.down) return () => 0;
    if (cfg.design?.kind === "tunable_cascade" && !modelPreset(cfg.design)) return tunableMagnitude(cfg.design, src);
    const d = this.design(cfg, src, ratio);
    const edge = Math.min(src, outRate(src, ratio)) / 2;
    const fc = d.cutoff * edge;
    const atten = Math.min(230, Math.max(40, d.atten));
    const tw = d.tw;
    const stopFloor = Math.pow(10, -atten / 20);
    // A band design is symmetric about the band's middle, like a windowed
    // sinc: the stopband depth at the stop edge and the same tiny deviation
    // at the pass edge.
    let centre = fc;
    let scale = tw * 0.14;
    if (d.band) {
      const xStop = Math.log(Math.pow(10, atten / 20) - 1);
      centre = ((d.band.pass + d.band.stop) / 2) * edge;
      scale = Math.max(1e-3, ((d.band.stop - d.band.pass) * edge) / 2 / xStop);
    }
    return (f: number): number => {
      if (f <= 0) return 0;
      const trans = 1 / (1 + Math.exp((f - centre) / scale));
      const passRipple = 1 + 0.000002 * Math.sin(f / 320);
      const stopLobe = stopFloor * (0.45 + 0.55 * Math.abs(Math.sin((f - fc) / Math.max(0.2, tw * 0.4))));
      const lin = Math.max(1e-12, trans * passRipple + (1 - trans) * stopLobe);
      return 20 * Math.log10(lin);
    };
  },
  /** Threshold crossings of the analytic magnitude, by scan + bisection. */
  mockCrossings(mag: (f: number) => number, nyquistOut: number, atten: number): { level_db: number; freq_hz: number }[] {
    const levels = [-0.0001, -0.001, -0.01, -0.1, -0.5, -1, -3, -6, -20, -60, -100, -120, -150];
    const out: { level_db: number; freq_hz: number }[] = [];
    const steps = 200000;
    for (const level of levels) {
      if (level < -(atten - 3)) continue;
      let prev = 0;
      for (let i = 1; i <= steps; i++) {
        const f = (nyquistOut * i) / steps;
        if (mag(f) <= level) {
          let lo = prev;
          let hi = f;
          for (let k = 0; k < 60 && hi - lo > 1e-4; k++) {
            const mid = (lo + hi) / 2;
            if (mag(mid) > level) lo = mid;
            else hi = mid;
          }
          out.push({ level_db: level, freq_hz: (lo + hi) / 2 });
          break;
        }
        prev = f;
      }
    }
    return out;
  },
  buildUpsamplerResponse(cfg: UpsamplerConfig, sourceRate: number): UpsamplerResponse {
    const source_rate = Math.max(1, Math.round(sourceRate));
    const rate_ratio = resolveRateRatio(cfg.target, source_rate);
    const output_rate = outRate(source_rate, rate_ratio);
    const ratio = rate_ratio.down === 1 ? rate_ratio.up : 0;
    // The band edge is the lower Nyquist; the plot runs, like the daemon's,
    // to the Nyquist of the grid it measures on: source x up (the output's
    // for an integer ratio, the intermediate grid's for a fractional one).
    const nyquistIn = Math.min(source_rate, output_rate) / 2;
    const nyquistOut = (source_rate * rate_ratio.up) / 2;
    // The statistics scan to the higher of the two Nyquists (fine enough
    // steps; above it a fractional grid's response is stopband anyway).
    const statTop = Math.max(source_rate, output_rate) / 2;

    const rawFreqs: number[] = [0];
    const lo = Math.max(1, Math.min(20, nyquistOut / 2));
    for (let i = 0; i < 600; i++) {
      rawFreqs.push(lo * Math.pow(nyquistOut / lo, i / 599));
    }
    const zFrom = 0.8 * nyquistIn;
    const zTo = Math.min(1.25 * nyquistIn, nyquistOut);
    if (zTo > zFrom) {
      for (let i = 0; i <= 400; i++) {
        rawFreqs.push(zFrom + (zTo - zFrom) * (i / 400));
      }
    }
    rawFreqs.sort((a, b) => a - b);
    const freqs_hz: number[] = [];
    for (const f of rawFreqs) {
      if (f >= 0 && f <= nyquistOut + 1e-9 && (freqs_hz.length === 0 || Math.abs(f - freqs_hz[freqs_hz.length - 1]) > 1e-9)) {
        freqs_hz.push(f);
      }
    }

    const lu = fromUpsamplerConfig(cfg);
    if (rate_ratio.up === rate_ratio.down) {
      return {
        source_rate,
        device_landings: [],
        output_rate,
        ratio: 1,
        rate_ratio: { up: 1, down: 1 },
        taps: lu.taps,
        phase: lu.phase,
        filter_window: lu.window,
        effective_cutoff: 1,
        effective_kaiser_beta: lu.kaiser_beta,
        sample_leak_db: -400,
        freqs_hz,
        magnitude_db: freqs_hz.map(() => 0),
        impulse: [1],
        impulse_peak: 0,
        passband_ripple_db: 0,
        minus_0_1_db_hz: 0,
        minus_3_db_hz: 0,
        stopband_start_hz: 0,
        stopband_atten_db: 0,
        latency_samples: 0,
        crossings: [],
      };
    }

    const d = this.design(cfg, source_rate, rate_ratio);
    const cutoff = d.cutoff;
    const fc = cutoff * nyquistIn;
    const tw = d.tw;
    const magDbAt = this.mockMagnitude(cfg, source_rate);
    const perOut = output_rate / source_rate;

    const magnitude_db = freqs_hz.map(magDbAt);
    const STAT_N = 16384;
    let minPb = Infinity;
    let maxPb = -Infinity;
    let minus_0_1_db_hz = fc;
    let minus_3_db_hz = fc;
    let found01 = false;
    let found3 = false;
    let worstStopDb = -Infinity;
    const stopFrom = 1.2 * nyquistIn;
    const statFreq: number[] = [];
    const statDb: number[] = [];
    for (let i = 1; i <= STAT_N; i++) {
      const f = (statTop * i) / STAT_N;
      const db = magDbAt(f);
      statFreq.push(f);
      statDb.push(db);
      if (f <= 0.9 * nyquistIn) {
        if (db < minPb) minPb = db;
        if (db > maxPb) maxPb = db;
      }
      if (!found01 && db <= -0.1) {
        minus_0_1_db_hz = f;
        found01 = true;
      }
      if (!found3 && db <= -3.0) {
        minus_3_db_hz = f;
        found3 = true;
      }
      if (f >= stopFrom && db > worstStopDb) worstStopDb = db;
    }
    const stopband_atten_db = Math.max(0, -worstStopDb);
    const threshold = -stopband_atten_db;
    let stopband_start_hz = Math.min(statTop, fc + tw * 0.85);
    for (let i = statDb.length - 1; i >= 0; i--) {
      if (statFreq[i] >= nyquistIn && statDb[i] > threshold) {
        stopband_start_hz = statFreq[Math.min(statFreq.length - 1, i + 1)];
        break;
      }
    }

    const crossings = this.mockCrossings(magDbAt, statTop, stopband_atten_db);
    const crossingAt = (level: number) => crossings.find((c) => c.level_db === level)?.freq_hz;
    minus_0_1_db_hz = crossingAt(-0.1) ?? minus_0_1_db_hz;
    minus_3_db_hz = crossingAt(-3) ?? minus_3_db_hz;

    const impulseLen = 256;
    const impulse: number[] = [];
    const impulse_peak = d.phase === "linear" ? 128 : d.phase === "intermediate" ? 96 : 24;
    for (let i = 0; i < impulseLen; i++) {
      const n = i - impulse_peak;
      if (d.phase === "minimum" && n < -6) {
        impulse.push(0);
        continue;
      }
      const w = 0.5 - 0.5 * Math.cos((2 * Math.PI * i) / (impulseLen - 1));
      const arg = (Math.PI * cutoff * n) / Math.max(perOut, 1);
      const sinc = arg === 0 ? 1 : Math.sin(arg) / arg;
      const decay = d.phase !== "linear" && n > 0 ? Math.exp(-n / (d.phase === "minimum" ? 90 : 140)) : d.phase === "intermediate" && n < 0 ? Math.exp(n / 40) : 1;
      impulse.push(sinc * w * decay);
    }

    const isNamedPreset = cfg.preset !== null && cfg.preset !== RECOMMENDED_PRESET;
    const namedPreset = isNamedPreset ? (cfg.preset as FilterPreset) : null;
    return {
      source_rate,
      device_landings: [],
      output_rate,
      ratio,
      rate_ratio,
      taps: d.taps,
      phase: d.phase,
      // Presets report neutral placeholders here, like the daemon.
      filter_window: namedPreset ? "kaiser" : lu.window,
      effective_cutoff: namedPreset ? 1 : cutoff,
      effective_kaiser_beta: namedPreset ? 0 : d.beta,
      sample_leak_db: rate_ratio.up < rate_ratio.down ? 0 : namedPreset ? (presetEntry(namedPreset)?.cutoff === "nyquist" ? -300 : -40) : lu.preserve_samples ? -300 : -40,
      freqs_hz,
      magnitude_db,
      impulse,
      impulse_peak,
      passband_ripple_db: Number.isFinite(minPb) ? Math.max(0, maxPb - minPb) : 0,
      minus_0_1_db_hz,
      minus_3_db_hz,
      stopband_start_hz,
      stopband_atten_db,
      latency_samples: d.latency,
      crossings,
      preset: namedPreset,
      ...this.responseDesign(cfg, source_rate),
    };
  },
  /** The `design` a response measured and its `plan` (with the bounded-input peak). */
  responseDesign(cfg: UpsamplerConfig, rate: number): { design?: FilterDesign; plan?: DesignPlan } {
    const design = cfg.design ?? catalogueDesign(cfg.preset ?? RECOMMENDED_PRESET);
    if (!design) return {};
    const plan = mockCheckDesign(design, this.checkContext({ ...cfg, design, preset: null }, [rate])).plans[0]?.plan;
    if (!plan) return { design };
    const kernel = design.kind === "windowed_sinc" || design.kind === "lanczos" || design.kind === "optimal";
    return { design, plan: { ...plan, grid_taps_exact: true, ...(kernel ? { bounded_peak_db: design.phase.type === "linear" ? 2.1 : 2.6 } : {}) } };
  },
  /**
   * `status.upsampler_rates`: the CPU admission's rows, with Recommended at
   * the rates chain A's custom design does not build at (`cause: design`).
   */
  upsamplerRates(): RateAdmission[] {
    const rows = rateAdmissions(this.config, this.trippedRates);
    const u = this.config.chain.upsampler;
    if (!u.design || u.preset || !this.config.dsp_enabled || u.target === "off") return rows;
    const falls = mockDesignFallbacks(u.design, this.checkContext(u, this.config.rate.allowed_rates));
    return rows.map((row) => {
      const f = falls.find((x) => x.source_rate === row.source_rate);
      return f ? { ...row, fallback: { action: "recommended" as const, cause: "design" as const, load: 0.05, reason: f.reason } } : row;
    });
  },
  /** What `check_design` checks against: chain A's target and output, the given rates. */
  checkContext(u: UpsamplerConfig, rates: readonly number[]): MockCheckContext {
    const bits = Math.min(24, this.config.chain.output.bits);
    const dithered = this.config.chain.output.dither !== "none";
    return {
      rates,
      ratioAt: (rate) => resolveRateRatio(u.target, rate),
      maxKernelTaps: MOCK_LIMITS.max_kernel_taps,
      autoDb: Math.min(6.02 * bits + 1.76 - (dithered ? 4.7712 : 0), dithered ? 141.47 : 146.24),
      pipelines: rationalPipelines(!!this.config.ab),
      block: (rate) => chainMaxBlock(this.config.quantum, rate),
    };
  },
} satisfies ThisType<MockDaemon>;

export type UpsamplerSlice = typeof upsamplerMethods;

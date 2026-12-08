// Config validation, as the daemon does it. The methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { ALLOWED_SOURCE_RATES, bandRationalProblem, manualRationalProblem, minimumPhaseBlockReason, nyquistStopBlockReason } from "../../lib/upsamplerLimits";
import { fractionalRungs, MAX_OUTPUT_RATE, pastTermLimit, resolveRateRatio } from "../../lib/upsamplerRate";
import { MOCK_LIMITS, RATES_HIGH } from "./fixtures";
import { RECOMMENDED_PRESET, fromUpsamplerConfig } from "../../lib/upsamplerAdapter";
import { checkDesign as mockCheckDesign } from "../mockDesignCheck";
import { normalizeAbWithChainA, ratioStr } from "./model";
import { pitchCents } from "../../lib/effects";
import { presetEntry, presetRatioNeed, presetRationalCost, rationalPipelines } from "../../lib/filterPresets";
import { tiltConfigError, tiltPairProblem, tiltProblem } from "../../lib/tilt";
import { type Band, type ChainConfig, type EngineConfig, type FilterPreset, type UpsamplerConfig, DC_BLOCK_CUTOFF_MAX_HZ, DC_BLOCK_CUTOFF_MIN_HZ } from "../types";
import { activeLayers, knobIndex, networkStage, pathFromConfig, wiringProblem } from "../../lib/harmonicsDevices";
import { validateOutputStage } from "../../lib/outputStage";
import type { MockDaemon } from "./daemon";

export const validationMethods = {
  /** A crossfeed config as the engine keeps it: serde drops fields it does not know (an old client's `level`). */
  crossfeedAsStored(xf: NonNullable<ChainConfig["crossfeed"]>): NonNullable<ChainConfig["crossfeed"]> {
    const { level: _level, ...rest } = xf as NonNullable<ChainConfig["crossfeed"]> & { level?: unknown };
    return rest;
  },
  validateBands(this: MockDaemon, bands: readonly Band[]) {
    for (const b of bands) {
      if (!(b.freq_hz > 0 && b.freq_hz < 100000)) this.bad("band frequency out of range");
      if (!(b.q > 0 && b.q <= 100)) this.bad("band Q out of range");
    }
  },
  validateChain(this: MockDaemon, chain: ChainConfig, allowedRates: readonly number[] = this.config.rate.allowed_rates) {
    if (chain.dc_block) {
      if (
        !Number.isFinite(chain.dc_block.cutoff_hz) ||
        chain.dc_block.cutoff_hz < DC_BLOCK_CUTOFF_MIN_HZ ||
        chain.dc_block.cutoff_hz > DC_BLOCK_CUTOFF_MAX_HZ
      ) {
        this.bad(`dc_block.cutoff_hz must be between ${DC_BLOCK_CUTOFF_MIN_HZ} and ${DC_BLOCK_CUTOFF_MAX_HZ} Hz (got ${chain.dc_block.cutoff_hz})`);
      }
    }
    const xf = chain.crossfeed;
    if (xf && xf.mode === "bs2b_custom") {
      if (!(xf.cutoff_hz >= 300 && xf.cutoff_hz <= 2000)) this.bad(`crossfeed cutoff_hz must be within 300..=2000 Hz (got ${xf.cutoff_hz})`);
      if (!(xf.feed_db >= 1 && xf.feed_db <= 15)) this.bad(`crossfeed feed_db must be within 1..=15 dB (got ${xf.feed_db})`);
    }
    const h = chain.harmonics;
    if (h) {
      if (!Array.isArray(h.devices) || !Array.isArray(h.edges)) this.bad("Harmonics requires devices and edges");
      const path = pathFromConfig(h);
      if (!path) this.bad("Harmonics needs a single source-to-load path");
      const problem = wiringProblem(path.devices, knobIndex(path.devices, h.volume_position));
      if (problem) this.bad(problem);
      activeLayers(h).forEach((l, n) => {
        if (l.kind === "chebyshev") {
          if (!Array.isArray(l.levels_db) || l.levels_db.length !== 8) this.bad(`harmonics layers[${n}].levels_db must have 8 entries`);
          l.levels_db.forEach((v, i) => {
            if (v === null || v === undefined) return;
            if (!(v >= -120 && v <= -20)) this.bad(`harmonics layers[${n}].levels_db[${i}] (H${i + 2}) must be within -120..=-20 dB (got ${v})`);
          });
          if (l.signs && (l.signs.length !== 8 || l.signs.some((x) => x !== "+" && x !== "-"))) this.bad("harmonics signs must be 8 of `+` or `-`");
          if (!(l.drive_db >= -40 && l.drive_db <= 0)) this.bad(`harmonics layers[${n}].drive_db must be within -40..=0 dB (got ${l.drive_db})`);
          if (!(l.amount >= 0 && l.amount <= 1)) this.bad(`harmonics layers[${n}].amount must be within 0..=1 (got ${l.amount})`);
        } else if (l.kind === "flux") {
          if (!(l.corner_hz >= 1 && l.corner_hz <= 5000)) this.bad(`harmonics layers[${n}].corner_hz must be within 1..=5000 Hz`);
          if (!(l.max_boost_db >= 0 && l.max_boost_db <= 40)) this.bad(`harmonics layers[${n}].max_boost_db must be within 0..=40 dB`);
          if (!(l.target_h3_db >= -120 && l.target_h3_db <= -3)) this.bad(`harmonics layers[${n}].target_h3_db must be within -120..=-3 dBc`);
          if (!(l.calibration_hz >= 5 && l.calibration_hz <= 1000)) this.bad(`harmonics layers[${n}].calibration_hz must be within 5..=1000 Hz`);
          const level = l.calibration_level_db ?? 0;
          if (!(level >= -40 && level <= 30)) this.bad(`harmonics layers[${n}].calibration_level_db must be within -40..=30 dB (got ${level})`);
          const t = l.transformer;
          if (t) {
            if (!((t.gap ?? 0) >= 0 && (t.gap ?? 0) <= 100)) this.bad(`harmonics layers[${n}].transformer.gap must be within 0..=100`);
            if (!(Math.abs(t.dc_bias ?? 0) <= 0.9)) this.bad(`harmonics layers[${n}].transformer.dc_bias must be between -0.9 and 0.9`);
            if (!((t.hysteresis ?? 1) >= 0 && (t.hysteresis ?? 1) <= 4)) this.bad(`harmonics layers[${n}].transformer.hysteresis must be within 0..=4`);
          }
          if (l.follow_output && !(l.follow_output.power_ratio >= 1 && l.follow_output.power_ratio <= 20)) this.bad(`harmonics layers[${n}].follow_output.power_ratio must be between 1 and 20`);
          const headroom = l.follow_output?.headroom_db ?? 0;
          if (!(headroom >= 0 && headroom <= 30)) this.bad(`harmonics layers[${n}].follow_output.headroom_db must be between 0 and 30 dB (got ${headroom})`);
        } else if (l.kind === "hysteresis") {
          if (!(l.saturation >= 0 && l.saturation <= 1)) this.bad(`harmonics layers[${n}].saturation must be within 0..=1`);
          if (!(l.width >= 0 && l.width <= 1)) this.bad(`harmonics layers[${n}].width must be within 0..=1`);
          if (!(l.amount >= 0 && l.amount <= 1)) this.bad(`harmonics layers[${n}].amount must be within 0..=1`);
          if (!(l.target_h3_db >= -120 && l.target_h3_db <= -12)) this.bad(`harmonics layers[${n}].target_h3_db must be within -120..=-12 dBc`);
          if (!(l.calibration_hz >= 20 && l.calibration_hz <= 5000)) this.bad(`harmonics layers[${n}].calibration_hz must be within 20..=5000 Hz`);
        } else {
          this.bad(`harmonics layers[${n}]: unknown kind`);
        }
      });
      for (const device of path.devices) {
        if (device.kind !== "amplifier" || !device.approximation?.output_network) continue;
        const e = validateOutputStage(networkStage(device.approximation.output_network, device.approximation.circuit_fit?.source_ohm ?? device.output.impedance_ohm));
        if (e) this.bad(e);
      }
    }
    const pc = chain.pitch;
    if (pc) {
      const ways = [pc.cents !== 0, pc.semitones != null, pc.reference_hz != null || pc.target_hz != null].filter(Boolean).length;
      if (ways > 1) this.bad("pitch: set at most one of cents, semitones, or reference_hz/target_hz");
      if (!(Math.abs(pc.cents) <= 1200)) this.bad(`pitch cents must be within -1200..=1200 (got ${pc.cents})`);
      if (pc.semitones != null && !(Math.abs(pc.semitones) <= 12)) this.bad(`pitch semitones must be within -12..=12 (got ${pc.semitones})`);
      if (pc.reference_hz != null || pc.target_hz != null) {
        if (!(pc.reference_hz != null && pc.target_hz != null && pc.reference_hz > 0 && pc.target_hz > 0)) this.bad("pitch reference_hz and target_hz must both be > 0");
        const c = pitchCents(pc);
        if (!(Math.abs(c) <= 1200)) this.bad(`pitch shift from reference/target must be within -1200..=1200 cents (got ${c.toFixed(1)})`);
      }
    }
    const lim = chain.limiter;
    if (lim) {
      if (!(lim.ceiling_dbfs >= -6 && lim.ceiling_dbfs <= 0)) this.bad(`limiter ceiling_dbfs must be within -6..=0 (got ${lim.ceiling_dbfs})`);
      if (!(lim.lookahead_ms >= 5 && lim.lookahead_ms <= 20)) this.bad(`limiter lookahead_ms must be within 5..=20 (got ${lim.lookahead_ms})`);
      if (!(lim.release_ms >= 10 && lim.release_ms <= 2000)) this.bad(`limiter release_ms must be within 10..=2000 (got ${lim.release_ms})`);
    }
    for (const key of ["tilt", "tilt_high"] as const) {
      const tilt = chain.eq?.[key];
      if (!tilt) continue;
      // Config validation checks every stored tilt, on or off (`validate_eq_tilt`).
      const err = tiltConfigError(tilt);
      if (err) this.bad(`chain.eq.${err.replace(/^tilt/, key)}`);
      // The design at the stream rate only matters for one that runs.
      const why = tilt.enabled ? tiltProblem(tilt, this.graphRate()) : null;
      if (why) this.bad(`${key}: ${why}`);
    }
    if (chain.eq?.tilt && chain.eq.tilt_high) {
      const pair = tiltPairProblem(chain.eq.tilt, chain.eq.tilt_high);
      if (pair) this.bad(`chain.eq: ${pair}`);
    }
    if (chain.eq) {
      this.validateBands(chain.eq.bands);
      if (chain.eq.left) this.validateBands(chain.eq.left.bands);
      if (chain.eq.right) this.validateBands(chain.eq.right.bands);
    }
    this.validateUpsampler(chain.upsampler, allowedRates);
  },
  /**
   * The daemon's `validate_upsampler`, in the parts the app can reach:
   * target ranges, presets and their ratio rules, automatic and band
   * designs, the phase and window rules, and the rational grid limit.
   */
  validateUpsampler(this: MockDaemon, u: UpsamplerConfig, allowedRates: readonly number[]) {
    const f = "chain.upsampler";
    const t = u.target;
    if (this.legacyRatio && t !== "off" && ("rate" in t || "max_rate_any" in t)) {
      this.bad(`unknown variant \`${"rate" in t ? "rate" : "max_rate_any"}\`, expected one of \`ratio\`, \`max_rate\`, \`off\``);
    }
    if (t !== "off") {
      if ("ratio" in t && !(t.ratio >= 1 && t.ratio <= 64)) this.bad(`${f}.target ratio must be between 1 and 64 (got ${t.ratio})`);
      if ("rate" in t && !([...ALLOWED_SOURCE_RATES, ...RATES_HIGH] as number[]).includes(t.rate)) {
        this.bad(`${f}.target rate must be one of [${ALLOWED_SOURCE_RATES.join(", ")}] or [${RATES_HIGH.join(", ")}] Hz (got ${t.rate})`);
      }
      const max = "max_rate" in t ? t.max_rate : "max_rate_any" in t ? t.max_rate_any : null;
      if (max !== null && !(max >= 8000 && max <= MAX_OUTPUT_RATE)) this.bad(`${f}.target max rate must be between 8000 and ${MAX_OUTPUT_RATE} Hz (got ${max})`);
      if (max !== null && max < 44100) this.bad(`${f}.target max rate ${max} Hz is below the lowest source rate`);
    }
    // Integer ratios at every engine rate; rational ones at the allowed rates.
    const rational = ALLOWED_SOURCE_RATES.map((rate) => ({ rate, r: resolveRateRatio(t, rate) })).filter(({ r }) => r.up !== r.down);
    const checked = rational.filter(({ rate, r }) => r.down === 1 || allowedRates.includes(rate));
    for (const { rate, r } of checked) {
      if (r.down !== 1 && pastTermLimit(r, rate)) this.bad(`${f}.target: at ${rate} Hz the ratio ${r.up}/${r.down} has no supported playback geometry`);
    }
    const hint = (rate: number) => `(or remove ${rate} Hz from rate.allowed_rates)`;
    const MAX_GRID = 1_048_576;
    const pipelines = rationalPipelines(!!this.config.ab);
    if (u.preset !== null && u.design !== null) {
      this.bad(`${f}: preset and design cannot both be set`);
    }
    if (u.preset === RECOMMENDED_PRESET) {
      return;
    }
    if (u.design) {
      const { errors } = mockCheckDesign(u.design, this.checkContext(u, allowedRates));
      if (errors.length > 0) this.bad(`${f}.${errors[0].path}: ${errors[0].message}`);
      // The legacy model below only knows the standard path's windowed sinc.
      const d = u.design;
      if (d.kind !== "windowed_sinc" || d.numerics.path !== "standard") return;
    }
    if (u.preset) {
      const preset = u.preset as FilterPreset;
      if (!presetEntry(preset)) this.bad(`${f}.preset: unknown filter preset ${u.preset}`);
      for (const { rate, r } of checked) {
        const need = presetRatioNeed(preset, r, MOCK_LIMITS.max_kernel_taps);
        if (need) this.bad(`${f}.preset: at ${rate} Hz, filter preset ${u.preset} does not run at ${ratioStr(r)}: it needs ${need}`);
        if (r.down === 1) continue;
        const { gridTaps, macs } = presetRationalCost(preset, rate, r, pipelines);
        const staged = fractionalRungs(rate, r).some(({ rung }) => (gridTaps / r.up) * rung <= MOCK_LIMITS.max_kernel_taps);
        if (!staged && (pastTermLimit(r) || gridTaps > MAX_GRID || macs > 800e6)) {
          this.bad(`${f}.preset: at ${rate} Hz, ${u.preset} needs ${gridTaps} taps on the ${r.up}x grid: use a shorter preset or a lower output rate ${hint(rate)}`);
        }
      }
      return;
    }
    const lu = fromUpsamplerConfig(u);
    if (!(lu.phase_mix >= 0 && lu.phase_mix <= 1)) this.bad(`${f}.phase_mix must be between 0 and 1 (got ${lu.phase_mix})`);
    const bandEdges = () => {
      const b = lu.band;
      if (!(b.passband_end >= 0.5 && b.passband_end <= 1)) this.bad(`${f}.band: passband end must be between 0.5 and 1 (got ${b.passband_end})`);
      if (b.passband_end_hz != null && !(b.passband_end_hz > 0)) this.bad(`${f}.band: passband end in Hz must be above 0 (got ${b.passband_end_hz})`);
      if (!(b.stopband_start > b.passband_end && b.stopband_start <= 1.5)) this.bad(`${f}.band: stopband start must be above the passband end and at most 1.5 (got ${b.stopband_start})`);
    };
    if (lu.auto_taps) {
      const a = this.autoBudgetDb(lu);
      if (!(a >= 55 && a <= 200)) this.bad(`${f}.auto_taps: error budget must be between 55 and 200 dB (got ${a})`);
      if (lu.window === "tukey" || lu.preserve_samples) this.bad(`${f}.auto_taps: automatic taps needs Kaiser or Gaussian without preserve_samples`);
      bandEdges();
      return;
    }
    if (lu.cutoff_mode === "band") {
      bandEdges();
      const a = lu.band.attenuation_db;
      if (!(a >= 55 && a <= 225)) this.bad(`${f}.band: attenuation must be between 55 and 225 dB (got ${a})`);
      if (lu.phase !== "linear" && a > 190.2) this.bad(`${f}: ${lu.phase} phase supports a band attenuation up to 190.2 dB (got ${a})`);
      // Like the daemon's `check_rational_at` for band designs (config.rs).
      const bp = bandRationalProblem(lu, allowedRates, pipelines);
      if (bp) {
        const { rate, ratio: r, gridTaps } = bp;
        const fix = `widen the band's transition or lower its attenuation, or use a preset ${hint(rate)}`;
        if (gridTaps > MAX_GRID) this.bad(`${f}: at ${rate} Hz (${ratioStr(r)}) the design needs ${gridTaps} taps on the ${r.up}x grid, more than ${MAX_GRID}: ${fix}`);
        const out = (rate * r.up) / r.down;
        const one = out * Math.ceil(gridTaps / r.up);
        this.bad(
          `${f}: at ${rate} Hz, the ${ratioStr(r)} kernel (${Math.ceil(gridTaps / r.up)} taps per output frame at ${out} Hz) needs ${Math.round(one / 1e6)} M multiply-adds per second per channel, ${Math.round((one * pipelines) / 1e6)} M with the ${pipelines} pipelines that can run at once (a swap or crossfade runs two, A/B doubles it), more than the 800 M budget: ${fix}`,
        );
      }
    } else {
      const maxTaps = MOCK_LIMITS.max_kernel_taps;
      if (!(lu.taps >= 1 && lu.taps <= maxTaps)) this.bad(`${f}.taps must be between 1 and ${maxTaps} (got ${lu.taps})`);
      if (!Number.isFinite(lu.kaiser_beta) || lu.kaiser_beta < 0 || lu.kaiser_beta > 40) this.bad(`${f}.kaiser_beta must be between 0 and 40 (got ${lu.kaiser_beta})`);
      if (!(lu.cutoff > 0 && lu.cutoff <= 1)) this.bad(`${f}.cutoff must be in (0, 1] (got ${lu.cutoff})`);
      if (lu.phase === "minimum") {
        const why = minimumPhaseBlockReason(lu.kaiser_beta);
        if (why) this.bad(why);
      }
      if (lu.phase === "intermediate" && (lu.kaiser_beta < 2 || lu.kaiser_beta > 20)) this.bad(`${f}: intermediate phase needs a Kaiser beta between 2 and 20 (got ${lu.kaiser_beta})`);
      if (lu.cutoff_mode === "nyquist_stop") {
        const why = nyquistStopBlockReason(lu, allowedRates);
        if (why) this.bad(why);
      }
    }
    if (lu.window === "tukey") {
      if (lu.phase !== "linear" || lu.cutoff_mode !== "fraction") this.bad(`${f}: the Tukey window needs linear phase with cutoff_mode fraction (its stopband has no calibrated formula)`);
      if (!(lu.taper > 0 && lu.taper <= 1)) this.bad(`${f}.taper must be in (0, 1] (got ${lu.taper})`);
    }
    if (lu.preserve_samples) {
      if (lu.phase !== "linear" || lu.cutoff_mode !== "fraction" || lu.cutoff !== 1) {
        this.bad(`${f}.preserve_samples needs linear phase with cutoff_mode fraction and cutoff 1.0 (a filter that passes the input samples through is -6 dB at the source Nyquist)`);
      }
      const dec = checked.find(({ r }) => r.up < r.down);
      if (dec) this.bad(`${f}.preserve_samples needs an output rate at or above the input rate (at ${dec.rate} Hz the target resamples by ${ratioStr(dec.r)})`);
    }
    // Rational ratios: the manual design lives on the intermediate grid.
    const problem = manualRationalProblem(lu, allowedRates, pipelines);
    if (problem) {
      const { rate, ratio: r, gridTaps, maxPerInput: n } = problem;
      const fix = n === 0 ? `use a preset ${hint(rate)}` : `use taps_unit "input" with at most ${n} taps per input sample, or a preset ${hint(rate)}`;
      if (gridTaps > MAX_GRID) this.bad(`${f}: at ${rate} Hz (${ratioStr(r)}) the design needs ${gridTaps} taps on the ${r.up}x grid, more than ${MAX_GRID}: ${fix}`);
      // Like the daemon's `check_rational_budget`: within the size, over the cost.
      const out = (rate * r.up) / r.down;
      const one = out * Math.ceil(gridTaps / r.up);
      this.bad(
        `${f}: at ${rate} Hz, the ${ratioStr(r)} kernel (${Math.ceil(gridTaps / r.up)} taps per output frame at ${out} Hz) needs ${Math.round(one / 1e6)} M multiply-adds per second per channel, ${Math.round((one * pipelines) / 1e6)} M with the ${pipelines} pipelines that can run at once (a swap or crossfade runs two, A/B doubles it), more than the 800 M budget: ${fix}`,
      );
    }
  },
  /** `VolumeConfig` validation (control-plane.md, "Volume, balance, and mute"). */
  validateVolume(this: MockDaemon, v: EngineConfig["volume"]) {
    const inRange = (x: number | null, lo: number, hi: number) => x === null || (Number.isFinite(x) && x >= lo && x <= hi);
    if (!inRange(v.max_volume_db, -120, 0)) this.bad(`volume.max_volume_db must be within -120..=0 dB (got ${v.max_volume_db})`);
    if (!inRange(v.guard.stream_max_db, -120, 0)) this.bad(`volume.guard.stream_max_db must be within -120..=0 dB (got ${v.guard.stream_max_db})`);
    if (!inRange(v.guard.max_rise_db_per_s, 0, 1000)) this.bad(`volume.guard.max_rise_db_per_s must be within 0..=1000 (got ${v.guard.max_rise_db_per_s})`);
  },
  /** Chain B is re-materialised from `b` after every edit, like the daemon. */
  normalizeB() {
    const ab = this.config.ab;
    if (!ab) return;
    try {
      this.config.ab = normalizeAbWithChainA(ab, this.config.chain).ab;
    } catch {
      this.config.ab = null;
      this.abSide = "a";
    }
  },
} satisfies ThisType<MockDaemon>;

export type ValidationSlice = typeof validationMethods;

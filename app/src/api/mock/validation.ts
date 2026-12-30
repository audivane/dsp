// Config validation, as the daemon does it. The methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { liveRouteIssue } from "../../lib/ab/liveStages";
import { bitrateError } from "../../lib/liveCodec";
import { customConfigProblem } from "./customCircuit";
import { ALLOWED_SOURCE_RATES, RATIONAL_MAX_GRID_TAPS, RATIONAL_MAX_MACS, bandRationalProblem, manualRationalProblem, minimumPhaseBlockReason, nyquistStopBlockReason } from "../../lib/upsampling/upsamplerLimits";
import { fractionalRungs, MAX_OUTPUT_RATE, pastTermLimit, resolveRateRatio } from "../../lib/upsampling/upsamplerRate";
import { MOCK_LIMITS, RATES_HIGH } from "./fixtures";
import { RECOMMENDED_PRESET, fromUpsamplerConfig } from "./upsamplerAdapter";
import { checkDesign as mockCheckDesign } from "./mockDesignCheck";
import { chainB, normalizeAbWithChainA, ratioStr } from "./model";
import { defaultCrossfeed, HARMONIC_DRIVE, HYSTERESIS_H3, pitchCents } from "../../lib/effects";
import { presetEntry, presetRatioNeed, presetRationalCost, rationalPipelines } from "../../lib/upsampling/filterPresets";
import { tiltConfigError, tiltPairProblem, tiltProblem } from "../../lib/eq/tilt";
import { type AbConfig, type ChainConfig, type EngineConfig, type FilterPreset, type OutputChannels, type UpsamplerConfig } from "../types";
import { knobIndex, networkStage, pathFromConfig, wiringProblem } from "../../lib/harmonics/harmonicsDevices";
import { MAX_DEVICE_CHANNELS } from "../../lib/device/outputChannels";
import { TONE_MAX_DB } from "../../lib/eq/tone";
import { convList } from "../../lib/chain";
import { validateOutputStage } from "../../lib/harmonics/outputStage";
import type { MockDaemon } from "./daemon";

function inRange(value: number, min: number, max: number): boolean {
  return Number.isFinite(value) && value >= min && value <= max;
}

export const validationMethods = {
  /** Serde fills missing crossfeed fields and drops the old client's `level`. */
  crossfeedAsStored(xf: NonNullable<ChainConfig["crossfeed"]>): NonNullable<ChainConfig["crossfeed"]> {
    const { level: _level, ...rest } = xf as NonNullable<ChainConfig["crossfeed"]> & { level?: unknown };
    return { ...defaultCrossfeed(), ...rest };
  },
  validateLiveStages(this: MockDaemon, config: EngineConfig) {
    const issue = liveRouteIssue(config, "mock");
    if (issue) this.bad(issue);
    for (const chain of [config.chain, config.ab && chainB(config.ab, config.chain)]) {
      if (!chain) continue;
      const speaker = chain.speaker;
      if (speaker?.enabled && speaker.compensated && ((config.calibration && config.calibration.enabled !== false) || chain.convolution.some((c) => c.calibration && c.enabled))) {
        this.bad("Turn off room calibration. This export already includes neutral Roomcal.");
      }
    }
  },
  validateRate(this: MockDaemon, rate: EngineConfig["rate"]) {
    if (!rate.allowed_rates.length) this.bad("rate.allowed_rates must not be empty");
    for (const hz of rate.allowed_rates) {
      if (!(ALLOWED_SOURCE_RATES as readonly number[]).includes(hz)) this.bad(`rate.allowed_rates: ${hz} Hz is not supported (allowed: ${ALLOWED_SOURCE_RATES.join(", ")})`);
    }
  },
  validateOutputChannels(this: MockDaemon, pair: OutputChannels, field: string) {
    if (!Array.isArray(pair) || pair.length !== 2 || pair[0] === pair[1]) {
      this.bad(`${field}: left and right need two different channels`);
    }
    if (pair.some((c) => !Number.isInteger(c) || c < 0 || c >= MAX_DEVICE_CHANNELS)) {
      this.bad(`${field}: channels go from 0 to ${MAX_DEVICE_CHANNELS - 1}`);
    }
  },
  validateConvolutionSafety(this: MockDaemon, safety: NonNullable<EngineConfig["convolution_safety"]>) {
    for (const [key, min, max] of [["max_boost_db", 0, 24], ["binaural_max_boost_db", 0, 30], ["subsonic_hz", 5, 60]] as const) {
      if (!inRange(safety[key], min, max)) this.bad(`convolution_safety.${key} must be in ${min}..=${max}`);
    }
  },
  validateRouting(this: MockDaemon, routing: EngineConfig["routing"]) {
    if (routing.mode === "apps") {
      routing.rules.forEach((rule, i) => {
        if (rule.app.trim() === "") this.bad(`routing.rules[${i}].app must not be empty`);
      });
    }
  },
  validateVarispeed(this: MockDaemon, v: EngineConfig["varispeed"]) {
    if (!inRange(v.speed, 0.5, 2)) this.bad(`varispeed.speed must be between 0.5 and 2 (got ${v.speed})`);
    if (!inRange(v.ramp_ms, 0, 10000)) this.bad(`varispeed.ramp_ms must be between 0 and 10000 ms (got ${v.ramp_ms})`);
  },
  validateConvolution(this: MockDaemon, list: ChainConfig["convolution"]) {
    list.forEach((item, i) => {
      const at = `chain.convolution[${i}]`;
      if (!Number.isFinite(item.gain_db)) this.bad(`${at}.gain_db must be finite`);
      if (!item.matrix) {
        if (item.enabled && !item.ir_path) this.bad(`${at}.ir_path must not be empty`);
        return;
      }
      if (item.ir_path) this.bad(`${at} has both ir_path and matrix; give one`);
      if (!item.matrix.length) this.bad(`${at}.matrix must have at least one entry`);
      const routes = new Set<string>();
      item.matrix.forEach((entry, j) => {
        const field = `${at}.matrix[${j}]`;
        const route = `${entry.in} -> ${entry.out}`;
        if (![entry.in, entry.out].every((c) => c === 0 || c === 1)) this.bad(`${field}: in/out must be below 2 (the chain's channels)`);
        if (routes.has(route)) this.bad(`${field}: in ${route} is given twice`);
        routes.add(route);
        if (!Number.isFinite(entry.gain_db)) this.bad(`${field}.gain_db must be finite`);
        if (item.enabled && !entry.ir_path) this.bad(`${field}.ir_path must not be empty`);
      });
    });
  },
  validateChain(this: MockDaemon, chain: ChainConfig, allowedRates: readonly number[] = this.config.rate.allowed_rates) {
    const codec = chain.codec;
    if (codec != null) {
      if (typeof codec.enabled !== "boolean" || Object.keys(codec).some((k) => k !== "enabled" && k !== "kbps" && k !== "kind")) this.bad("Invalid codec settings.");
      const issue = bitrateError(codec.kind === undefined ? "opus" : codec.kind, codec.kbps);
      if (issue) this.bad(issue);
    }
    const speaker = chain.speaker;
    if (speaker && (typeof speaker.enabled !== "boolean" || typeof speaker.path !== "string" || !/\.json$/i.test(speaker.path)
        || !inRange(speaker.drive_db, -36, 0) || !inRange(speaker.trim_db, -60, 0))) this.bad("Invalid fitted speaker settings.");
    if (chain.speaker?.enabled && chain.crossfeed?.enabled && chain.crossfeed.mode === "binaural") this.bad("Turn off binaural crossfeed.");
    const xf = chain.crossfeed;
    if (xf) {
      for (const [key, min, max] of [
        ["cutoff_hz", 300, 2000], ["feed_db", 1, 15],
        ["width", 0, 2], ["width_corner_hz", 200, 2000], ["mono_bass_hz", 40, 300],
        ["speaker_azimuth_deg", 5, 90], ["speaker_elevation_deg", -30, 30],
        ["binaural_left_trim_db", -12, 12], ["binaural_right_trim_db", -12, 12],
      ] as const) {
        if (!inRange(xf[key], min, max)) this.bad(`crossfeed.${key} must be between ${min} and ${max} (got ${xf[key]})`);
      }
      if (xf.mode === "binaural" && !xf.binaural_path) this.bad("crossfeed.binaural_path must name a SOFA or HeSuVi/Impulcifer WAV file for the binaural mode");
    }
    const h = chain.harmonics;
    if (h) {
      if (!Array.isArray(h.devices) || !Array.isArray(h.edges)) this.bad("Harmonics requires devices and edges");
      const path = pathFromConfig(h);
      if (!path) this.bad("Harmonics needs a single source-to-load path");
      const problem = wiringProblem(path.devices, knobIndex(path.devices, h.volume_position));
      if (problem) this.bad(problem);
      const custom = customConfigProblem(h);
      if (custom) this.bad(custom);
      const layers = path.devices.flatMap((device) => device.kind === "amplifier" ? device.approximation?.layers ?? [] : []);
      layers.forEach((l, n) => {
        if (l.kind === "chebyshev") {
          if (!Array.isArray(l.levels_db) || l.levels_db.length !== 8) this.bad(`harmonics layers[${n}].levels_db must have 8 entries`);
          l.levels_db.forEach((v, i) => {
            if (v === null || v === undefined) return;
            if (!(v >= -120 && v <= -20)) this.bad(`harmonics layers[${n}].levels_db[${i}] (H${i + 2}) must be within -120..=-20 dB (got ${v})`);
          });
          if (l.signs && (l.signs.length !== 8 || l.signs.some((x) => x !== "+" && x !== "-"))) this.bad("harmonics signs must be 8 of `+` or `-`");
          if (!inRange(l.drive_db, HARMONIC_DRIVE.min, HARMONIC_DRIVE.max)) this.bad(`harmonics layers[${n}].drive_db must be within ${HARMONIC_DRIVE.min}..=${HARMONIC_DRIVE.max} dB (got ${l.drive_db})`);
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
          if (!inRange(l.target_h3_db, HYSTERESIS_H3.min, HYSTERESIS_H3.max)) this.bad(`harmonics layers[${n}].target_h3_db must be within ${HYSTERESIS_H3.min}..=${HYSTERESIS_H3.max} dBc`);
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
      if (!inRange(pc.cents, -1200, 1200)) this.bad(`pitch cents must be within -1200..=1200 (got ${pc.cents})`);
      if (pc.semitones != null && !inRange(pc.semitones, -12, 12)) this.bad(`pitch semitones must be within -12..=12 (got ${pc.semitones})`);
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
    const eq = chain.eq;
    if (eq) {
      for (const [field, ch] of [["eq", eq], ["eq.left", eq.left], ["eq.right", eq.right]] as const) {
        if (!ch) continue;
        if (!inRange(ch.preamp_db, -120, 60)) this.bad(`${field}.preamp_db must be between -120 and 60 dB (got ${ch.preamp_db})`);
        if (ch.bands.length > 4096) this.bad(`${field}.bands: ${ch.bands.length} bands is more than the 4096 supported`);
        ch.bands.forEach((band, i) => {
          const at = `${field}.bands[${i}]`;
          if (!(band.freq_hz > 0 && band.freq_hz < 1_536_000)) this.bad(`${at}.freq_hz must be between 0 and 1536000 Hz (got ${band.freq_hz})`);
          if (!(Number.isFinite(band.q) && band.q > 0)) this.bad(`${at}.q must be greater than 0 (got ${band.q})`);
          if (!inRange(band.gain_db, -120, 120)) this.bad(`${at}.gain_db must be between -120 and 120 dB (got ${band.gain_db})`);
        });
      }
      if (eq.tilt_high) {
        if (!eq.tilt) this.bad('eq.tilt_high needs tilt (the bass section); a treble tilt alone is tilt with pivot "start"');
        const pair = tiltPairProblem(eq.tilt, eq.tilt_high);
        if (pair) this.bad(`chain.eq: ${pair}`);
      }
      if (eq.tone) {
        for (const key of ["bass_db", "treble_db"] as const) {
          if (!inRange(eq.tone[key], -TONE_MAX_DB, TONE_MAX_DB)) this.bad(`eq.tone.${key} must be within ±${TONE_MAX_DB} dB`);
        }
      }
    }
    this.validateConvolution(convList(chain));
    if (!Number.isInteger(chain.output.bits) || !inRange(chain.output.bits, 16, 32)) {
      this.bad(`output.bits must be between 16 and 32 (got ${chain.output.bits})`);
    }
    this.validateUpsampler(chain.upsampler, allowedRates);
  },
  validateAb(this: MockDaemon, ab: AbConfig, chain: ChainConfig, allowedRates?: readonly number[]) {
    this.validateChain(chainB(ab, chain), allowedRates);
    const { level, headroom } = ab;
    if ((level.mode === "manual" || level.mode === "measured") && !inRange(level.offset_db, -60, 60)) {
      this.bad(`ab.level offset_db must be between -60 and 60 dB (got ${level.offset_db})`);
    }
    if (level.mode === "measured" && !(Number.isFinite(level.seconds) && level.seconds >= 0)) {
      this.bad(`ab.level seconds must be finite and >= 0 (got ${level.seconds})`);
    }
    if (headroom.mode === "fixed" && !inRange(headroom.db, 0, 12)) {
      this.bad(`ab.headroom db must be between 0 and 12 dB (got ${headroom.db})`);
    }
  },
  /**
   * The daemon's `validate_upsampler`, in the parts the app can reach:
   * target ranges, presets and their ratio rules, automatic and band
   * designs, the phase and window rules, and the rational grid limit.
   */
  validateUpsampler(this: MockDaemon, u: UpsamplerConfig, allowedRates: readonly number[]) {
    const f = "chain.upsampler";
    const t = u.target;
    if (t !== "off") {
      if ("ratio" in t && !(Number.isInteger(t.ratio) && inRange(t.ratio, 1, 64))) this.bad(`${f}.target ratio must be between 1 and 64 (got ${t.ratio})`);
      if ("rate" in t && !([...ALLOWED_SOURCE_RATES, ...RATES_HIGH] as number[]).includes(t.rate)) {
        this.bad(`${f}.target rate must be one of [${ALLOWED_SOURCE_RATES.join(", ")}] or [${RATES_HIGH.join(", ")}] Hz (got ${t.rate})`);
      }
      const max = "max_rate" in t ? t.max_rate : "max_rate_any" in t ? t.max_rate_any : null;
      if (max !== null && !(Number.isInteger(max) && inRange(max, 8000, MAX_OUTPUT_RATE))) this.bad(`${f}.target max rate must be between 8000 and ${MAX_OUTPUT_RATE} Hz (got ${max})`);
      if (max !== null && max < 44100) this.bad(`${f}.target max rate ${max} Hz is below the lowest source rate`);
    }
    // Integer ratios at every engine rate; rational ones at the allowed rates.
    const rational = ALLOWED_SOURCE_RATES.map((rate) => ({ rate, r: resolveRateRatio(t, rate) })).filter(({ r }) => r.up !== r.down);
    const checked = rational.filter(({ rate, r }) => r.down === 1 || allowedRates.includes(rate));
    for (const { rate, r } of checked) {
      if (r.down !== 1 && pastTermLimit(r, rate)) this.bad(`${f}.target: at ${rate} Hz the ratio ${r.up}/${r.down} has no supported playback geometry`);
    }
    const hint = (rate: number) => `(or remove ${rate} Hz from rate.allowed_rates)`;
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
        if (!staged && (pastTermLimit(r) || gridTaps > RATIONAL_MAX_GRID_TAPS || macs > RATIONAL_MAX_MACS)) {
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
        if (gridTaps > RATIONAL_MAX_GRID_TAPS) this.bad(`${f}: at ${rate} Hz (${ratioStr(r)}) the design needs ${gridTaps} taps on the ${r.up}x grid, more than ${RATIONAL_MAX_GRID_TAPS}: ${fix}`);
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
      if (gridTaps > RATIONAL_MAX_GRID_TAPS) this.bad(`${f}: at ${rate} Hz (${ratioStr(r)}) the design needs ${gridTaps} taps on the ${r.up}x grid, more than ${RATIONAL_MAX_GRID_TAPS}: ${fix}`);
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
    if (v.max_volume_db != null && !inRange(v.max_volume_db, -120, 0)) this.bad(`volume.max_volume_db must be within -120..=0 dB (got ${v.max_volume_db})`);
    if (v.guard.stream_max_db != null && !inRange(v.guard.stream_max_db, -120, 0)) this.bad(`volume.guard.stream_max_db must be within -120..=0 dB (got ${v.guard.stream_max_db})`);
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

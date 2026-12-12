// Rate policy: the effective, direct and playable rates, the bypass resampler's
// landings and the graph rate.

import { MAX_RATIONAL_TERM, RATES_44, RATES_48 } from "./fixtures";
import { ONE, capsFor, devicePlaysAt, planOpen, ratioCandidates } from "./model";
import { rateRatioOf } from "../../lib/upsampling/upsamplerRate";
import type { MockDaemon } from "./daemon";
import type { RateRatio, SampleFormat } from "../types";

export const ratesMethods = {
  /**
   * Like the engine's io-pw `rate_caps`: the configured rates the device can
   * play without the engine bypass resampler (natively, or upsampled with
   * DSP on, with some format), widened to every such engine rate when none
   * is, and the default rate moved to the nearest of them (same family
   * first, then 48k): the DSP sink's native base (`native`). With DSP off,
   * the configured rates the engine converts are added on top, never in
   * its place.
   */
  effectivePolicy(): { allowed: number[]; defaultRate: number; native: number[] } {
    const policy = this.config.rate;
    const caps = capsFor(this.config.device);
    if (!caps) return { allowed: policy.allowed_rates, defaultRate: policy.default_rate, native: policy.allowed_rates };
    const chain = this.chainOn();
    const playable = (r: number) => planOpen(caps, r, this.config.dsp_enabled ? ratioCandidates(chain, r, caps, this.config.formats) : [ONE], this.config.formats) !== null;
    let native = policy.allowed_rates.filter(playable);
    if (native.length === 0) native = [...RATES_44, ...RATES_48].filter(playable);
    native = [...native].sort((a, b) => a - b);
    const fam = (r: number) => (r % 11025 === 0 ? 44100 : 48000);
    const defaultRate = native.includes(policy.default_rate)
      ? policy.default_rate
      : ([...native].sort(
          (a, b) =>
            Number(fam(a) !== fam(policy.default_rate)) - Number(fam(b) !== fam(policy.default_rate)) ||
            Math.abs(a - policy.default_rate) - Math.abs(b - policy.default_rate) ||
            Number(a !== 48000) - Number(b !== 48000),
        )[0] ?? policy.default_rate);
    const converted = this.config.dsp_enabled ? [] : policy.allowed_rates.filter((r) => !native.includes(r) && this.bypassLanding(r) !== null);
    const allowed = [...native, ...converted].sort((a, b) => a - b);
    return { allowed, defaultRate, native };
  },
  /**
   * Like io-pw `rate_caps::playable_rates`: every engine rate the device
   * plays with the current settings, allowed or not (the DSP sink's rule
   * and the engine bypass resampler's). Empty without a probe.
   */
  playableRates(): number[] {
    const caps = capsFor(this.config.device);
    if (!caps) return [];
    const formats = this.openFormats();
    const chain = this.chainOn();
    const engineRates = [...RATES_44, ...RATES_48].sort((a, b) => a - b);
    const dsp = (r: number) => planOpen(caps, r, this.config.dsp_enabled ? ratioCandidates(chain, r, caps, formats) : [ONE], formats) !== null;
    return engineRates.filter((r) => dsp(r) || this.bypassLanding(r) !== null);
  },
  /** The formats the open plan tries (empty: the driver's preference). */
  openFormats(): SampleFormat[] {
    return this.config.formats.length ? this.config.formats : (["s32", "s24", "s24_3", "s16"] as SampleFormat[]);
  },
  /**
   * Like io-pw `DesiredDspConfig::bypass_landing`: the native rate the engine
   * bypass resampler converts `rate` to for Direct and DSP off (the allowed
   * rate the device plays at or above it, else the closest; any native
   * engine rate when no allowed one is native). Null when the device plays
   * `rate` natively, with `bypass_resampler: "pipewire"`, or without a
   * probe. The mock builds every pair within the rational term limit.
   */
  bypassLanding(rate: number): number | null {
    if ((this.config.rate.bypass_resampler ?? "engine") !== "engine") return null;
    const caps = capsFor(this.config.device);
    if (!caps) return null;
    const formats = this.openFormats();
    const native = (r: number) => devicePlaysAt(caps, r, formats) !== null;
    if (native(rate)) return null;
    const engineRates = [...RATES_44, ...RATES_48].sort((a, b) => a - b);
    const pick = (list: number[]) => {
      if (list.length === 0) return null;
      return list.find((r) => r >= rate) ?? [...list].sort((a, b) => Math.abs(a - rate) - Math.abs(b - rate))[0];
    };
    const out = pick(engineRates.filter((r) => native(r) && this.config.rate.allowed_rates.includes(r))) ?? pick(engineRates.filter(native));
    if (out === null) return null;
    const r = rateRatioOf(rate, out);
    return r.up <= MAX_RATIONAL_TERM && r.down <= MAX_RATIONAL_TERM ? out : null;
  },
  /** Like io-pw's ladder for Direct and DSP off: the bypass resampler's ratio, then x1. */
  bypassLadder(rate: number): RateRatio[] {
    const out = this.bypassLanding(rate);
    return out === null ? [ONE] : [rateRatioOf(rate, out), ONE];
  },
  /**
   * Like io-pw `direct_rate_policy`: effective rates the device plays
   * natively (`native`; every native engine rate when none is, with the
   * engine bypass resampler), and the configured or effective ones the
   * engine converts on top.
   */
  directPolicy(): { allowed: number[]; native: number[] } {
    const caps = capsFor(this.config.device);
    const allowed = this.effectivePolicy().allowed;
    if (!caps) return { allowed, native: allowed };
    const formats = this.openFormats();
    const plays = (r: number) => formats.some((f) => caps.rates.some((c) => c.rate === r && c.formats.some((x) => x.format === f)));
    let native = allowed.filter(plays);
    if (native.length === 0 && (this.config.rate.bypass_resampler ?? "engine") === "engine") native = [...RATES_44, ...RATES_48].filter(plays).sort((a, b) => a - b);
    const converted = [...new Set([...this.config.rate.allowed_rates, ...allowed])].filter((r) => !native.includes(r) && this.bypassLanding(r) !== null);
    return { allowed: [...native, ...converted].sort((a, b) => a - b), native };
  },
  directRates(): number[] {
    return this.directPolicy().allowed;
  },
  /**
   * Like io-pw `rate_arbiter::sink_rate`: a client's rate when the sink
   * plays it, else the next higher (or closest) of the sink's native rates.
   * A converted rate is only chosen for a client at exactly that rate, so
   * nothing is converted twice and a native rate never.
   */
  sinkRate(r: number, allowed: number[], native: number[]): number {
    if (allowed.includes(r)) return r;
    const base = native.length ? native : allowed;
    if (base.length === 0) return r;
    return base.find((a) => a >= r) ?? [...base].sort((a, b) => Math.abs(a - r) - Math.abs(b - r))[0];
  },
  /**
   * The graph rate: like the engine's rate arbiter, without its timers. One
   * app (or several that agree) is followed; when they disagree
   * `rate.conflict` decides. Streams are listed in start order.
   */
  graphRate(): number {
    const policy = this.config.rate;
    const eff = this.effectivePolicy();
    if (!policy.follow_source) return eff.defaultRate;
    // A stream at a rate the device cannot play maps onto the next allowed
    // rate (PipeWire resamples it), like `choose_allowed_rate`. Direct's
    // clients map through Direct's rates (the engine bypass resampler's
    // included), the DSP sink's through its own, like the arbiter.
    const onDirect = this.activeSink() === "direct";
    const direct = onDirect ? this.directPolicy() : { allowed: [], native: [] };
    const [allowed, native] = direct.allowed.length ? [direct.allowed, direct.native] : [eff.allowed, eff.native];
    // Like the arbiter: every client's rate maps onto the sink's rates.
    const wanted = this.feeding()
      .map((s) => s.rate)
      .filter((r): r is number => !!r)
      .map((r) => this.sinkRate(r, allowed, native));
    // Direct keeps the current rate while a client still plays at it
    // (`keep_current`, whatever `rate.conflict` says), as the arbiter does.
    const conflict = onDirect ? "keep_current" : policy.conflict;
    let rate: number;
    if (wanted.length === 0) rate = eff.allowed.includes(this.lastRate) ? this.lastRate : eff.defaultRate;
    else if (wanted.every((r) => r === wanted[0])) rate = wanted[0];
    else if (conflict === "highest") rate = Math.max(...wanted);
    else if (conflict === "default_rate") rate = eff.defaultRate;
    else rate = wanted.includes(this.lastRate) ? this.lastRate : wanted[0];
    this.lastRate = rate;
    return rate;
  },
} satisfies ThisType<MockDaemon>;

export type RatesSlice = typeof ratesMethods;

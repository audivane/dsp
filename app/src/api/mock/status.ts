import { DEFAULT_ALSA_PERIODS } from "../../lib/device/bufferSize";
import { codecChoice, codecDelayFrames } from "../../lib/liveCodec";
// Status: what the daemon reports, its device and follower views, and the rate
// and stage facts behind them. `validateOutputs` and `checkKeepPitch` carry
// `this: MockDaemon`: TypeScript drops `never`-call narrowing under ThisType.

import { mockStemsStatus } from "./stems";
import { mockCustomFaults, mockCustomLive } from "./customCircuit";
import { CUSTOM_TEXT } from "../../lib/harmonics/customCircuit";
import { mockTuningStatus } from "./tuning";
import { blockingCalibration, DEFAULT_MAX_FOLLOWERS, liveFollowers, validFollowerLimit } from "../../lib/device/followers";
import { ALLOWED_SOURCE_RATES } from "../../lib/upsampling/upsamplerLimits";
import { DEVICES, MOCK_LIMITS, clone, zeroLatency } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { ONE, capsFor, chainB, chainIsPassthrough, devicePlaysAt, outRate, planOpen, ratioCandidates, sameDevice } from "./model";
import { PRESET_PARTS } from "../../lib/presetParts";
import { convList } from "../../lib/chain";
import { cpuRefusal } from "./cpuBudget";
import { effectiveEndHz, tiltPairProblem, tiltProblem } from "../../lib/eq/tilt";
import { limiterDelay, pitchActive as stagePitchActive } from "../../lib/effects";
import { chainMaxBlock, scaledQuantum } from "../../lib/upsampling/filterDesign";
import type { ChainConfig, DeviceInfo, EngineConfig, FollowerState, FollowerStatus, OutputsStatus, PassthroughBreak, RateRatio, SinkChoice, Status, TiltConfig, VarispeedStatus } from "../types";
import type { MockDaemon } from "./daemon";

export const statusMethods = {
  /** As the daemon: a chain fallback is per source rate; another rate ends it, and the rate left counts as overloaded. */
  perRateEnd() {
    const o = this.overload;
    if (!o || !o.source_rate || o.action.startsWith("varispeed") || this.graphRate() === o.source_rate) return;
    if (!this.trippedRates.includes(o.source_rate)) this.trippedRates.push(o.source_rate);
    this.overload = null;
  },
  status(): Status {
    this.perRateEnd();
    const st = this.currentStatus();
    return this.music ? this.musicStatus(st) : st;
  },
  currentStatus(): Status {
    // The engine runs the overload fallback, not the saved upsampler.
    const saved = this.chainOn();
    const chain = this.overload?.action === "upsampler_off" ? { ...saved, upsampler: { ...saved.upsampler, target: "off" as const } } : saved;
    const sink = this.activeSink();
    // Direct never upsamples: it moves the graph to a native rate.
    const direct = this.directPolicy();
    const directRates = direct.allowed;
    let rate = this.graphRate();
    if (sink === "direct" && directRates.length && !directRates.includes(rate)) rate = this.sinkRate(rate, directRates, direct.native);
    const dspPath = this.config.dsp_enabled && this.overload?.action !== "bypass" && sink !== "direct";
    const tuning = mockTuningStatus(this);
    const upsamplerRates = this.upsamplerRates();
    const upsamplerFallbackNow = dspPath && this.feeding().length > 0 ? upsamplerRates.find((r) => r.source_rate === rate && r.fallback) : undefined;
    const caps = capsFor(this.config.device);
    const candidates = dspPath ? ratioCandidates(chain, rate, caps, this.config.formats) : this.bypassLadder(rate);
    const plan = caps ? planOpen(caps, rate, candidates, this.config.formats) : { ratio: candidates[0] ?? ONE, format: this.config.formats[0] ?? null };
    const rateRatio = plan?.ratio ?? ONE;
    const outputRate = outRate(rate, rateRatio);
    const ratio = rateRatio.down === 1 ? rateRatio.up : 0;
    const format = this.released ? null : (plan?.format ?? null);
    const eff = this.effectivePolicy();
    const feeding = this.feeding();
    const breaks: PassthroughBreak[] = [];
    if (feeding.length === 0) breaks.push({ reason: "not_playing" });
    // The engine bypass resampler's conversion processes the samples too
    // (it resamples and dithers, at unity volume included).
    const converting = !dspPath && rateRatio.up !== rateRatio.down && feeding.length > 0;
    const varispeed = this.varispeedStatus(dspPath && !this.released);
    const dspActive = (dspPath && !chainIsPassthrough(chain)) || converting || varispeed.active;
    if (dspActive) breaks.push({ reason: "dsp_active" });
    if (ratio > 1) breaks.push({ reason: "upsampling", ratio });
    else if (rateRatio.up !== rateRatio.down) breaks.push({ reason: "rate_conversion", graph_rate: rate, output_rate: outputRate });
    if (varispeed.active) breaks.push({ reason: "varispeed", speed: varispeed.speed });
    // A non-unity digital part marks the engine DSP-active on every path:
    // DSP, Direct and bypass (control-plane.md, "Digital volume & balance").
    const digitalPart = Math.abs(this.volume.software_db) >= 0.02 || this.volume.muted;
    if (!dspActive && digitalPart) breaks.push({ reason: "dsp_active" });
    for (const s of feeding) if ((s.volume ?? 1) !== 1 || s.muted) breaks.push({ reason: "volume", node: s.node, volume: s.muted ? 0 : (s.volume ?? 1) });
    if (feeding.length > 1) breaks.push({ reason: "mixing", streams: feeding.length });
    for (const s of feeding) if (s.rate && s.rate !== rate) breaks.push({ reason: "resampled", stream_rate: s.rate, graph_rate: rate });
    const resampling = rateRatio.up !== rateRatio.down;
    const design = dspPath && resampling ? this.design(chain.upsampler, rate, rateRatio) : null;
    const upTaps = design ? design.taps : 0;
    const upLat = design ? (design.latency / outputRate) * 1000 : 0;
    const convLat = dspPath && convList(chain).some((c) => c.enabled) ? 2.7 : 0;
    const pitchLat = dspPath && stagePitchActive(chain.pitch) ? (chain.pitch.quality === "max" && rate <= 96000 ? 240 : 120) : 0;
    const limLat = dspPath && chain.limiter && chain.limiter.mode !== "off" ? limiterDelay(chain.limiter.lookahead_ms, outputRate).ms : 0;
    const overlapFrames = this.config.stage_overlap_frames ?? 0;
    const abInPath = this.config.ab && this.overload?.action !== "ab_off";
    const overlapActive = overlapFrames > 0 && this.running && !!format && sink === "dsp" && dspPath
      && !abInPath && this.config.channel_workers !== false && rateRatio.up > rateRatio.down && chain.harmonics?.enabled;
    const quantum = scaledQuantum(this.config.quantum, rate);
    const chainBlock = chainMaxBlock(this.config.quantum, rate);
    const overlapDelay = overlapActive ? Math.ceil(Math.min(overlapFrames, chainBlock) * rateRatio.up / rateRatio.down) : 0;
    const overlapLat = overlapDelay > 0 ? overlapDelay * 1000 / outputRate : 0;
    const periods = this.config.alsa_periods ?? DEFAULT_ALSA_PERIODS;
    const period = Math.round(quantum * outputRate / rate);
    const stems = mockStemsStatus(this, this.config, dspPath && !this.released, quantum * 1000 / rate);
    const outputs = this.outputsStatus(sink, outputRate);
    const codecLat = dspPath && chain.codec?.enabled ? codecDelayFrames(codecChoice(chain.codec), quantum) / 48 : 0;
    const filters = upLat + convLat + pitchLat + limLat + overlapLat + codecLat + varispeed.latency_frames * 1000 / rate;
    this.latency = period * 1000 / outputRate * (periods - 1) + filters
      + (dspPath ? (stems.latency_ms + outputs.alignment_ms) / varispeed.speed : 0);
    const loadBase = !dspPath ? 0.004 : 0.012 + convList(chain).filter((c) => c.enabled).length * 0.02 + (resampling ? (upTaps / 65536) * 0.03 * (Math.max(1, rateRatio.up / rateRatio.down) / 4) : 0);
    const partPresets = PRESET_PARTS.flatMap((part) => {
      const state = this.presetState(part);
      return state ? [{ part, ...state }] : [];
    });
    // The mock plays chain A only.
    const customLanes = this.config.dsp_enabled ? mockCustomFaults.lanes(this.config.chain.harmonics, Date.now(), mockCustomLive.revision) : [];
    return {
      version: this.engineVersion,
      state: !this.running ? "error" : this.released ? "idle" : feeding.length ? "playing" : "ready",
      conv_warnings: [],
      calibration: this.calibrationStatus(),
      device: this.config.device,
      error: this.engineError ?? (customLanes.some((lane) => lane.muted) ? CUSTOM_TEXT.muted : null),
      format,
      graph_rate: rate,
      output_rate: outputRate,
      rate_ratio: rateRatio,
      ratio,
      quantum,
      alsa_buffer: this.running && !this.released && feeding.length ? { period_frames: period, buffer_frames: periods * period } : undefined,
      latency_ms: Math.round(this.latency * 10) / 10,
      filter_latency_ms: Math.round(filters * 10) / 10,
      stage_overlap: {
        state: overlapDelay > 0 ? "active" : overlapFrames > 0 ? "unavailable" : "off",
        requested_frames: overlapFrames,
        delay_out_frames: overlapDelay,
      },
      conv_latency_ms: convLat,
      xruns: this.xruns,
      dsp_load: Math.round(loadBase * 1000) / 1000,
      custom_circuit_faults: customLanes,
      ...(mockCustomLive.edit ? { custom_circuit_edit: { ...mockCustomLive.edit } } : {}),
      dsp_enabled: this.config.dsp_enabled,
      active_sink: sink,
      passthrough: {
        intact: breaks.length === 0,
        broken_because: breaks,
        caveats: [],
      },
      ab: this.config.ab ? this.abStatus() : null,
      // A load other than the system's own: a small calibration, side A only.
      load_calibration: [this.config.dsp_enabled && this.config.chain.harmonics?.enabled ? { load_calibration_db: -0.3, load_calibration_pending: false } : null],
      volume: this.volumeStatus(),
      preset: this.presetState(undefined),
      part_presets: partPresets,
      device_caps: this.released ? null : caps,
      effective_rates: this.released ? [] : [...new Set([...eff.allowed, ...directRates])].sort((a, b) => a - b),
      direct_rates: this.released ? [] : directRates,
      playable_rates: this.released ? [] : this.playableRates(),
      bypass_resampler: this.released ? null : this.bypassStatus(sink, rate, rateRatio, feeding),
      effective_default_rate: this.released ? null : eff.defaultRate,
      dither_bits: format ? Math.min(this.config.chain.output.bits, format === "s16" ? 16 : format === "s32" ? 32 : 24) : null,
      dither_bits_b: format && this.config.ab ? Math.min(chainB(this.config.ab, this.config.chain).output.bits, format === "s16" ? 16 : format === "s32" ? 32 : 24) : null,
      limiter_held_db: this.config.chain.limiter?.mode !== "off" ? this.limHeld : 0,
      // System-wide routing makes Audivane DSP the default, so there is no
      // other "normal" output to name.
      normal_output: this.config.routing.mode === "apps" ? "Built-in Audio Analog Stereo" : null,
      eq_tilt: this.tiltStatus(this.config.chain, rate),
      eq_tilt_b: this.config.ab ? this.tiltStatus(chainB(this.config.ab, this.config.chain), rate) : null,
      overload: this.overload ? clone(this.overload) : null,
      upsampler_rates: upsamplerRates,
      ...(upsamplerFallbackNow ? { upsampler_fallback_now: upsamplerFallbackNow } : {}),
      rt_load_max: 0,
      varispeed,
      stems,
      ...(tuning ? { tuning } : {}),
      limits: { ...MOCK_LIMITS },
      waiting_for_device: false,
      pipewire_reconnecting: false,
      outputs,
    };
  },
  /**
   * `status.outputs`, like the engine's: each follower opens, locks over
   * a few seconds (muted), then plays in sync. The SPK card's large periods
   * leave it unaligned (late by 42 ms) once the master's alignment settles
   * at 60 ms; a device missing from the list, or in `lostFollowers`, is lost.
   */
  outputsStatus(sink: SinkChoice | null, masterRate: number): OutputsStatus {
    const list = this.config.outputs.followers;
    const now = this.followerClock();
    const heard = sink !== "direct" && this.config.dsp_enabled;
    const limit = this.config.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS;
    const followers = list.map((f, i): FollowerStatus => {
      const listed = DEVICES.find((d) => d.id === f.device);
      const card = listed?.card ?? "";
      const lost = !listed || this.lostFollowers.has(f.device);
      const age = now - (this.followerSince.get(f.device) ?? now);
      const running = this.running && !this.released;
      const state: FollowerState = i >= limit ? "parked" : !running ? "off" : lost ? "lost"
        : age < 400 ? "opening" : age < 3000 ? "locking" : !f.enabled || !heard || calibrationMutes(this.config, f.device) ? "muted" : card === "SPK" ? "unaligned" : "locked";
      const open = state !== "parked" && state !== "off" && state !== "lost" && state !== "opening";
      // A steady clock offset per card, settling while it locks.
      const seed = [...f.device].reduce((a, c) => (a * 31 + c.charCodeAt(0)) % 997, 7);
      const ppm = ((seed % 120) - 60) / 1.7;
      const settle = state === "locking" ? 1 + (3000 - age) / 600 : 1;
      const caps = capsFor(f.device);
      const rate = caps?.rates.some((r) => r.rate === masterRate) ? masterRate : (caps?.rates[caps.rates.length - 1]?.rate ?? masterRate);
      const period = card === "SPK" ? 4096 : 1024;
      return {
        device: f.device,
        enabled: f.enabled,
        trim_ms: f.trim_ms,
        volume_db: f.volume_db,
        follow_volume: f.follow_volume ?? false,
        level_db: state !== "parked" && f.follow_volume && typeof f.follow_ref_db === "number" ? Math.min(0, f.volume_db + this.volume.volume_db - f.follow_ref_db) : f.volume_db,
        state,
        offset_ms: state === "unaligned" || (state === "muted" && card === "SPK") ? 42 : 0,
        ppm: open ? Math.round(ppm * settle * 10) / 10 : 0,
        phase_error_frames: open ? (state === "locking" ? 3.2 : 0.1) : 0,
        bandwidth_hz: open ? (state === "locking" ? 2 : 0.05) : 0,
        skips: open && state !== "locking" ? 1 : 0,
        xruns: 0,
        latency_ms: open ? Math.round(((period * 3) / rate) * 1000 * 10) / 10 : 0,
        device_rate: open ? rate : 0,
        period: open ? period : 0,
        playable_rates: open && caps ? ALLOWED_SOURCE_RATES.filter((r) => devicePlaysAt(caps, r, caps.formats)) : [],
        output_channels: f.output_channels,
        device_channels: open ? Math.max(caps?.channels ?? 2, f.output_channels ? Math.max(...f.output_channels) + 1 : 0) : 0,
        device_channels_max: open ? (caps?.channels_max ?? 2) : 0,
        error: state === "lost" ? "the device is not connected" : null,
        own_chain: f.chain_patch ? Object.keys(f.chain_patch) : [],
        latency: zeroLatency(open ? rate : 0),
      };
    });
    const alignment = !limit || followers.length === 0 ? 0 : followers.some((f) => f.offset_ms > 0) ? 60 : 6;
    return { alignment_ms: alignment, master: zeroLatency(limit && followers.length ? masterRate : 0), followers, settling: null };
  },
  /** Like the daemon's `validate_outputs`. */
  validateOutputs(this: MockDaemon, c: EngineConfig) {
    this.validateLiveStages(c);
    const list = c.outputs?.followers ?? [];
    const limit = this.legacyFollowers ? DEFAULT_MAX_FOLLOWERS : c.outputs.max_followers;
    if (!validFollowerLimit(limit)) this.bad("max_followers must be a whole number from 0 to 4294967295");
    if (this.legacyFollowers && list.length > limit) this.bad(`outputs.followers: at most ${limit} followers`);
    const bundle = blockingCalibration(c, limit);
    if (bundle) this.bad(`Turn off room calibration “${bundle}” before parking its devices.`);
    const seen = new Set<string>();
    list.forEach((f, i) => {
      const at = `outputs.followers[${i}]`;
      if (f.chain_patch?.speaker != null) this.bad(`${at}.speaker: virtual speaker cannot run on a follower`);
      if (f.chain_patch?.codec != null) this.bad(`${at}.codec: Codec cannot run on a follower`);
      if (!f.device.startsWith("hw:") || f.device.trim() !== f.device) this.bad(`${at}.device "${f.device}" must be an ALSA \`hw:\` device such as "hw:CARD=USB,DEV=0"`);
      if (f.device === c.device) this.bad(`${at}.device ${f.device} is the main output device; a follower plays another one`);
      if (seen.has(f.device)) this.bad(`${at}.device ${f.device} is listed twice`);
      seen.add(f.device);
      if (!Number.isFinite(f.trim_ms) || Math.abs(f.trim_ms) > 50) this.bad(`${at}.trim_ms must be between -50 and 50 ms (got ${f.trim_ms})`);
      if (!Number.isFinite(f.volume_db) || f.volume_db < -120 || f.volume_db > 0) this.bad(`${at}.volume_db must be between -120 and 0 dB (got ${f.volume_db})`);
      if (f.output_channels) this.validateOutputChannels(f.output_channels, `${at}.output_channels`);
      const period = f.period_ms;
      if (period != null && !(Number.isFinite(period) && period >= 5 && period <= 50)) this.bad(`${at}.period_ms must be between 5 and 50 ms (got ${period})`);
    });
    if (limit && list.length && c.varispeed.enabled && c.varispeed.speed > 1.996) {
      this.bad(`varispeed.speed is at most 1.996 while followers play (got ${c.varispeed.speed}): each follower corrects its clock on top of it`);
    }
  },
  /** Start the walk of followers new to the list; forget removed ones. */
  syncFollowers() {
    const now = this.followerClock();
    const list = new Set(liveFollowers(this.config.outputs).map((f) => f.device));
    for (const d of [...this.followerSince.keys()]) if (!list.has(d)) this.followerSince.delete(d);
    for (const d of list) if (!this.followerSince.has(d)) this.followerSince.set(d, now);
  },
  /**
   * Like the engine's budget: the time stretch alone is over it at
   * 176.4 kHz graph rates and above (it fits up to 96 kHz).
   */
  checkKeepPitch(this: MockDaemon, rate: number) {
    if (rate >= 176_400) {
      const macs = Math.round((1200 * rate) / 192_000);
      this.bad(
        `Keep pitch is not available at ${rate} Hz: the time stretch alone needs ${macs} M multiply-adds per second per channel at its slowest speed, more than the 800 M budget; play at a lower rate or turn Keep pitch off`,
      );
    }
  },
  /**
   * The varispeed stage, applied at once (no ramp). With equal device and graph periods,
   * speedup needs four 1 ms cycle slots in half a period.
   */
  varispeedStatus(dspPath: boolean): VarispeedStatus {
    const v = this.config.varispeed;
    const rate = this.graphRate();
    // Keep pitch at a rate over the budget: the request stays, the stage
    // is off (as the engine after a renegotiation).
    const keepPitchOver = v.enabled && v.keep_pitch && rate >= 176_400;
    const active = v.enabled && dspPath && !keepPitchOver;
    const capped = scaledQuantum(this.config.quantum, rate) * 1000 / rate < 8;
    const speedLimit = capped ? 1 : 2;
    const target = active ? Math.min(v.speed, speedLimit) : 1;
    // The stretch's delay is about 135 ms (6 691 frames at 48 kHz).
    const latency = v.keep_pitch ? Math.round(0.1394 * rate) : 507.5;
    return {
      enabled: v.enabled,
      keep_pitch: v.keep_pitch,
      active,
      speed: target,
      target,
      requested: v.speed,
      speed_limit: speedLimit,
      cap_reason: capped ? "quantum_too_small" : null,
      ramping: false,
      fading: false,
      latency_frames: active ? latency : 0,
      latency_exact: true,
      held: null,
      overload_hold: "none",
      underfeed_events: 0,
      underfeed_frames: 0,
      short_cycles: 0,
      gap_fades: 0,
      error: keepPitchOver ? `Keep pitch is not available at ${rate} Hz: the time stretch is over the CPU budget at this rate` : null,
    };
  },
  /** The daemon's CPU admission of `next`, and the end of a fallback it replaces. */
  admitCpu(next: EngineConfig) {
    const st = this.status();
    const refusal = cpuRefusal(this.config, next, st.state === "playing" ? st.graph_rate : null);
    if (refusal) throw new DaemonError(ErrorCode.INVALID_PARAMS, refusal);
    const o = this.overload;
    if (!o) return;
    const part = (c: EngineConfig) => JSON.stringify([c.chain.upsampler, c.chain.output, c.ab !== null]);
    // A/B off ends with a new side B (not B following an edit of A).
    if (o.action === "ab_off") {
      if (JSON.stringify(next.ab?.b ?? null) !== JSON.stringify(this.config.ab?.b ?? null)) this.overload = null;
      return;
    }
    const ends = o.action === "bypass" ? JSON.stringify([next.dsp_enabled, next.chain, next.ab]) !== JSON.stringify([this.config.dsp_enabled, this.config.chain, this.config.ab]) : part(next) !== part(this.config);
    if (ends) {
      this.overload = null;
      this.trippedRates = [];
    }
  },
  /**
   * `Status.bypass_resampler`, like the engine's: active while Direct or DSP
   * off converts, else why PipeWire still resamples a stream there.
   */
  bypassStatus(sink: SinkChoice | null, rate: number, ratio: RateRatio, feeding: { rate?: number | null }[]): Status["bypass_resampler"] {
    const mode = this.config.rate.bypass_resampler ?? "engine";
    const bypassPath = sink === "direct" || !this.config.dsp_enabled;
    const active = bypassPath && ratio.up !== ratio.down && feeding.length > 0;
    let reason: string | null = null;
    const other = feeding.map((s) => s.rate).find((r): r is number => !!r && r !== rate);
    if (mode === "engine" && bypassPath && !active && other) {
      const why = !this.config.rate.follow_source
        ? "rate following is off"
        : !this.config.rate.allowed_rates.includes(other)
          ? `${other} Hz is not in the allowed rates`
          : feeding.some((s) => s.rate === rate)
            ? `another stream plays at ${rate} Hz`
            : this.bypassLanding(other) === null
              ? `the engine cannot convert ${other} Hz to a rate the DAC plays`
              : "the graph has not moved yet";
      reason = `PipeWire resamples the ${other} Hz stream: ${why}`;
    }
    return { mode, active, reason };
  },
  /** `Status.eq_tilt`: the tilt stage's effective band at the graph rate (both sections), like the engine's. */
  tiltStatus(chain: ChainConfig, rate: number): Status["eq_tilt"] {
    const eq = chain.eq;
    const on = (
      [
        ["tilt", eq?.tilt],
        ["tilt_high", eq?.tilt_high],
      ] as const
    ).filter((e): e is readonly ["tilt" | "tilt_high", TiltConfig] => !!e[1]?.enabled);
    if (on.length === 0) return null;
    const first = on[0][1];
    const last = on[on.length - 1][1];
    const notes = on
      .filter(([, t]) => effectiveEndHz(t, rate) < t.end_hz)
      .map(([k, t]) => `${k} end_hz clamped from ${t.end_hz.toFixed(3)} to ${effectiveEndHz(t, rate).toFixed(3)} Hz at ${rate} Hz (0.45 * fs)`);
    const pair = eq?.tilt && eq.tilt_high ? tiltPairProblem(eq.tilt, eq.tilt_high) : null;
    const why = pair ? `tilt: ${pair}` : on.map(([k, t]) => (tiltProblem(t, rate) ? `${k}: ${tiltProblem(t, rate)}` : null)).find((e) => e) ?? null;
    return {
      sample_rate: rate,
      effective_start_hz: first.start_hz,
      effective_end_hz: effectiveEndHz(last, rate),
      clamp_note: notes.length ? notes.join("; ") : null,
      error: why,
    };
  },
  listDevices(): DeviceInfo[] {
    return DEVICES.map((d) => ({ ...d, active: sameDevice(d, this.config.device) }));
  },
} satisfies ThisType<MockDaemon>;

export type StatusSlice = typeof statusMethods;

/** Like the engine's `muted_by_calibration`: a part of a loaded calibration switched off. */
function calibrationMutes(cfg: EngineConfig, device: string): boolean {
  const cal = cfg.calibration;
  return !!cal && cal.enabled === false && cal.followers.some((p) => !p.removed && p.device === device);
}

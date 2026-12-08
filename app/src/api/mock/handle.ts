// The call dispatcher: one switch over the protocol's methods. The methods
// that throw through `bad` carry `this: MockDaemon`: TypeScript drops
// `never`-call narrowing when `this` comes from ThisType.

import { DEVICES, IR_DIR, IR_FACTS, clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { MOCK_CIRCUIT_PRESETS, MOCK_HARMONICS_PRESETS, MOCK_HARMONICS_SYSTEMS, mockHarmonicsReadout, mockHarmonicsSpectrum } from "../mockHarmonics";
import { PRESET_PARTS, applyPreset, presetCovers } from "../../lib/presetParts";
import { catalogueDesign } from "../mockCatalogue";
import { checkDesign as mockCheckDesign } from "../mockDesignCheck";
import { convList, emptyEq, normalizeEq } from "../../lib/chain";
import { defaultHarmonics } from "../../lib/effects";
import { mockConvResponse } from "../mockConvResponse";
import { mockHarmonicsLive } from "../mockHarmonicsLive";
import { normalizeRatePolicy } from "../../lib/rates";
import { MAX_STAGE_OVERLAP_FRAMES, MIN_STAGE_OVERLAP_FRAMES, validStageOverlapFrames } from "../../lib/stageOverlap";
import { MAX_QUANTUM, MIN_QUANTUM, validQuantum } from "../../lib/bufferSize";
import { normalizeTilt } from "../../lib/tilt";
import { parseApo } from "../../lib/apo";
import { type ChainConfig, type ConvolutionConfig, type EngineConfig, type FilterDesign, type HardwareVolume, type HarmonicsSpectrumTrace, type PresetPart, type RateTarget, type ResponseWindowRequest, type SelfTestResult, type SetStreamVolumeParams, type SetVarispeedParams, type SetVolumeGuardedParams, type SetVolumeParams, type SinkChoice, type UpsamplerConfig, type UpsamplerResponse, BALANCE_MAX_DB, VOLUME_MAX_DB, VOLUME_MIN_DB } from "../types";
import { type MockPreset, capsFor, chainB, defaultChain, normalizeAbWithChainA, normalizeDcBlock, presetKey } from "./model";
import type { MockDaemon } from "./daemon";
import { mockFitSources } from "./harmonicsFit";
import type { HarmonicsConfig } from "../generated";

export const handleMethods = {
  handle(this: MockDaemon, method: string, params: unknown): unknown {
    if (!this.running) throw new DaemonError(ErrorCode.DISCONNECTED, "the engine is not running");
    const p = params as Record<string, unknown>;
    const cfg = this.config;
    const mutate = (fn: () => void) => {
      fn();
      this.normalizeB();
      // A measurement is of one pair: a change to either side ends it (a level or label change does not).
      if (this.abMeasure && this.abMeasure.pair !== this.abPair()) this.abMeasureEnd("cancelled: the compared chains changed");
      this.emitConfig();
      return null;
    };
    switch (method) {
      case "status":
        return this.status();
      case "get_config":
        return clone(cfg);
      case "set_config":
        return mutate(() => {
          const next = clone(params as EngineConfig);
          if (!validQuantum(next.quantum)) this.bad(`quantum must be a power of two between ${MIN_QUANTUM} and ${MAX_QUANTUM} (got ${next.quantum})`);
          const overlap = next.stage_overlap_frames ?? 0;
          if (overlap === 0) delete next.stage_overlap_frames;
          else if (!validStageOverlapFrames(overlap)) {
            this.bad(`stage_overlap_frames must be 0 or between ${MIN_STAGE_OVERLAP_FRAMES} and ${MAX_STAGE_OVERLAP_FRAMES} (got ${overlap})`);
          }
          if (next.chain.dc_block !== undefined) next.chain.dc_block = normalizeDcBlock(next.chain.dc_block);
          if (next.chain.eq) next.chain.eq = normalizeEq(next.chain.eq);
          if (next.chain.eq?.tilt) next.chain.eq.tilt = normalizeTilt(next.chain.eq.tilt);
          if (next.chain.eq?.tilt_high) next.chain.eq.tilt_high = normalizeTilt(next.chain.eq.tilt_high);
          if (next.ab) {
            next.ab = normalizeAbWithChainA(next.ab, next.chain).ab;
          }
          // Like the daemon's `normalize_rates` + `validate`.
          if (!next.rate.allowed_rates.length) throw new DaemonError(ErrorCode.INVALID_PARAMS, "rate.allowed_rates must not be empty");
          next.rate = normalizeRatePolicy(next.rate);
          this.validateChain(next.chain, next.rate.allowed_rates);
          if (next.ab) this.validateChain(chainB(next.ab, next.chain), next.rate.allowed_rates);
          this.admitCpu(next);
          next.outputs ??= { followers: [] };
          this.validateOutputs(next);
          // Like the daemon: the level belongs to `set_volume`, so the
          // incoming volume, balance and mute are ignored.
          if (next.volume) {
            next.volume = { ...next.volume, volume_db: this.volume.volume_db, balance_db: this.volume.balance_db, muted: this.volume.muted };
            this.validateVolume(next.volume);
          }
          this.config = next;
          this.syncFollowers();
          if (next.volume) this.applyVolumeSettings(next.volume);
        });
      case "set_eq":
        return mutate(() => {
          const rawEq = params === null ? null : clone(params as NonNullable<ChainConfig["eq"]>);
          const eq = rawEq ? normalizeEq(rawEq) : null;
          if (eq?.tilt) eq.tilt = normalizeTilt(eq.tilt);
          if (eq?.tilt_high) eq.tilt_high = normalizeTilt(eq.tilt_high);
          const chain = { ...cfg.chain, eq };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_convolution":
        return mutate(() => {
          const v = params as ChainConfig["convolution"];
          const list = (v === null ? [] : Array.isArray(v) ? clone(v) : [clone(v)]).filter((c) => !c.calibration);
          // As the daemon: the room calibration's item stays in place.
          const kept = convList(cfg.chain).filter((c) => c.calibration);
          cfg.chain.convolution = [...list, ...(cfg.calibration ? kept : [])];
        });
      case "bundle_load":
        return mutate(() => {
          const path = String((params as { path?: unknown } | null)?.path ?? "");
          if (!path.endsWith(".json")) this.bad(`bundle_load: ${path}: not a bundle manifest`);
          const item = {
            name: "Room calibration: desk",
            enabled: true,
            ir_path: "",
            gain_db: 0,
            calibration: true,
            matrix: [
              { in: 0, out: 0, ir_path: IR_DIR + "mains_LL.wav", gain_db: 0 },
              { in: 1, out: 1, ir_path: IR_DIR + "mains_RR.wav", gain_db: 0 },
            ],
          };
          cfg.chain.convolution = [...convList(cfg.chain).filter((c) => !c.calibration), item];
          cfg.calibration = { path, label: "desk", design_rate_hz: 48000, master: item, followers: [] };
        });
      case "bundle_unload":
        return mutate(() => {
          if (!cfg.calibration) this.bad("no room calibration is loaded");
          cfg.chain.convolution = convList(cfg.chain).filter((c) => !c.calibration);
          delete cfg.calibration;
        });
      case "bundle_gain":
        mutate(() => {
          const p = (params ?? {}) as { device?: string; gain_db?: number | null };
          const c = cfg.calibration;
          if (!c) this.conflict("no room calibration is loaded");
          const g = p.gain_db ?? null;
          if (g !== null && !(g >= -60 && g <= 24)) this.bad(`bundle_gain: gain_db must be between -60 and 24 dB (got ${g})`);
          const main = !p.device || p.device === "master" || p.device === cfg.device;
          const f = main ? null : c.followers.find((x) => x.device === p.device);
          if (!main && !f) this.bad(`bundle_gain: ${p.device} is not a part of the loaded calibration`);
          const item = main ? c.master : f!.item;
          if (!item) this.bad("bundle_gain: the loaded calibration has no master part");
          const base = (main ? c.master_manifest_gain_db : f!.manifest_gain_db) ?? item.gain_db;
          item.gain_db = g ?? base;
          const keep = item.gain_db !== base ? base : undefined;
          if (main) {
            if (keep === undefined) delete c.master_manifest_gain_db;
            else c.master_manifest_gain_db = keep;
            cfg.chain.convolution = convList(cfg.chain).map((x) => (x.calibration ? { ...x, gain_db: item.gain_db } : x));
          } else if (keep === undefined) delete f!.manifest_gain_db;
          else f!.manifest_gain_db = keep;
        });
        return this.calibrationStatus();
      case "bundle_enable":
        mutate(() => {
          const c = cfg.calibration;
          if (!c) this.bad("bundle_enable: nothing changed: no room calibration is loaded");
          const on = Boolean((params as { on?: unknown } | null)?.on);
          c.enabled = on;
          // As the daemon: off, the placed copies are disabled; on, they play.
          cfg.chain.convolution = convList(cfg.chain).map((x) => (x.calibration ? { ...x, enabled: on } : x));
        });
        return this.calibrationStatus();
      case "bundle_show":
        return this.calibrationStatus();
      case "set_convolution_safety":
        return mutate(() => {
          cfg.convolution_safety = clone(params as NonNullable<EngineConfig["convolution_safety"]>);
        });
      case "set_upsampler":
        return mutate(() => {
          const next = { ...cfg.chain, upsampler: clone(params as ChainConfig["upsampler"]) };
          this.validateChain(next);
          this.admitCpu({ ...cfg, chain: next, ab: cfg.ab ? normalizeAbWithChainA(cfg.ab, next).ab : null });
          cfg.chain = next;
        });
      case "set_dc_block":
        return mutate(() => {
          const next = normalizeDcBlock(params);
          const chain = { ...cfg.chain, dc_block: next };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_crossfeed":
        return mutate(() => {
          const chain = { ...cfg.chain, crossfeed: params === null ? null : this.crossfeedAsStored(clone(params as NonNullable<ChainConfig["crossfeed"]>)) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_varispeed": {
        const given = (params ?? {}) as SetVarispeedParams;
        for (const k of ["enabled", "speed", "ramp_ms", "keep_pitch"] as const) {
          if (k in given && given[k] === null) this.bad(`invalid type: null, expected ${k === "enabled" || k === "keep_pitch" ? "a boolean" : "f64"}`);
        }
        const next = { ...cfg.varispeed, ...given };
        if (next.enabled && next.keep_pitch) this.checkKeepPitch(this.graphRate());
        if (!(Number.isFinite(next.speed) && next.speed >= 0.5 && next.speed <= 2)) this.bad(`varispeed.speed must be between 0.5 and 2 (got ${next.speed})`);
        if (!(Number.isFinite(next.ramp_ms) && next.ramp_ms >= 0 && next.ramp_ms <= 10000)) this.bad(`varispeed.ramp_ms must be between 0 and 10000 ms (got ${next.ramp_ms})`);
        this.validateOutputs({ ...cfg, varispeed: next });
        cfg.varispeed = next;
        this.emitConfig();
        return this.currentStatus().varispeed;
      }
      case "set_pitch":
        return mutate(() => {
          const chain = { ...cfg.chain, pitch: { ...{ enabled: true, cents: 0, quality: "high" as const }, ...clone(params as ChainConfig["pitch"]) } };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_harmonics":
        return mutate(() => {
          const chain = { ...cfg.chain, harmonics: params === null ? null : clone(params as NonNullable<ChainConfig["harmonics"]>) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_presets":
        return clone(MOCK_HARMONICS_PRESETS);
      case "harmonics_systems":
        return clone(MOCK_HARMONICS_SYSTEMS);
      case "harmonics_circuit_presets":
        return clone(MOCK_CIRCUIT_PRESETS);
      case "harmonics_fit_sources":
        return mockFitSources(p.config as HarmonicsConfig);
      case "harmonics_fit_start":
        return this.harmonicsFits.start(p.config as HarmonicsConfig, String(p.device_id));
      case "harmonics_fit_poll":
        return this.harmonicsFits.poll(String(p.job));
      case "harmonics_fit_cancel":
        return this.harmonicsFits.cancel(String(p.job));
      case "harmonics_fit_apply":
        return mutate(() => {
          const harmonics = this.harmonicsFits.apply(cfg.chain.harmonics, String(p.job));
          const chain = { ...cfg.chain, harmonics };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_readout": {
        const q = (params ?? {}) as { config?: NonNullable<ChainConfig["harmonics"]>; sweep?: boolean; sweep_freq_hz?: number; sweep_level_dbfs?: number };
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        return mockHarmonicsReadout(h, rate, !!q.sweep, q.sweep_freq_hz, q.sweep_level_dbfs);
      }
      case "harmonics_spectrum": {
        const q = (params ?? {}) as { config?: NonNullable<ChainConfig["harmonics"]>; freq_hz: number; level_dbfs: number; traces?: HarmonicsSpectrumTrace[] };
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        const out = cfg.chain.output;
        return mockHarmonicsSpectrum(h, rate, q.freq_hz, q.level_dbfs, q.traces ?? [], { bits: out.bits, dither: out.dither });
      }
      case "harmonics_live": {
        const st = this.status();
        const playing = st.state === "playing" && this.config.dsp_enabled;
        this.liveSeq++;
        // A blind test hides it (it would give the side away).
        if (this.abBlind) return { ...mockHarmonicsLive(null, st.output_rate || 96000, false, 0, 0), state: "hidden" };
        // The side playing.
        const h = cfg.ab && this.abSide === "b" ? cfg.ab.chain_b?.harmonics : cfg.chain.harmonics;
        return mockHarmonicsLive(h, st.output_rate || 96000, playing, Date.now() - this.liveStart, this.liveSeq);
      }
      case "set_limiter":
        return mutate(() => {
          // Shared with chain B (normalizeB), like the upsampler and output.
          const chain = { ...cfg.chain, limiter: clone(params as ChainConfig["limiter"]) };
          this.validateChain(chain);
          if (chain.limiter?.mode !== cfg.chain.limiter?.mode) this.limHeadroom = 0;
          cfg.chain = chain;
        });
      case "meters":
        return this.meters();
      case "set_output":
        return mutate(() => {
          const chain = { ...cfg.chain, output: clone(params as ChainConfig["output"]) };
          if (![16, 20, 24, 32].includes(chain.output.bits)) this.bad(`output.bits must be 16, 20, 24 or 32 (got ${chain.output.bits})`);
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_formats":
        return mutate(() => {
          const formats = clone(params as EngineConfig["formats"]);
          if (!Array.isArray(formats) || formats.length === 0) this.bad("formats must not be empty");
          cfg.formats = formats;
        });
      case "set_rate":
        return mutate(() => {
          const rate = clone(params as EngineConfig["rate"]);
          if (!rate.allowed_rates.length) this.bad("rate.allowed_rates must not be empty");
          // Like serde: a missing field is the default, an unknown one an error.
          rate.bypass_resampler ??= "engine";
          if (rate.bypass_resampler !== "engine" && rate.bypass_resampler !== "pipewire") {
            this.bad(`unknown variant \`${String(rate.bypass_resampler)}\`, expected \`engine\` or \`pipewire\``);
          }
            const next = normalizeRatePolicy(rate);
          // Like the daemon's `edit`: the whole config is validated, and the
          // upsampler's fractional limits depend on the allowed rates.
          this.validateChain(cfg.chain, next.allowed_rates);
          if (cfg.ab) this.validateChain(chainB(cfg.ab, cfg.chain), next.allowed_rates);
          cfg.rate = next;
        });
      case "set_device":
        return mutate(() => {
          const device = String((params as { device?: unknown })?.device ?? "");
          if (device !== "" && !device.startsWith("hw:")) this.bad(`device must be an ALSA hw: device (got "${device}")`);
          const pair = (params as { output_channels?: unknown })?.output_channels;
          const next = device || DEVICES[0].id;
          if (pair !== undefined) {
            if (!Array.isArray(pair) || pair.length !== 2 || pair[0] === pair[1]) this.bad("output_channels: left and right need two different channels");
            const max = capsFor(next)?.channels_max ?? 0;
            const [l, r] = pair as [number, number];
            if (max && Math.max(l, r) >= max) this.bad(`output_channels [${l}, ${r}]: device '${next}' has ${max} channels (0 to ${max - 1})`);
          }
          this.validateOutputs({ ...cfg, device: next });
          if (pair !== undefined || next !== cfg.device) {
            const p = pair as [number, number] | undefined;
            if (!p || (p[0] === 0 && p[1] === 1)) delete cfg.output_channels;
            else cfg.output_channels = p;
          }
          cfg.device = next;
        });
      case "assign_devices":
        return mutate(() => {
          const list = ((params ?? {}) as { assignments?: { output: string; device: string }[] }).assignments ?? [];
          const next = structuredClone(cfg);
          for (const a of list) {
            if (!DEVICES.some((d) => d.id === a.device)) this.bad(`${a.device} is not a connected USB card`);
            if (a.output === "master") next.device = a.device;
            else {
              const f = next.outputs?.followers.find((x) => x.device === a.output);
              if (!f) this.bad(`${a.output} is not a follower`);
              else f.device = a.device;
            }
          }
          this.validateOutputs(next);
          cfg.device = next.device;
          if (next.outputs) cfg.outputs = next.outputs;
        });
      case "set_follower": {
        const given = (params ?? {}) as { device?: unknown; remove?: unknown; enabled?: unknown; trim_ms?: unknown; volume_db?: unknown; follow_volume?: unknown; output_channels?: unknown; chain_patch?: unknown };
        for (const k of ["remove", "enabled", "trim_ms", "volume_db", "follow_volume"] as const) {
          if (k in given && given[k] === null) this.bad(`invalid type: null, expected ${k === "remove" || k === "enabled" || k === "follow_volume" ? "a boolean" : "f64"}`);
        }
        const device = String(given.device ?? "");
        const followers = clone(cfg.outputs.followers);
        const at = followers.findIndex((f) => f.device === device);
        if (given.remove === true) {
          if (at < 0) this.bad(`${device} is not a follower`);
          followers.splice(at, 1);
        } else {
          const i = at >= 0 ? at : followers.push({ device, enabled: true, trim_ms: 0, volume_db: 0, follow_volume: false }) - 1;
          const f = followers[i];
          if (typeof given.enabled === "boolean") f.enabled = given.enabled;
          if (typeof given.trim_ms === "number") f.trim_ms = given.trim_ms;
          if (typeof given.volume_db === "number") f.volume_db = given.volume_db;
          if (Array.isArray(given.output_channels)) {
            const [l, r] = given.output_channels as [number, number];
            if (l === r) this.bad("output_channels: left and right need two different channels");
            if (l === 0 && r === 1) delete f.output_channels;
            else f.output_channels = [l, r];
          }
          if (typeof given.follow_volume === "boolean") f.follow_volume = given.follow_volume;
          if ("chain_patch" in given) {
            const p = given.chain_patch;
            if (p === null || (typeof p === "object" && Object.keys(p as object).length === 0)) delete f.chain_patch;
            else if (typeof p === "object" && !Array.isArray(p)) f.chain_patch = p as Record<string, unknown>;
            else this.bad("outputs.followers[0].chain_patch must be a JSON object (a merge patch on chain A)");
          }
        }
        this.validateOutputs({ ...cfg, outputs: { followers } });
        cfg.outputs = { followers };
        this.syncFollowers();
        this.emitConfig();
        return this.currentStatus().outputs;
      }
      case "set_dsp_enabled":
        return mutate(() => {
          cfg.dsp_enabled = !!p.enabled;
        });
      case "set_ab": {
        const notes: string[] = [];
        mutate(() => {
          if (params === undefined || params === null) {
            cfg.ab = null;
            this.abSide = "a";
            return;
          }
          this.abOvers = { a: 0, b: 0 };
          this.abBlind = false;
          const { ab: next, notes: abNotes } = normalizeAbWithChainA(params, cfg.chain);
          this.validateChain(chainB(next, cfg.chain));
          this.admitCpu({ ...cfg, ab: next });
          notes.push(...abNotes);
          cfg.ab = next;
        });
        return { ...(this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null }), ...(notes.length ? { notes } : {}) };
      }
      case "ab_measure": {
        if (!cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        if (p.cancel && p.accept) throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab_measure: cancel and accept exclude each other");
        if (p.cancel) {
          if (this.abMeasure) this.abMeasureEnd(null);
          this.emitStatus();
          return this.status().ab;
        }
        if (p.accept) {
          const m = this.abMeasure;
          if (!m) throw new DaemonError(ErrorCode.BAD_STATE, "no A/B level measurement is running");
          if (m.offset === null) throw new DaemonError(ErrorCode.BAD_STATE, "nothing measured yet: play some music first");
          this.abMeasureLock(m.offset, m.seconds);
          return this.status().ab;
        }
        if (this.abBlind) throw new DaemonError(ErrorCode.BAD_STATE, "a blind test is running: the level is locked");
        const max = p.max_seconds === undefined ? 60 : Number(p.max_seconds);
        if (!Number.isFinite(max) || max < 10 || max > 300) throw new DaemonError(ErrorCode.INVALID_PARAMS, "ab_measure: max_seconds must be 10 to 300");
        this.abMeasureStart(max);
        this.emitStatus();
        return this.status().ab;
      }
      case "ab_blind": {
        if (p.enabled && !cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        if (p.enabled && this.abMeasure) this.abMeasureEnd(null);
        this.abBlind = !!p.enabled && !!cfg.ab;
        this.emitStatus();
        return this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null };
      }
      case "ab_select": {
        if (!cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        this.abSide = p.side === "b" ? "b" : "a";
        this.abOvers = { a: 0, b: 0 };
        this.emitStatus();
        return this.status().ab;
      }
      case "list_streams":
        return clone(this.visibleStreams());
      case "set_stream_volume":
        if (this.legacyStreamVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
        return this.setStreamVolume(params as SetStreamVolumeParams);
      case "route": {
        const target = p.target as { node: number } | { app: string };
        const sink = p.sink as SinkChoice;
        this.streams = this.streams.map((s) => {
          const hit = "node" in target ? s.node === target.node : s.app_name?.toLowerCase() === target.app.toLowerCase();
          return hit ? { ...s, sink: sink === "default" ? (cfg.routing.mode === "system" ? "dsp" : null) : sink } : s;
        });
        this.emit({ event: "streams", data: this.visibleStreams() });
        this.emitStatus();
        return null;
      }
      case "set_routing_mode":
        return mutate(() => {
          cfg.routing = clone(params as EngineConfig["routing"]);
          this.streams = this.streams.map((s) => {
            if (cfg.routing.mode === "system") return { ...s, sink: s.sink === "direct" ? "direct" : "dsp" };
            const rule = cfg.routing.rules.find((r) => r.app.toLowerCase() === (s.app_name ?? "").toLowerCase());
            return { ...s, sink: rule ? (rule.sink === "default" ? null : rule.sink) : s.sink === "direct" ? "direct" : null };
          });
          this.emit({ event: "streams", data: this.visibleStreams() });
        });
      case "now_playing":
        return clone(this.nowPlaying);
      case "self_test": {
        if (this.released) throw new DaemonError(ErrorCode.BAD_STATE, "the device is released");
        const r: SelfTestResult = {
          passed: true,
          frames: 96000,
          rate: 44100,
          format: cfg.formats[0] ?? "s32",
          expected_hash: "9f2c41ad07e3b5d1",
          actual_hash: "9f2c41ad07e3b5d1",
          detail: "96000 frames matched",
        };
        return new Promise((res) => setTimeout(() => res(r), 1200));
      }
      case "release_device":
        this.released = true;
        this.emitStatus();
        return null;
      case "acquire_device":
        this.released = false;
        // The followers reopen and lock again.
        for (const d of this.followerSince.keys()) this.followerSince.set(d, this.followerClock());
        this.emitStatus();
        return null;
      case "subscribe":
        return null;
      case "shutdown":
        this.running = false;
        for (const l of this.connListeners) l(false);
        return null;
      case "set_volume_guarded":
      case "set_volume": {
        const given = params as SetVolumeParams | SetVolumeGuardedParams;
        // A guarded write changes only the fields it carries.
        const v = {
          volume_db: given.volume_db ?? this.volume.volume_db,
          balance_db: given.balance_db ?? this.volume.balance_db,
          muted: given.muted ?? this.volume.muted,
        };
        if (method === "set_volume_guarded") {
          // A daemon that predates guarded writes does not know the method.
          if (this.legacyVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
          const g = given as SetVolumeGuardedParams;
          if (g.if_instance !== this.instance) {
            throw new DaemonError(ErrorCode.STALE_INSTANCE, `this volume change was made for engine instance "${g.if_instance}", which has since restarted`);
          }
          if (g.if_revision !== this.revision) {
            throw new DaemonError(ErrorCode.STALE_REVISION, `the volume changed since revision ${g.if_revision} (now ${this.revision})`);
          }
        }
        if (!(v.volume_db >= VOLUME_MIN_DB && v.volume_db <= VOLUME_MAX_DB)) this.bad(`volume_db must be within ${VOLUME_MIN_DB}..=${VOLUME_MAX_DB} dB`);
        if (!(Math.abs(v.balance_db) <= BALANCE_MAX_DB)) this.bad(`balance_db must be within ±${BALANCE_MAX_DB} dB`);
        this.levelChange(() => {
          this.volume = { ...this.volume, volume_db: Math.max(this.volume.min_db, Math.min(this.volume.max_db, v.volume_db)), balance_db: v.balance_db, muted: v.muted };
        });
        cfg.volume = { ...cfg.volume, volume_db: this.volume.volume_db, balance_db: v.balance_db, muted: v.muted };
        this.emitConfig();
        return this.volumeStatus();
      }
      case "get_hardware_volume":
      case "set_hardware_volume": {
        const card = (d: string) => /CARD=([^,]+)/.exec(d)?.[1] ?? d;
        const outputs = [cfg.device, ...cfg.outputs.followers.map((f) => f.device)];
        const groups: string[][] = [];
        for (const o of outputs) {
          const g = groups.find((x) => card(x[0]) === card(o));
          if (g) {
            if (!g.includes(o)) g.push(o);
          } else groups.push([o]);
        }
        const entry = (g: string[]): HardwareVolume => ({ device: g[0], outputs: g, available: true, control: "PCM", level_db: this.hwLevels.get(card(g[0])) ?? -20, min_db: -100, max_db: 0 });
        if (method === "get_hardware_volume") return groups.map(entry);
        const q = params as { device: string; level_db: number };
        const g = groups.find((x) => x.includes(q.device));
        if (!g) this.bad(`${JSON.stringify(q.device)} is not one of Audivane's outputs.`);
        if (!Number.isFinite(q.level_db)) this.bad("level_db must be a number of dB");
        this.hwLevels.set(card(g[0]), Math.floor(Math.max(-100, Math.min(0, q.level_db)) * 2) / 2);
        return entry(g);
      }
      case "list_presets":
        return this.listPresets();
      case "get_preset": {
        const part = this.presetPart(p.part);
        const pr = this.presets.get(presetKey(part, this.presetName(p.name)));
        if (!pr) this.bad(`no preset named "${String(p.name)}"`);
        const { modified_unix: _, ...preset } = pr;
        return clone(preset);
      }
      case "save_preset": {
        const part = this.presetPart(p.part);
        const name = this.presetName(p.name);
        const key = presetKey(part, name);
        if (this.presets.has(key) && !p.overwrite) this.conflict(`a preset named "${name}" already exists; pass overwrite to replace it`);
        let parts: PresetPart[] | undefined;
        if (!part && Array.isArray(p.parts)) {
          parts = PRESET_PARTS.filter((x) => (p.parts as unknown[]).includes(x));
          if (!parts.length) this.bad("a preset must hold at least one part");
          if (parts.length === PRESET_PARTS.length) parts = undefined;
        }
        // Chain A is stored as it is (the EQ keeps its own name), like the daemon.
        const pr: MockPreset = { version: 1, name, ...(part ? { part } : {}), ...(parts ? { parts } : {}), chain: clone(cfg.chain), modified_unix: Math.floor(Date.now() / 1000) };
        this.presets.set(key, pr);
        this.setActiveName(part, name);
        this.emitPresets();
        this.emitConfig();
        return this.info(pr);
      }
      case "load_preset": {
        const part = this.presetPart(p.part);
        const pr = this.presets.get(presetKey(part, this.presetName(p.name)));
        if (!pr) this.bad(`no preset named "${String(p.name)}"`);
        return mutate(() => {
          cfg.chain = applyPreset(cfg.chain, pr);
          this.setActiveName(part, pr.name);
          // A global preset replaces its parts: their pages' names go, like the daemon.
          if (!part) for (const covered of presetCovers(pr)) this.setActiveName(covered, null);
        });
      }
      case "blank_preset": {
        const part = this.presetPart(p.part);
        if (!part) this.bad("blank_preset needs a part");
        return mutate(() => {
          cfg.chain = applyPreset(cfg.chain, { version: 1, name: "", part, chain: defaultChain(emptyEq()) });
          this.setActiveName(part, null);
        });
      }
      case "delete_preset": {
        const part = this.presetPart(p.part);
        const name = this.presetName(p.name);
        if (!this.presets.delete(presetKey(part, name))) this.bad(`no preset named "${name}"`);
        if (this.activeName(part) === name) this.setActiveName(part, null);
        this.emitPresets();
        this.emitConfig();
        return null;
      }
      case "rename_preset": {
        const part = this.presetPart(p.part);
        const from = this.presetName(p.from);
        const to = this.presetName(p.to);
        const pr = this.presets.get(presetKey(part, from));
        if (!pr) this.bad(`no preset named "${from}"`);
        if (from !== to && this.presets.has(presetKey(part, to))) this.conflict(`a preset named "${to}" already exists`);
        this.presets.delete(presetKey(part, from));
        const next = { ...pr, name: to, modified_unix: Math.floor(Date.now() / 1000) };
        this.presets.set(presetKey(part, to), next);
        if (this.activeName(part) === from) this.setActiveName(part, to);
        this.emitPresets();
        this.emitConfig();
        return this.info(next);
      }
      case "import_apo": {
        const name = this.presetName(p.name);
        let parsed;
        try {
          parsed = parseApo(String(p.text), name);
        } catch (e) {
          this.bad(e instanceof Error ? e.message : "could not read the file");
        }
        if (parsed.profile.bands.length === 0) this.bad("cannot parse the EQ text: no filters found");
        if (!parsed.profile.name) parsed.profile.name = name;
        // An EQ preset: loading it touches nothing else. Not loaded; an existing name is replaced.
        const pr: MockPreset = { version: 1, name, part: "eq", chain: defaultChain(parsed.profile), modified_unix: Math.floor(Date.now() / 1000) };
        this.presets.set(presetKey("eq", name), pr);
        this.emitPresets();
        return this.info(pr);
      }
      case "list_devices":
        return this.listDevices();
      case "resolve_design": {
        const name = (p ?? {}).preset;
        const design = typeof name === "string" ? catalogueDesign(name) : null;
        if (!design) this.bad(`unknown filter preset ${String(name)}`);
        return design;
      }
      case "check_design": {
        const req = (p ?? {}) as { design?: FilterDesign; target?: RateTarget; source_rate?: number };
        if (!req.design) this.bad("check_design needs a design");
        const a = this.config.chain.upsampler;
        const target = req.target ?? a.target;
        if (target !== "off" && "ratio" in target && !(target.ratio >= 1 && target.ratio <= 64)) {
          return { errors: [{ path: "target", message: `ratio must be between 1 and 64 (got ${target.ratio})` }], plans: [], notes: [] };
        }
        const rates = req.source_rate !== undefined ? [req.source_rate] : this.config.rate.allowed_rates;
        return mockCheckDesign(req.design, this.checkContext({ ...a, target }, rates));
      }
      case "conv_response": {
        const q = (params ?? {}) as { side?: "a" | "b"; device?: string };
        const side = q.side ?? "a";
        const device = q.device && q.device !== cfg.device ? q.device : null;
        if (side === "b" && device) this.bad("A/B side B is the master's; a follower has no side B");
        let conv = convList(cfg.chain);
        if (side === "b") {
          if (!cfg.ab) this.bad("A/B is not configured");
          conv = convList(cfg.ab!.chain_b ?? cfg.chain);
        } else if (device) {
          const f = (cfg.outputs?.followers ?? []).find((x) => x.device === device);
          if (!f) this.bad(`no follower "${device}"`);
          const own = (f!.chain_patch as { convolution?: ConvolutionConfig[] } | undefined)?.convolution;
          conv = own ?? conv.filter((c) => !c.calibration);
        }
        const channels = (path: string) => IR_FACTS[path.split("/").pop() ?? ""]?.channels ?? 2;
        return mockConvResponse(conv, this.graphRate(), side, device, channels);
      }
      case "upsampler_response": {
        const req = (params ?? {}) as { config?: UpsamplerConfig | null; source_rate?: number | null; window?: ResponseWindowRequest | null };
        const upCfg = req.config ?? this.chainOn().upsampler;
        const srcRate = req.source_rate ?? this.graphRate();
        const res = this.buildUpsamplerResponse(upCfg, srcRate);
        if (this.legacyRatio) delete (res as Partial<UpsamplerResponse>).rate_ratio;
        const w = req.window;
        if (w) {
          // Like the daemon: up to the grid's Nyquist (source x up).
          const nyqOut = (res.source_rate * (res.rate_ratio?.up ?? res.ratio)) / 2;
          if (!Number.isFinite(w.f_lo_hz) || !Number.isFinite(w.f_hi_hz)) this.bad("window frequencies must be finite");
          if (w.f_lo_hz < 0 || w.f_hi_hz > nyqOut) this.bad(`window must lie within 0 .. ${nyqOut} Hz`);
          if (w.f_lo_hz >= w.f_hi_hz) this.bad("window needs f_lo_hz < f_hi_hz");
          const n = Math.max(2, Math.min(4096, Math.round(w.points)));
          const freqs_hz = Array.from({ length: n }, (_, i) => (i === n - 1 ? w.f_hi_hz : w.f_lo_hz + ((w.f_hi_hz - w.f_lo_hz) * i) / (n - 1)));
          const mag = this.mockMagnitude(upCfg, srcRate);
          res.window = { f_lo_hz: w.f_lo_hz, f_hi_hz: w.f_hi_hz, freqs_hz, magnitude_db: freqs_hz.map(mag) };
        }
        return res;
      }
      default:
        throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
    }
  },
} satisfies ThisType<MockDaemon>;

export type HandleSlice = typeof handleMethods;

// The call dispatcher: one switch over the protocol's methods. The methods
// that throw through `bad` carry `this: MockDaemon`: TypeScript drops
// `never`-call narrowing when `this` comes from ThisType.

import { DEVICES, IR_DIR, IR_FACTS, clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { MOCK_CIRCUIT_PRESETS, MOCK_HARMONICS_PRESETS, MOCK_HARMONICS_SYSTEMS, mockHarmonicsReadout, mockHarmonicsSpectrum } from "./mockHarmonics";
import { catalogueDesign } from "./mockCatalogue";
import { checkDesign as mockCheckDesign } from "./mockDesignCheck";
import { convList, convSafety, normalizeEq } from "../../lib/chain";
import { defaultHarmonics } from "../../lib/effects";
import { mockFollowerLimit } from "./cpuBudget";
import { calibrationShortfall, DEFAULT_MAX_FOLLOWERS, liveFollowers } from "../../lib/device/followers";
import { mockConvResponse } from "./mockConvResponse";
import { mockHarmonicsLive } from "./mockHarmonicsLive";
import { normalizeRatePolicy } from "../../lib/device/rates";
import { MAX_STAGE_OVERLAP_FRAMES, MIN_STAGE_OVERLAP_FRAMES, validStageOverlapFrames } from "../../lib/harmonics/stageOverlap";
import { MAX_QUANTUM, MIN_QUANTUM, validQuantum } from "../../lib/device/bufferSize";
import { normalizeTilt } from "../../lib/eq/tilt";
import { isDefaultPair } from "../../lib/device/outputChannels";
import { type ConvolutionConfig, type HardwareVolume, type SelfTestResult, BALANCE_MAX_DB, VOLUME_MAX_DB, VOLUME_MIN_DB } from "../types";
import { capsFor, normalizeAbWithChainA, normalizeDcBlock } from "./model";
import type { MockDaemon } from "./daemon";
import { mockFitSources } from "./harmonicsFit";
import type { Call } from "../generated/Call";

export const handleMethods = {
  handle(this: MockDaemon, call: Call): unknown {
    if (!this.running) throw new DaemonError(ErrorCode.DISCONNECTED, "the engine is not running");
    const { method } = call;
    const cfg = this.config;
    const mutate = (fn: () => void) => {
      fn();
      this.normalizeB();
      // A measurement is of one pair: a change to either side ends it (a level or label change does not).
      if (this.abMeasure && this.abMeasure.pair !== this.abPair()) this.abMeasureEnd("cancelled: the compared chains changed");
      this.emitConfig();
      return null;
    };
    switch (call.method) {
      case "status":
        return this.status();
      case "get_config":
        return clone(cfg);
      case "set_config":
        return mutate(() => {
          const next = clone(call.params);
          if (!validQuantum(next.quantum)) this.bad(`quantum must be a power of two between ${MIN_QUANTUM} and ${MAX_QUANTUM} (got ${next.quantum})`);
          const overlap = next.stage_overlap_frames ?? 0;
          if (overlap === 0) delete next.stage_overlap_frames;
          else if (!validStageOverlapFrames(overlap)) {
            this.bad(`stage_overlap_frames must be 0 or between ${MIN_STAGE_OVERLAP_FRAMES} and ${MAX_STAGE_OVERLAP_FRAMES} (got ${overlap})`);
          }
          if (next.formats.length === 0) this.bad("formats must not be empty");
          if (next.output_channels) this.validateOutputChannels(next.output_channels, "output_channels");
          if (isDefaultPair(next.output_channels)) delete next.output_channels;
          if (next.convolution_safety) this.validateConvolutionSafety(next.convolution_safety);
          if (next.active_preset != null) this.presetName(next.active_preset);
          for (const name of Object.values(next.active_part_presets ?? {})) this.presetName(name);
          this.validateRouting(next.routing);
          this.validateVarispeed(next.varispeed);
          if (next.chain.crossfeed) next.chain.crossfeed = this.crossfeedAsStored(next.chain.crossfeed);
          if (next.chain.dc_block !== undefined) next.chain.dc_block = normalizeDcBlock(next.chain.dc_block);
          if (next.chain.eq) next.chain.eq = normalizeEq(next.chain.eq);
          if (next.chain.eq?.tilt) next.chain.eq.tilt = normalizeTilt(next.chain.eq.tilt);
          if (next.chain.eq?.tilt_high) next.chain.eq.tilt_high = normalizeTilt(next.chain.eq.tilt_high);
          if (next.ab) {
            next.ab = normalizeAbWithChainA(next.ab, next.chain).ab;
          }
          // Like the daemon's `normalize_rates` + `validate`.
          this.validateRate(next.rate);
          next.rate = normalizeRatePolicy(next.rate);
          this.validateChain(next.chain, next.rate.allowed_rates);
          if (next.ab) this.validateAb(next.ab, next.chain, next.rate.allowed_rates);
          next.outputs = { ...next.outputs, followers: next.outputs?.followers ?? [], keep_dac_awake: next.outputs?.keep_dac_awake ?? false };
          if (this.legacyFollowers) Reflect.deleteProperty(next.outputs, "max_followers");
          else if (next.outputs.max_followers === undefined) next.outputs.max_followers = DEFAULT_MAX_FOLLOWERS;
          this.validateOutputs(next);
          this.admitCpu(next);
          this.assignOutputIds(next.outputs.followers);
          // A full write can carry stale enable flags, including for devices returning now.
          const parked = new Set(cfg.outputs.followers.slice(cfg.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS).map((f) => f.output_id));
          next.outputs.followers.forEach((f, i) => {
            if (i >= next.outputs.max_followers || (f.output_id && parked.has(f.output_id))) f.enabled = false;
          });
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
          const rawEq = clone(call.params);
          const eq = rawEq ? normalizeEq(rawEq) : null;
          if (eq?.tilt) eq.tilt = normalizeTilt(eq.tilt);
          if (eq?.tilt_high) eq.tilt_high = normalizeTilt(eq.tilt_high);
          const chain = { ...cfg.chain, eq };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_convolution":
        return mutate(() => {
          // Legacy callers can still send a single item or null.
          const v: ConvolutionConfig[] | ConvolutionConfig | null = clone(call.params);
          const list = (v === null ? [] : Array.isArray(v) ? v : [v]).filter((c) => !c.calibration);
          // As the daemon: the room calibration's item stays in place.
          const kept = convList(cfg.chain).filter((c) => c.calibration);
          const convolution = [...list, ...(cfg.calibration ? kept : [])];
          this.validateConvolution(convolution);
          cfg.chain.convolution = convolution;
        });
      case "bundle_load":
        return mutate(() => {
          const path = call.params?.path ?? "";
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
          const p = call.params ?? { device: null, gain_db: null };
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
          const on = Boolean(call.params?.on);
          const limit = cfg.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS;
          const short = on ? calibrationShortfall(cfg, limit) : null;
          if (short) {
            this.bad(`bundle_enable: Raise Maximum extra outputs to at least ${short.needed} (currently ${limit}) before turning on room calibration “${short.label}”. It plays on ${short.device}, which is parked.`);
          }
          // As the daemon: each follower keeps its own enabled flag. Off,
          // its calibrated followers are muted at runtime instead (status).
          c.enabled = on;
          // As the daemon: off, the placed copies are disabled; on, they play.
          cfg.chain.convolution = convList(cfg.chain).map((x) => (x.calibration ? { ...x, enabled: on } : x));
        });
        return this.calibrationStatus();
      case "bundle_show":
        return this.calibrationStatus();
      case "set_convolution_safety":
        return mutate(() => {
          const safety = { ...convSafety(null), ...call.params };
          this.validateConvolutionSafety(safety);
          cfg.convolution_safety = safety;
        });
      case "set_upsampler":
        return mutate(() => {
          const next = { ...cfg.chain, upsampler: clone(call.params) };
          this.validateChain(next);
          this.admitCpu({ ...cfg, chain: next, ab: cfg.ab ? normalizeAbWithChainA(cfg.ab, next).ab : null });
          cfg.chain = next;
        });
      case "set_dc_block":
        return mutate(() => {
          const next = normalizeDcBlock(call.params);
          const chain = { ...cfg.chain, dc_block: next };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_crossfeed":
        return mutate(() => {
          const chain = { ...cfg.chain, crossfeed: call.params === null ? null : this.crossfeedAsStored(clone(call.params)) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_varispeed": {
        const given = call.params ?? {};
        for (const k of ["enabled", "speed", "ramp_ms", "keep_pitch"] as const) {
          if (k in given && given[k] === null) this.bad(`invalid type: null, expected ${k === "enabled" || k === "keep_pitch" ? "a boolean" : "f64"}`);
        }
        const next = { ...cfg.varispeed, ...given };
        this.validateVarispeed(next);
        if (next.enabled && next.keep_pitch) this.checkKeepPitch(this.graphRate());
        this.validateOutputs({ ...cfg, varispeed: next });
        cfg.varispeed = next;
        this.emitConfig();
        return this.currentStatus().varispeed;
      }
      case "set_pitch":
        return mutate(() => {
          const chain = { ...cfg.chain, pitch: { ...{ enabled: true, cents: 0, quality: "high" as const }, ...clone(call.params) } };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_harmonics":
        return mutate(() => {
          const chain = { ...cfg.chain, harmonics: clone(call.params) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_presets":
        return clone(MOCK_HARMONICS_PRESETS);
      case "harmonics_systems":
        return clone(MOCK_HARMONICS_SYSTEMS);
      case "harmonics_circuit_presets":
        return clone(MOCK_CIRCUIT_PRESETS);
      case "harmonics_stock_curve_gain": {
        const { config, device_id } = call.params;
        const device = config.devices.find(({ id }) => id === device_id);
        const curve = device?.kind === "amplifier" ? device.approximation?.layers[0] : undefined;
        if (curve?.kind !== "chebyshev") this.bad("the approximation must have one Chebyshev curve");
        return -curve.drive_db;
      }
      case "harmonics_fit_sources":
        return mockFitSources(call.params.config);
      case "harmonics_fit_start":
        return this.harmonicsFits.start(call.params.config, call.params.device_id);
      case "harmonics_fit_poll":
        return this.harmonicsFits.poll(call.params.job);
      case "harmonics_fit_cancel":
        return this.harmonicsFits.cancel(call.params.job);
      case "harmonics_fit_apply":
        return mutate(() => {
          const harmonics = this.harmonicsFits.apply(cfg.chain.harmonics, call.params.job);
          const chain = { ...cfg.chain, harmonics };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "harmonics_readout": {
        const q = call.params ?? {};
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        return mockHarmonicsReadout(h, rate, !!q.sweep, q.sweep_freq_hz, q.sweep_level_dbfs);
      }
      case "harmonics_spectrum": {
        const q = call.params;
        if (q.config) this.validateChain({ ...cfg.chain, harmonics: q.config });
        const h = q.config ?? cfg.chain.harmonics ?? { ...defaultHarmonics(), enabled: false };
        const rate = this.status().output_rate || 96000;
        const out = cfg.chain.output;
        const spectrum = mockHarmonicsSpectrum(h, rate, q.freq_hz, q.level_dbfs, q.traces ?? [], { bits: out.bits, dither: out.dither });
        // Zoomed: no bins kept, so the plotted points stand.
        if (q.range_hz) return { rate_hz: spectrum.rate_hz, freq_hz: spectrum.freq_hz, bin_hz: spectrum.bin_hz, first_bin: 1, lines: spectrum.lines.map(() => null) };
        return spectrum;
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
          const chain = { ...cfg.chain, limiter: clone(call.params) };
          this.validateChain(chain);
          if (chain.limiter?.mode !== cfg.chain.limiter?.mode) this.limHeadroom = 0;
          cfg.chain = chain;
        });
      case "meters":
        return this.meters();
      case "set_output":
        return mutate(() => {
          const chain = { ...cfg.chain, output: clone(call.params) };
          this.validateChain(chain);
          cfg.chain = chain;
        });
      case "set_formats":
        return mutate(() => {
          const formats = clone(call.params);
          if (!Array.isArray(formats) || formats.length === 0) this.bad("formats must not be empty");
          cfg.formats = formats;
        });
      case "set_keep_dac_awake":
        return mutate(() => {
          cfg.outputs.keep_dac_awake = !!call.params.enabled;
        });
      case "set_rate":
        return mutate(() => {
          const rate = clone(call.params);
          this.validateRate(rate);
          // Like serde: a missing field is the default, an unknown one an error.
          rate.bypass_resampler ??= "engine";
          if (rate.bypass_resampler !== "engine" && rate.bypass_resampler !== "pipewire") {
            this.bad(`unknown variant \`${String(rate.bypass_resampler)}\`, expected \`engine\` or \`pipewire\``);
          }
          const next = normalizeRatePolicy(rate);
          // Like the daemon's `edit`: the whole config is validated, and the
          // upsampler's fractional limits depend on the allowed rates.
          this.validateChain(cfg.chain, next.allowed_rates);
          if (cfg.ab) this.validateAb(cfg.ab, cfg.chain, next.allowed_rates);
          cfg.rate = next;
        });
      case "set_device":
        return mutate(() => {
          const device = call.params?.device ?? "";
          if (device !== "" && !device.startsWith("hw:")) this.bad(`device must be an ALSA hw: device (got "${device}")`);
          const pair = call.params?.output_channels;
          const next = device || DEVICES[0].id;
          if (pair !== undefined) {
            this.validateOutputChannels(pair, "output_channels");
            const max = capsFor(next)?.channels_max ?? 0;
            const [l, r] = pair;
            if (max && Math.max(l, r) >= max) this.bad(`output_channels [${l}, ${r}]: device '${next}' has ${max} channels (0 to ${max - 1})`);
          }
          this.validateOutputs({ ...cfg, device: next });
          if (pair !== undefined || next !== cfg.device) {
            if (isDefaultPair(pair)) delete cfg.output_channels;
            else cfg.output_channels = pair;
          }
          cfg.device = next;
        });
      case "assign_devices":
        return mutate(() => {
          const list = call.params?.assignments ?? [];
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
      case "get_follower_limit":
        if (this.legacyFollowers) break;
        return mockFollowerLimit(cfg);
      case "set_max_followers": {
        if (this.legacyFollowers) break;
        const limit = call.params?.max_followers;
        const outputs = { ...cfg.outputs, max_followers: limit };
        this.validateOutputs({ ...cfg, outputs });
        for (const f of outputs.followers.slice(limit)) f.enabled = false;
        cfg.outputs = outputs;
        this.syncFollowers();
        this.emitConfig();
        return mockFollowerLimit(cfg);
      }
      case "set_follower": {
        const given = call.params;
        for (const k of ["remove", "enabled", "trim_ms", "volume_db", "follow_volume", "period_ms"] as const) {
          if (k in given && given[k] === null) this.bad(`invalid type: null, expected ${k === "remove" || k === "enabled" || k === "follow_volume" ? "a boolean" : "f64"}`);
        }
        const device = given.device;
        const pair = given.output_channels;
        if (pair !== undefined) this.validateOutputChannels(pair, "output_channels");
        const followers = clone(cfg.outputs.followers);
        const at = followers.findIndex((f) => f.device === device);
        // Like the daemon: a guarded edit or removal applies only to that follower, and never creates one.
        const ifOutputId = (given as { if_output_id?: string }).if_output_id;
        if (ifOutputId !== undefined && !this.legacyFollowers && (at < 0 || followers[at].output_id !== ifOutputId)) {
          throw new DaemonError(ErrorCode.STALE_REVISION, `${device} is no longer output ${ifOutputId}`);
        }
        if (given.remove === true) {
          if (at < 0) this.bad(`${device} is not a follower`);
          followers.splice(at, 1);
        } else {
          const limit = cfg.outputs.max_followers ?? DEFAULT_MAX_FOLLOWERS;
          if (at < 0 && followers.length >= limit) this.bad("Raise Maximum extra outputs in Device > Advanced to add a device.");
          if (at >= limit && given.enabled) this.bad("This device is parked. Raise Maximum extra outputs in Device > Advanced first.");
          const i = at >= 0 ? at : followers.push(this.newFollower(device)) - 1;
          const f = followers[i];
          const followedBefore = f.follow_volume;
          if (typeof given.enabled === "boolean") f.enabled = given.enabled;
          if (typeof given.trim_ms === "number") f.trim_ms = given.trim_ms;
          if (typeof given.volume_db === "number") f.volume_db = given.volume_db;
          if (pair !== undefined) {
            if (isDefaultPair(pair)) delete f.output_channels;
            else f.output_channels = pair;
          }
          if (given.period_ms === 0) delete f.period_ms;
          else if (given.period_ms !== undefined) f.period_ms = given.period_ms;
          if (typeof given.follow_volume === "boolean") f.follow_volume = given.follow_volume;
          // Like the daemon: the reference is the main volume when the level was set or following began.
          if (!f.follow_volume) delete f.follow_ref_db;
          else if (typeof given.volume_db === "number" || !followedBefore) f.follow_ref_db = this.volume.volume_db;
          if ("chain_patch" in given) {
            const p = given.chain_patch;
            if (p === null || (typeof p === "object" && Object.keys(p as object).length === 0)) delete f.chain_patch;
            else if (typeof p === "object" && !Array.isArray(p)) f.chain_patch = p;
            else this.bad("outputs.followers[0].chain_patch must be a JSON object (a merge patch on chain A)");
            // A raw patch replaces any own EQ: its EQ merges again.
            if (!this.legacyFollowers) f.replace_eq = false;
          }
        }
        const outputs = { ...cfg.outputs, followers, keep_dac_awake: cfg.outputs?.keep_dac_awake ?? false };
        this.validateOutputs({ ...cfg, outputs });
        cfg.outputs = outputs;
        this.syncFollowers();
        this.emitConfig();
        return this.currentStatus().outputs;
      }
      case "get_output_eq":
        if (this.legacyFollowers) break;
        return this.outputEqState();
      case "set_output_eq":
        if (this.legacyFollowers) break;
        this.setOutputEq(call.params);
        this.emitConfig();
        return this.outputEqState();
      case "set_dsp_enabled":
        return mutate(() => {
          cfg.dsp_enabled = !!call.params.enabled;
        });
      case "set_ab": {
        const notes: string[] = [];
        mutate(() => {
          if (call.params == null) {
            cfg.ab = null;
            this.abSide = "a";
            return;
          }
          const { ab: next, notes: abNotes } = normalizeAbWithChainA(call.params, cfg.chain);
          this.validateAb(next, cfg.chain);
          this.admitCpu({ ...cfg, ab: next });
          this.abOvers = { a: 0, b: 0 };
          this.abBlind = false;
          notes.push(...abNotes);
          cfg.ab = next;
        });
        return { ...(this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null }), ...(notes.length ? { notes } : {}) };
      }
      case "ab_measure": {
        const p = call.params;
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
        if (call.params.enabled && !cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        if (call.params.enabled && this.abMeasure) this.abMeasureEnd(null);
        this.abBlind = !!call.params.enabled && !!cfg.ab;
        this.emitStatus();
        return this.status().ab ?? { enabled: false, current: "a", blind: false, offset_db: 0, error: null };
      }
      case "ab_select": {
        const { side, crossfade_ms } = call.params;
        if (!(Number.isFinite(crossfade_ms) && crossfade_ms >= 0 && crossfade_ms <= 5000)) this.bad(`crossfade_ms must be between 0 and 5000 ms (got ${crossfade_ms})`);
        if (!cfg.ab) throw new DaemonError(ErrorCode.INVALID_PARAMS, "A/B is not configured");
        this.abSide = side;
        this.abOvers = { a: 0, b: 0 };
        this.emitStatus();
        return this.status().ab;
      }
      case "list_streams":
        return clone(this.visibleStreams());
      case "set_stream_volume":
        if (this.legacyStreamVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
        return this.setStreamVolume(call.params);
      case "route": {
        const { target, sink } = call.params;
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
          this.validateRouting(call.params);
          cfg.routing = clone(call.params);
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
      case "play_windows_input":
        return null;
      case "subscribe":
        return null;
      case "shutdown":
        this.running = false;
        for (const l of this.connListeners) l(false);
        return null;
      case "set_volume_guarded":
      case "set_volume": {
        const given = call.params;
        // A guarded write changes only the fields it carries.
        const v = {
          volume_db: given.volume_db ?? this.volume.volume_db,
          balance_db: given.balance_db ?? this.volume.balance_db,
          muted: given.muted ?? this.volume.muted,
        };
        if (call.method === "set_volume_guarded") {
          // A daemon that predates guarded writes does not know the method.
          if (this.legacyVolume) throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
          const g = call.params;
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
      case "set_hardware_volume":
      case "step_hardware_volume": {
        const card = (d: string) => /CARD=([^,]+)/.exec(d)?.[1] ?? d;
        const outputs = [cfg.device, ...liveFollowers(cfg.outputs).map((f) => f.device)];
        const groups: string[][] = [];
        for (const o of outputs) {
          const g = groups.find((x) => card(x[0]) === card(o));
          if (g) {
            if (!g.includes(o)) g.push(o);
          } else groups.push([o]);
        }
        const entry = (g: string[]): HardwareVolume => ({ device: g[0], outputs: g, card_token: card(g[0]), available: true, control: "PCM", level_db: this.hwLevels.get(card(g[0])) ?? -20, min_db: -100, max_db: 0 });
        if (call.method === "get_hardware_volume") return groups.map(entry);
        const { device, card_token } = call.params;
        const g = groups.find((x) => x.includes(device));
        if (!g) this.bad(`${JSON.stringify(device)} is not one of Audivane's outputs.`);
        if (card_token !== card(g[0])) {
          throw new DaemonError(ErrorCode.BAD_STATE, "This output's DAC changed. Read its current mixer level before adjusting it.");
        }
        const level = call.method === "step_hardware_volume"
          ? (entry(g).level_db ?? -20) + (call.params.up ? 0.5 : -0.5)
          : call.params.level_db;
        if (!Number.isFinite(level)) this.bad("level_db must be a number of dB");
        this.hwLevels.set(card(g[0]), Math.floor(Math.max(-100, Math.min(0, level)) * 2) / 2);
        return entry(g);
      }
      case "list_presets":
        return this.listPresets();
      case "get_preset":
        return this.getPreset(call.params);
      case "save_preset":
        return this.savePreset(call.params);
      case "load_preset": {
        const p = call.params;
        return mutate(() => this.loadPreset(p));
      }
      case "blank_preset": {
        const p = call.params;
        return mutate(() => this.blankPreset(p));
      }
      case "delete_preset":
        return this.deletePreset(call.params);
      case "rename_preset":
        return this.renamePreset(call.params);
      case "import_apo":
        return this.importApo(call.params);
      case "list_devices":
        return this.listDevices();
      case "resolve_design": {
        const name = call.params?.preset;
        const design = typeof name === "string" ? catalogueDesign(name) : null;
        if (!design) this.bad(`unknown filter preset ${String(name)}`);
        return design;
      }
      case "check_design": {
        const req = call.params;
        if (!req?.design) this.bad("check_design needs a design");
        const a = this.config.chain.upsampler;
        const target = req.target ?? a.target;
        if (target !== "off" && "ratio" in target && !(target.ratio >= 1 && target.ratio <= 64)) {
          return { errors: [{ path: "target", message: `ratio must be between 1 and 64 (got ${target.ratio})` }], plans: [], notes: [] };
        }
        const rates = req.source_rate !== undefined ? [req.source_rate] : this.config.rate.allowed_rates;
        return mockCheckDesign(req.design, this.checkContext({ ...a, target }, rates));
      }
      case "conv_response": {
        const q = call.params ?? {};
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
        const req = call.params;
        const upCfg = req?.config ?? this.chainOn().upsampler;
        const srcRate = req?.source_rate ?? this.graphRate();
        const res = this.buildUpsamplerResponse(upCfg, srcRate);
        const w = req?.window;
        if (w) {
          // Like the daemon: up to the grid's Nyquist (source x up).
          const nyqOut = (res.source_rate * res.rate_ratio.up) / 2;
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
      // Room calibration on side B and measurement require the real daemon.
      // Keep the browser's unknown-method reply for these calls.
      case "bundle_ab":
      case "measure_play":
      case "measure_stop":
      case "measure_status":
      case "measure_run":
        break;
      default:
        call satisfies never;
    }
    throw new DaemonError(ErrorCode.INVALID_REQUEST, `unknown method "${method}"`);
  },
} satisfies ThisType<MockDaemon>;

export type HandleSlice = typeof handleMethods;

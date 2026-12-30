// Device assignment and the followers (extra outputs) and their own EQs. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.

import { DEVICES, clone } from "./fixtures";
import { DaemonError, ErrorCode } from "../transport";
import { mockFollowerLimit } from "./cpuBudget";
import { DEFAULT_MAX_FOLLOWERS } from "../../lib/device/followers";
import { isDefaultPair } from "../../lib/device/outputChannels";
import { capsFor, stripLegacyDcBlock } from "./model";
import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const devicesHandleMethods = {
  handleDevices(this: MockDaemon, ctx: HandleContext) {
    const { call, cfg, mutate } = ctx;
    switch (call.method) {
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
            const p = structuredClone(given.chain_patch);
            stripLegacyDcBlock(p);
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
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type DevicesHandleSlice = typeof devicesHandleMethods;

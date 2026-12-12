// Per-device EQ and follower IDs, like the daemon's: every follower carries
// a daemon-issued `output_id` that survives renames and is never reused;
// `get_output_eq` reports each follower's EQ ownership with a revision that
// `set_output_eq` must match. `legacyFollowers` stands in for a daemon that
// predates both (and adds an unmuted follower at 0 dB on its own volume).

import type { MockDaemon } from "./daemon";
import { DaemonError, ErrorCode } from "../transport";
import { mergePatch } from "../../lib/ab/abPatch";
import { normalizeEq } from "../../lib/chain";
import type { EqProfile, FollowerConfig, OutputEqEntry, OutputEqState, SetOutputEqParams } from "../types";
import { clone } from "./fixtures";

export const outputEqMethods = {
  newOutputId(this: MockDaemon): string {
    this.outputSeq += 1;
    return `out-${this.outputSeq}`;
  },

  /** A follower added by `set_follower` with only the fields given. */
  newFollower(this: MockDaemon, device: string): FollowerConfig {
    if (this.legacyFollowers) return { device, enabled: true, trim_ms: 0, volume_db: 0, follow_volume: false } as FollowerConfig;
    // Muted, following the main volume from the main level: no jump when it is turned on.
    const main = this.volume.volume_db;
    return { output_id: this.newOutputId(), replace_eq: false, device, enabled: false, trim_ms: 0, volume_db: main, follow_volume: true, follow_ref_db: main };
  },

  /** IDs for followers without one (an old config, a whole-config write); existing ones are kept. */
  assignOutputIds(this: MockDaemon, followers: FollowerConfig[]) {
    if (this.legacyFollowers) return;
    const seen = new Set<string>();
    for (const f of followers) {
      if (!f.output_id || seen.has(f.output_id)) f.output_id = this.newOutputId();
      seen.add(f.output_id);
      f.replace_eq ??= false;
    }
  },

  outputEqRevision(this: MockDaemon): string {
    return `${this.instance}:${this.configRev}`;
  },

  outputEqState(this: MockDaemon): OutputEqState {
    const main = this.config.chain.eq ?? null;
    const followers = this.config.outputs.followers.map((f): OutputEqEntry => {
      const patch = f.chain_patch as Record<string, unknown> | undefined;
      const base = { output_id: f.output_id ?? "", device: f.device };
      if (!patch || !("eq" in patch)) return { ...base, mode: "inherit", profile: clone(main) };
      const eq = patch.eq as EqProfile | null;
      if (eq === null) return { ...base, mode: "off", profile: null };
      if (f.replace_eq) return { ...base, mode: "own", profile: clone(eq) };
      return { ...base, mode: "custom", profile: (main ? mergePatch(clone(main), eq) : clone(eq)) as EqProfile };
    });
    return { revision: this.outputEqRevision(), followers };
  },

  setOutputEq(this: MockDaemon, p: SetOutputEqParams) {
    if (p.revision !== this.outputEqRevision()) throw new DaemonError(ErrorCode.STALE_REVISION, "the outputs changed since this revision; read them again");
    const followers = clone(this.config.outputs.followers);
    const f = followers.find((x) => x.output_id === p.output_id) ?? this.bad(`no output "${p.output_id}"`);
    const patch: Record<string, unknown> = { ...((f.chain_patch as Record<string, unknown> | undefined) ?? {}) };
    switch (p.mode) {
      case "inherit":
        delete patch.eq;
        f.replace_eq = false;
        break;
      case "off":
        patch.eq = null;
        f.replace_eq = false;
        break;
      case "own": {
        const profile = p.profile ?? this.bad("own needs a whole EQ profile");
        const eq = normalizeEq(clone(profile));
        this.validateChain({ ...this.config.chain, eq });
        patch.eq = eq;
        f.replace_eq = true;
        break;
      }
      case "custom":
        this.bad("custom cannot be set: choose inherit, off or own");
    }
    if (Object.keys(patch).length === 0) delete f.chain_patch;
    else f.chain_patch = patch;
    this.config.outputs = { ...this.config.outputs, followers };
  },
} satisfies ThisType<MockDaemon>;

export type OutputEqMockSlice = typeof outputEqMethods;

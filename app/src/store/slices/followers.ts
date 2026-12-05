// Followers (also play on), device release and acquire, and the self test.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { FollowerConfig, OutputsStatus, SelfTestResult } from "../../api/types";
import { followerOn, type FollowerPatch } from "../../lib/followers";
import { type Throttle, throttleLatest } from "../../lib/throttle";
import { EQ_INTERVAL_MS, errorText } from "../shared";
import { spectrumStore } from "../spectrum";

export const followersMethods = {
  /** The engine has multi-device output (its config carries `outputs`). */
  followersKnown(): boolean {
    return this.state.config?.outputs !== undefined;
  },

  /** The configured followers, as the daemon holds them (no drafts). */
  followers(): FollowerConfig[] {
    return this.state.config?.outputs?.followers ?? [];
  },

  followerBusy(device: string): boolean {
    return this.followerDragging.has(device) || this.followerPending.has(device) || this.queue.waiting(`follower:${device}`) > 0;
  },

  followerThrottle(device: string): Throttle<true> {
    let t = this.followerThrottles.get(device);
    if (!t) {
      t = throttleLatest(() => this.flushFollower(device), EQ_INTERVAL_MS);
      this.followerThrottles.set(device, t);
    }
    return t;
  },

  sendFollower(device: string) {
    const t = this.followerThrottle(device);
    t.push(true);
    t.flush();
  },

  /** Add a follower on `device` (enabled, no trim, 0 dB). */
  addFollower(device: string) {
    if (!this.state.config || !device) return;
    this.followerPending.set(device, {});
    this.sendFollower(device);
  },

  /** Remove the follower on `device`. */
  removeFollower(device: string) {
    if (!this.state.config) return;
    this.followerThrottles.get(device)?.cancel();
    this.followerDragging.delete(device);
    this.followerPending.set(device, { remove: true });
    this.sendFollower(device);
  },

  /**
   * One live follower edit (`set_follower`, only the fields given). `drag`
   * sends at most ~25 times a second; `commit` sends now and ends the drag.
   */
  editFollower(device: string, patch: FollowerPatch, mode: "commit" | "drag" = "commit") {
    if (!this.state.config) return;
    this.set({ followerDrafts: { ...this.state.followerDrafts, [device]: { ...(this.state.followerDrafts[device] ?? {}), ...patch } } });
    this.followerPending.set(device, { ...(this.followerPending.get(device) ?? {}), ...patch });
    if (mode === "drag") this.followerDragging.add(device);
    else this.followerDragging.delete(device);
    const t = this.followerThrottle(device);
    t.push(true);
    if (mode === "commit") t.flush();
  },

  /** End a follower slider drag or wheel burst (see `endVarispeedDrag`). */
  endFollowerDrag(device: string) {
    if (!this.followerDragging.delete(device)) return;
    const t = this.followerThrottles.get(device);
    if (t?.pending) {
      t.flush();
      return;
    }
    void this.queue.run(async () => {
      if (this.followerBusy(device) || !this.state.followerDrafts[device]) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.followerBusy(device)) this.dropFollowerDraft(device);
    });
  },

  dropFollowerDraft(device: string) {
    if (!(device in this.state.followerDrafts)) return;
    const { [device]: _gone, ...rest } = this.state.followerDrafts;
    void _gone;
    this.set({ followerDrafts: rest });
  },

  setFollowerError(device: string, text: string | null) {
    const cur = this.state.followerErrors;
    if (text === null && !(device in cur)) return;
    if (text === null) {
      const { [device]: _gone, ...rest } = cur;
      void _gone;
      this.set({ followerErrors: rest });
    } else this.set({ followerErrors: { ...cur, [device]: text } });
  },

  clearFollowerError(device: string) {
    this.setFollowerError(device, null);
  },

  flushFollower(device: string) {
    const patch = this.followerPending.get(device);
    this.followerPending.delete(device);
    if (!patch) return;
    void this.queue.latest<FollowerPatch & { remove?: boolean }>(
      `follower:${device}`,
      patch,
      (p) => this.runFollower(device, p),
      // A removal wins over edits queued before it; an edit after a removal re-adds.
      (older, newer) => (newer.remove ? newer : older.remove ? newer : { ...older, ...newer }),
    );
  },

  async runFollower(device: string, patch: FollowerPatch & { remove?: boolean }) {
    const epoch = this.state.connEpoch;
    const adding = !patch.remove && !followerOn(device, this.followers());
    try {
      const echo = await this.call<OutputsStatus>("set_follower", { device, ...patch });
      const status = this.state.status;
      if (status && echo && epoch === this.state.connEpoch) this.set({ status: { ...status, outputs: echo } });
      this.setFollowerError(device, null);
      if (adding) this.setFollowerError("", null);
      if (this.followerBusy(device)) return;
      await this.refreshConfig();
      if (!this.followerBusy(device)) this.dropFollowerDraft(device);
    } catch (e) {
      const text = isUnknownMethod(e) ? "This engine cannot play on other devices. Update the engine to use it." : errorText(e);
      this.setFollowerError(adding ? "" : device, text);
      if (this.followerBusy(device)) return;
      this.dropFollowerDraft(device);
      await this.refreshConfig().catch(() => undefined);
    }
  },

  async releaseDevice() {
    await this.mutate(
      () => this.call("release_device"),
      "The DAC is free for other apps",
      () => spectrumStore.clear(),
    );
  },

  async acquireDevice() {
    await this.mutate(() => this.call("acquire_device"), "Audivane has the DAC again");
  },

  async runSelfTest() {
    this.set({ selfTest: { state: "running" } });
    try {
      const result = await this.call<SelfTestResult>("self_test");
      this.set({ selfTest: { state: "done", result } });
    } catch (e) {
      this.set({ selfTest: { state: "error", error: errorText(e) } });
    }
  }
} satisfies ThisType<AppStore>;

export type FollowersSlice = typeof followersMethods;

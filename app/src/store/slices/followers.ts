// Followers (also play on), device release and acquire, and the self test.

import type { AppStore } from "../store";
import { DaemonError, ErrorCode, isUnknownMethod } from "../../api/transport";
import type { EngineConfig, FollowerConfig, FollowerLimit, OutputsStatus, SelfTestResult, SinkChoice, Status, WindowsInputSource } from "../../api/types";
import { sameDeviceId } from "../../lib/device/devices";
import { FOLLOWER_MIN_DB, followerJobIdentity, followerLimitKey, followerOn, type FollowerJob, type FollowerPatch, followsVolume, liveFollowers, mergeFollowerJobs, validFollowerLimit } from "../../lib/device/followers";
import { type Throttle, throttleLatest } from "../../lib/throttle";
import { EQ_INTERVAL_MS, errorText } from "../shared";
import type { FollowerConfirm } from "../types";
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

  /** The limit is a targeted edit. A whole-config fallback could unmute saved devices. */
  setMaxFollowers(limit: number, confirmed: string, onError: (e: unknown) => void) {
    const { config, conn, connEpoch } = this.state;
    if (conn !== "up" || !validFollowerLimit(config?.outputs?.max_followers) || !validFollowerLimit(limit)) return Promise.resolve(false);
    return this.mutate(
      async () => {
        // Check the list again after any queued adds, removals or other clients' edits.
        const current = await this.call<EngineConfig>("get_config");
        if (this.state.connEpoch !== connEpoch || !current.outputs || followerLimitKey(current.outputs) !== confirmed) {
          throw new Error("The output list changed. Check the devices and apply again.");
        }
        await this.call<FollowerLimit>("set_max_followers", { max_followers: limit });
      },
      undefined,
      undefined,
      (e) => {
        onError(isUnknownMethod(e) ? new Error("Update the engine to change the extra output limit.") : e);
        return true;
      },
    );
  },

  followerBusy(device: string): boolean {
    return this.followerDragging.has(device) || this.followerPending.has(device) || this.queue.waitingWith(`follower:${device}#`) > 0;
  },

  /**
   * The ID an edit of `device` is bound to: the one its card showed when
   * the edit was made, else the configured follower's now. Undefined for an
   * engine without follower IDs.
   */
  followerIdAt(device: string, shown?: string): string | undefined {
    return shown || followerOn(device, this.followers())?.output_id || undefined;
  },

  /** Queue one job for `device`, never merged with a pending job of another identity. */
  pendFollower(device: string, job: FollowerJob) {
    const cur = this.followerPending.get(device);
    if (cur && followerJobIdentity(cur) !== followerJobIdentity(job)) {
      this.flushFollower(device);
      this.followerPending.set(device, job);
      return;
    }
    this.followerPending.set(device, cur ? mergeFollowerJobs(cur, job) : job);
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

  /**
   * Add a follower on `device`, muted. `enabled: false` is sent explicitly
   * so an older engine (which adds an unmuted follower at 0 dB on its own
   * volume) never starts it playing; a current one also starts it
   * following the main volume at the main level. Its card then offers a
   * clear first "Turn on" (`enableFollower`).
   */
  addFollower(device: string) {
    if (!this.state.config || !device) return;
    this.pendFollower(device, { add: true, enabled: false });
    this.set({ followerFresh: { ...this.state.followerFresh, [device]: true } });
    this.sendFollower(device);
  },

  /** Remove the follower on `device` (`id`: the ID its card shows). */
  removeFollower(device: string, id?: string) {
    if (!this.state.config) return;
    this.followerThrottles.get(device)?.cancel();
    this.followerDragging.delete(device);
    const ifOutputId = this.followerIdAt(device, id);
    this.pendFollower(device, ifOutputId ? { remove: true, ifOutputId } : { remove: true });
    this.dropFollowerFresh(device);
    this.setFollowerConfirm(device, null);
    this.sendFollower(device);
  },

  /** Whether `device` is a follower this window added that has not been turned on yet. */
  followerIsFresh(device: string): boolean {
    return Object.keys(this.state.followerFresh).some((d) => sameDeviceId(d, device));
  },

  dropFollowerFresh(device: string) {
    const fresh = this.state.followerFresh;
    const keep = Object.keys(fresh).filter((d) => !sameDeviceId(d, device));
    if (keep.length === Object.keys(fresh).length) return;
    this.set({ followerFresh: Object.fromEntries(keep.map((d) => [d, true as const])) });
  },

  /**
   * After a config change: a fresh follower turned on (here or elsewhere)
   * is not fresh any more. Parking, removal, replacement or a rename ends
   * the card's edits. Parking keeps the ID, so never mark that ID stale.
   */
  followersAfterConfig() {
    const list = this.followers();
    const live = liveFollowers(this.state.config?.outputs);
    for (const device of Object.keys(this.state.followerConfirm)) {
      if (!followerOn(device, live)) this.setFollowerConfirm(device, null);
    }
    for (const [device, edit] of this.followerEdits) {
      const f = followerOn(device, live);
      if (f && (f.output_id || undefined) === edit.outputId) continue;
      this.followerEdits.delete(device);
      const pending = this.followerPending.get(device);
      if (pending && !pending.add && !pending.remove) {
        this.followerPending.delete(device);
        this.followerThrottles.get(device)?.cancel();
      }
      this.followerDragging.delete(device);
      this.dropFollowerDraft(device);
    }
    const fresh = Object.keys(this.state.followerFresh);
    if (fresh.length === 0) return;
    const keep = fresh.filter((d) => !followerOn(d, list)?.enabled);
    if (keep.length !== fresh.length) this.set({ followerFresh: Object.fromEntries(keep.map((d) => [d, true as const])) });
  },

  /**
   * Turn a follower on. A current engine adds one muted at the main level,
   * following the main volume, so this only unmutes it (bound to its ID).
   * On an engine without output IDs (which adds one at 0 dB on its own
   * volume) the decision waits for this device's queued edits, then reads
   * the config and the main volume again (`runLegacyEnable`): a follower
   * that does not follow the main volume and is louder than it, or while
   * the main output is muted, is not turned on; its card asks how loud to
   * play it (`confirmFollowerOn`). Nothing changes while that is unknown.
   */
  enableFollower(device: string, id?: string) {
    const f = followerOn(device, liveFollowers(this.state.config?.outputs));
    // A card for a follower that has since been replaced turns on nothing.
    if (!f || f.enabled || (id && f.output_id !== id)) return;
    if (f.output_id) {
      this.setFollowerConfirm(f.device, null);
      this.editFollower(f.device, { enabled: true }, "commit", f.output_id);
      return;
    }
    this.queueLegacyEnable(f.device, null);
  },

  /**
   * The choice on an older engine's follower that would play louder than
   * the main output, or while it is muted. "main": at the main level (never
   * above its own), following the main volume where the engine can, so the
   * main mute reaches it. "own": at its own level; not while the main
   * output is muted. If anything changed since the question, it is asked
   * again instead.
   */
  confirmFollowerOn(device: string, choice: "main" | "own" | "cancel") {
    const asked = this.state.followerConfirm[device];
    this.setFollowerConfirm(device, null);
    if (choice === "cancel" || !asked) return;
    this.queueLegacyEnable(device, { choice, asked });
  },

  queueLegacyEnable(device: string, answer: { choice: "main" | "own"; asked: FollowerConfirm } | null) {
    // Pending edits of this device go out first; the decision runs after them.
    const t = this.followerThrottles.get(device);
    if (t?.pending) t.flush();
    void this.queue.run(() => this.runLegacyEnable(device, answer));
  },

  async runLegacyEnable(device: string, answer: { choice: "main" | "own"; asked: FollowerConfirm } | null) {
    const unsettled = () => this.followerBusy(device) || device in this.state.followerDrafts;
    const later = "This device is still being changed. Turn it on again once that is done.";
    if (unsettled()) {
      this.setFollowerError(device, later);
      return;
    }
    try {
      await this.refreshConfig();
      const f = followerOn(device, this.followers());
      if (!f || f.enabled || f.output_id) return;
      const vol = await this.settledMainVolume();
      if (!vol) {
        this.setFollowerError(device, "The main volume is not known yet. Try again in a moment.");
        return;
      }
      if (unsettled()) {
        this.setFollowerError(device, later);
        return;
      }
      const now: FollowerConfirm = { volume_db: f.volume_db, follows: followsVolume(f), main_db: vol.volume_db, muted: vol.muted };
      const risky = !f.follow_volume && (f.volume_db > vol.volume_db || vol.muted);
      let patch: FollowerPatch;
      if (!answer) {
        if (risky) {
          this.setFollowerConfirm(f.device, now);
          return;
        }
        patch = { enabled: true };
      } else {
        if (JSON.stringify(now) !== JSON.stringify(answer.asked)) {
          // The level, its following or the main volume moved since the question: ask on what is true now.
          if (risky) this.setFollowerConfirm(f.device, now);
          else this.setFollowerError(device, "This device changed since you were asked. Turn it on again.");
          return;
        }
        const level = Math.max(FOLLOWER_MIN_DB, Math.min(0, vol.volume_db, f.volume_db));
        if (answer.choice === "main" && now.follows !== null) patch = { enabled: true, follow_volume: true, volume_db: level };
        else if (vol.muted) {
          this.setFollowerError(f.device, "Unmute the main output first. This device does not follow the main volume, so it would play while the main output is muted.");
          return;
        } else patch = answer.choice === "main" ? { enabled: true, volume_db: level } : { enabled: true };
      }
      this.setFollowerError(device, null);
      // Sent from here, never folded into a later edit of the device.
      await this.call<OutputsStatus>("set_follower", { device: f.device, ...patch });
      await this.refreshConfig();
    } catch (e) {
      this.setFollowerError(device, errorText(e));
      await this.refreshConfig().catch(() => undefined);
    }
  },

  /** The main volume as the engine holds it now, or null while a change of it is on its way or it cannot be read. */
  async settledMainVolume(): Promise<{ volume_db: number; muted: boolean } | null> {
    if (this.state.volumeDraft || !this.controlsQueue.idle || this.volumeThrottlePending()) return null;
    try {
      const epoch = this.state.connEpoch;
      const status = await this.call<Status>("status");
      if (epoch !== this.state.connEpoch) return null;
      this.applyStatus(status, epoch);
      if (this.state.volumeDraft || !this.controlsQueue.idle) return null;
      const v = status.volume;
      return v ? { volume_db: v.volume_db, muted: v.muted } : null;
    } catch {
      return null;
    }
  },

  setFollowerConfirm(device: string, asked: FollowerConfirm | null) {
    const cur = this.state.followerConfirm;
    if (asked === null && !(device in cur)) return;
    if (asked) this.set({ followerConfirm: { ...cur, [device]: asked } });
    else {
      const { [device]: _gone, ...rest } = cur;
      void _gone;
      this.set({ followerConfirm: rest });
    }
  },

  /**
   * One live follower edit (`set_follower`, only the fields given). `drag`
   * sends at most ~25 times a second; `commit` sends now and ends the drag.
   * `id`: the follower ID the card showed; an edit from a card whose
   * follower is no longer under that name goes nowhere.
   */
  editFollower(device: string, patch: FollowerPatch, mode: "commit" | "drag" = "commit", id?: string) {
    const f = followerOn(device, liveFollowers(this.state.config?.outputs));
    if (!f || (id && f.output_id !== id)) return;
    const ifOutputId = f.output_id || undefined;
    if (ifOutputId && this.staleFollowerIds.has(ifOutputId)) return;
    if (!this.followerEdits.has(device)) this.followerEdits.set(device, { outputId: ifOutputId });
    this.set({ followerDrafts: { ...this.state.followerDrafts, [device]: { ...(this.state.followerDrafts[device] ?? {}), ...patch } } });
    this.pendFollower(device, ifOutputId ? { ...patch, ifOutputId } : patch);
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
    // A queued edit can outlive the slider. Do not send it or merge it
    // into an unmute after the device returns. Adds and removals survive.
    const edit = patch.add || patch.remove ? undefined : this.followerEdits.get(device);
    void this.queue.latest(
      `follower:${device}#${followerJobIdentity(patch)}`,
      { edit, patch },
      async (job) => {
        if (job.edit && this.followerEdits.get(device) !== job.edit) return;
        await this.runFollower(device, job.patch);
      },
      (a, b) => {
        if (a.patch.remove) return a;
        if (a.edit !== b.edit) return b;
        return { edit: b.edit, patch: mergeFollowerJobs(a.patch, b.patch) };
      },
    );
  },

  async runFollower(device: string, job: FollowerJob) {
    if (job.ifOutputId) {
      await this.runGuardedFollower(device, job, job.ifOutputId);
      return;
    }
    const epoch = this.state.connEpoch;
    const { add, ...patch } = job;
    const adding = !patch.remove && !followerOn(device, this.followers());
    if (!patch.remove && adding !== !!add) {
      // An edit of a follower that has gone never adds it back; an add of
      // one already there changes nothing (it must not mute it).
      const onlyAdd = Object.keys(patch).every((k) => k === "enabled") && patch.enabled === false;
      if (adding || onlyAdd) {
        if (!this.followerBusy(device)) this.dropFollowerDraft(device);
        return;
      }
    }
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
      if (adding) this.dropFollowerFresh(device);
      this.setFollowerError(adding ? "" : device, text);
      if (this.followerBusy(device)) return;
      this.dropFollowerDraft(device);
      await this.refreshConfig().catch(() => undefined);
    }
  },

  /**
   * An edit or removal of one follower ID (`if_output_id`). The engine
   * refuses it once the device is another follower or none; it never
   * creates one. A refusal is shown and the state read again: the edit is
   * not resent, nor are the ones queued after it for that ID.
   */
  async runGuardedFollower(device: string, job: FollowerJob, ifOutputId: string) {
    const epoch = this.state.connEpoch;
    const { add: _add, ifOutputId: _id, ...patch } = job;
    void _add;
    void _id;
    const settle = async () => {
      if (this.followerBusy(device)) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.followerBusy(device)) this.dropFollowerDraft(device);
    };
    // An ID no follower has any more is gone for good (IDs are never reused); one under another name was renamed.
    const gone = () => !this.followers().some((f) => f.output_id === ifOutputId);
    const here = followerOn(device, this.followers());
    if (this.staleFollowerIds.has(ifOutputId) || here?.output_id !== ifOutputId) {
      // Already known to be gone, replaced or renamed: nothing is sent.
      if (gone()) this.staleFollowerIds.add(ifOutputId);
      await settle();
      return;
    }
    try {
      const echo = await this.call<OutputsStatus>("set_follower", { device, if_output_id: ifOutputId, ...patch });
      const status = this.state.status;
      if (status && echo && epoch === this.state.connEpoch) this.set({ status: { ...status, outputs: echo } });
      this.setFollowerError(device, null);
      await settle();
    } catch (e) {
      if (epoch !== this.state.connEpoch) return;
      await this.refreshConfig().catch(() => undefined);
      const now = followerOn(device, this.followers());
      const replaced = e instanceof DaemonError && e.code === ErrorCode.STALE_REVISION;
      if (replaced || now?.output_id !== ifOutputId) {
        if (gone()) this.staleFollowerIds.add(ifOutputId);
        // Shown on the card now at this name, if any: the change was for the device that was there before.
        if (now) this.setFollowerError(device, "This device was removed or replaced elsewhere, so the change was not applied.");
      } else {
        this.setFollowerError(device, isUnknownMethod(e) ? "This engine cannot play on other devices. Update the engine to use it." : errorText(e));
      }
      if (!this.followerBusy(device)) this.dropFollowerDraft(device);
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

  /** Windows: hear a muted input instead of the one playing. */
  async playWindowsInput(sink: SinkChoice, source: WindowsInputSource) {
    await this.mutate(() => this.call("play_windows_input", { sink, source }));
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

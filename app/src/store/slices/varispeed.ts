// Varispeed: drafts, throttled edits and the engine's refusals.

import type { AppStore } from "../store";
import { isUnknownMethod } from "../../api/transport";
import type { SetVarispeedParams, VarispeedConfig, VarispeedStatus } from "../../api/types";
import { DEFAULT_VARISPEED } from "../../lib/varispeed";
import { errorText } from "../shared";

export const varispeedMethods = {
  /** Varispeed as shown: the draft while an edit is on its way, else the config. */
  varispeed(): VarispeedConfig {
    return this.state.varispeedDraft ?? this.state.config?.varispeed ?? DEFAULT_VARISPEED;
  },

  varispeedBusy(): boolean {
    return this.varispeedDragging || this.varispeedPending !== null || this.queue.waiting("varispeed") > 0;
  },

  /**
   * One live varispeed edit (`set_varispeed`, only the fields given). `drag`
   * sends at most ~25 times a second, like the stage sliders; `commit`
   * sends now and ends the drag.
   */
  editVarispeed(patch: SetVarispeedParams, mode: "commit" | "drag" = "commit") {
    if (!this.state.config) return;
    this.set({ varispeedDraft: { ...this.varispeed(), ...patch } });
    this.varispeedPending = { ...(this.varispeedPending ?? {}), ...patch };
    this.varispeedDragging = mode === "drag";
    this.varispeedThrottle.push(true);
    if (mode === "commit") this.varispeedThrottle.flush();
  },

  /** End a varispeed drag or wheel burst (see `endStageDrag`). */
  endVarispeedDrag() {
    if (!this.varispeedDragging) return;
    this.varispeedDragging = false;
    if (this.varispeedThrottle.pending) {
      this.varispeedThrottle.flush();
      return;
    }
    void this.queue.run(async () => {
      if (this.varispeedBusy() || !this.state.varispeedDraft) return;
      await this.refreshConfig().catch(() => undefined);
      if (!this.varispeedBusy()) this.set({ varispeedDraft: null });
    });
  },

  flushVarispeed() {
    const patch = this.varispeedPending;
    this.varispeedPending = null;
    if (!patch) return;
    void this.queue.latest<SetVarispeedParams>(
      "varispeed",
      patch,
      (p) => this.runVarispeed(p),
      (older, newer) => ({ ...older, ...newer }),
    );
  },

  async runVarispeed(patch: SetVarispeedParams) {
    const epoch = this.state.connEpoch;
    try {
      const echo = await this.call<VarispeedStatus>("set_varispeed", patch);
      const status = this.state.status;
      if (status && epoch === this.state.connEpoch) this.set({ status: { ...status, varispeed: echo } });
      if (this.state.varispeedError !== null) this.set({ varispeedError: null });
      if (this.varispeedBusy()) return;
      await this.refreshConfig();
      if (!this.varispeedBusy()) this.set({ varispeedDraft: null });
    } catch (e) {
      this.set({ varispeedError: isUnknownMethod(e) ? "This engine version has no varispeed. Update the engine to use it." : errorText(e) });
      if (this.varispeedBusy()) return;
      this.set({ varispeedDraft: null });
      await this.refreshConfig().catch(() => undefined);
    }
  },

  clearVarispeedError() {
    this.set({ varispeedError: null });
  }
} satisfies ThisType<AppStore>;

export type VarispeedSlice = typeof varispeedMethods;

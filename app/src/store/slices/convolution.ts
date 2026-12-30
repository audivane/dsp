// Impulse responses and room calibration, and the convolution's frequency response.

import type { AppStore } from "../store";
import { DaemonError, ErrorCode } from "../../api/transport";
import type { AbSide, ConvolutionConfig, ConvResponse } from "../../api/types";
import { fixedSpeakerRate } from "../../lib/speaker";
import { convList, irKey } from "../../lib/chain";
import { errorText, stash } from "../shared";

export const convolutionMethods = {
  async sendConvolution(list: ConvolutionConfig[]) {
    const caps = this.state.caps;
    try {
      await this.call("set_convolution", list);
    } catch (e) {
      // An engine without the IR chain takes one object or null.
      if (caps.convChain !== true && list.length <= 1 && e instanceof DaemonError && e.code === ErrorCode.INVALID_PARAMS) {
        const single = list[0] ? { enabled: list[0].enabled, ir_path: list[0].ir_path, gain_db: list[0].gain_db } : null;
        await this.call("set_convolution", single);
        this.set({ caps: { ...this.state.caps, convChain: false } });
        return;
      }
      if (caps.convChain !== true && list.length > 1 && e instanceof DaemonError && e.code === ErrorCode.INVALID_PARAMS) {
        throw new DaemonError(e.code, "This engine version supports one impulse response at a time");
      }
      throw e;
    }
  },

  /** Queue an edit of the IR chain, applied to the chain the daemon holds when it
   *  runs. The room calibration's item is not the user's to edit: the daemon keeps
   *  it in place. */
  editConvolution(fn: (list: ConvolutionConfig[]) => ConvolutionConfig[], okText?: string) {
    return this.mutate(async () => {
      const cfg = await this.freshConfig();
      await this.sendConvolution(fn(convList(cfg.chain).filter((c) => !c.calibration)));
    }, okText);
  },

  async loadSpeaker(libraryPath?: string) {
    let path;
    try {
      path = libraryPath ?? await this.transport.pickSpeaker?.();
    } catch (e) {
      this.toast(errorText(e), "error");
      return false;
    }
    if (!path) return false;
    return this.mutate(async () => {
      const cfg = await this.freshConfig();
      // Selecting a file must not renegotiate the system audio graph.
      const enabled = fixedSpeakerRate(cfg.rate);
      await this.call("set_speaker", { enabled, path, drive_db: -6, trim_db: -24, compensated: false });
    });
  },

  editSpeaker(path: string, patch: { enabled?: boolean; drive_db?: number; trim_db?: number; woofer_db?: number; tweeter_db?: number } | null) {
    return this.mutate(async () => {
      const speaker = (await this.freshConfig()).chain.speaker;
      if (speaker?.path !== path) throw new Error("The Speaker Lab file changed. Try again.");
      await this.call("set_speaker", patch ? { ...speaker, ...patch } : null);
    });
  },

  /** Load a room-calibration bundle manifest (replacing the loaded one). The files stay on the box if the load fails. */
  async loadCalibrationPath(path: string): Promise<boolean> {
    return this.mutate(async () => {
      const reply = await this.call<{ label?: string; warnings?: string[] } | null>("bundle_load", { path });
      for (const w of reply?.warnings ?? []) this.toast(w, "info");
    }, "Room calibration loaded");
  },

  /** Pick a room-calibration bundle manifest (or upload a bundle folder on the web) and load it. */
  async loadCalibration(): Promise<boolean | undefined> {
    const path = await this.transport.pickCalibrationBundle();
    if (!path) return;
    return this.loadCalibrationPath(path);
  },

  unloadCalibration() {
    return this.mutate(() => this.call("bundle_unload"), "Room calibration removed");
  },

  /** One room-calibration part's level, dB: `device` a follower part (`null`: the main one); `gain_db` `null` goes back to the bundle's. */
  setCalibrationGain(device: string | null, gain_db: number | null) {
    return this.mutate(() => this.call("bundle_gain", { ...(device ? { device } : {}), gain_db }));
  },

  /** Switch the loaded room calibration on or off: off, the main speakers play unfiltered and its followers are muted. */
  setCalibrationEnabled(on: boolean) {
    return this.mutate(() => this.call("bundle_enable", { on }), on ? "Room calibration on" : "Room calibration off");
  },

  /** Index of the IR shown at `i` (by `irKey`) in `list`, which may have changed since. */
  irIndex(list: ConvolutionConfig[], i: number, key: string | undefined): number {
    if (key === undefined) return -1;
    return list[i] && irKey(list[i]) === key ? i : list.findIndex((c) => irKey(c) === key);
  },

  /** The user's impulse responses (the room calibration's item is shown on its own). */
  convolution(): ConvolutionConfig[] {
    return convList(this.state.config?.chain).filter((c) => !c.calibration);
  },

  setConvEnabled(on: boolean) {
    void this.editConvolution((list) => {
      if (!on) {
        stash("conv", list.map((c) => c.enabled));
        return list.map((c) => ({ ...c, enabled: false }));
      }
      const was = stash<boolean[]>("conv");
      return list.map((c, i) => ({ ...c, enabled: was && was.length === list.length && was.some(Boolean) ? !!was[i] : true }));
    });
  },

  async addImpulseResponse(libraryPath?: string) {
    const path = libraryPath ?? await this.transport.pickImpulseResponse();
    if (!path) return false;
    // A new IR follows the stage's power: on only when convolution is on.
    return this.editConvolution((list) => [...list, { enabled: list.length === 0 || list.some((c) => c.enabled), ir_path: path, gain_db: 0, name: null }], "Added an impulse response");
  },

  setIr(i: number, patch: Partial<ConvolutionConfig>) {
    const c = this.convolution()[i];
    const path = c && irKey(c);
    return this.editConvolution((list) => {
      const at = this.irIndex(list, i, path);
      return list.map((c, j) => (j === at ? { ...c, ...patch } : c));
    });
  },

  removeIr(i: number) {
    const c = this.convolution()[i];
    const path = c && irKey(c);
    void this.editConvolution((list) => {
      const at = this.irIndex(list, i, path);
      return list.filter((_, j) => j !== at);
    });
  },

  /**
   * `conv_response`: the convolution's frequency response of chain A (or
   * A/B side B, or a follower's own chain). One call at a time, as
   * `harmonicsSpectrum`; a queued call whose `current()` has turned false
   * is dropped unsent and rejects with `"stale"`.
   */
  convResponse(side: AbSide | null, device: string | null, current: () => boolean = () => true): Promise<ConvResponse> {
    const params: { side?: AbSide; device?: string } = {};
    if (side) params.side = side;
    if (device) params.device = device;
    const run = () => (current() ? this.call<ConvResponse>("conv_response", params) : Promise.reject(new Error("stale")));
    const p = this.convResponseQueue.then(run, run);
    this.convResponseQueue = p.catch(() => undefined);
    return p;
  }
} satisfies ThisType<AppStore>;

export type ConvolutionSlice = typeof convolutionMethods;

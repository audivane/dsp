// A/B compare: sources, custom Bs, stage/filter/output compares, headroom, level match and measurement.

import { liveRouteIssue } from "../../lib/ab/liveStages";
import type { AppStore } from "../store";
import type { AbB, AbConfig, AbSide, ChainConfig, DitherKind, EqProfile, FilterDesign, LevelMatch, Preset, PresetPart, Status } from "../../api/types";
import { type BPatch, type CompareMemory, type CompareStage, comparing, filterDesignPatch, filterPatch, outputPatch, stagePatch } from "../../lib/ab/abCompare";
import { type CustomSel, storeSaved, withSaved } from "../../lib/ab/abCustom";
import { MEASURE_MAX_DEFAULT } from "../../lib/ab/abMeasure";
import { FLAT_PATCH } from "../../lib/ab/abPatch";
import { convList, emptyEq } from "../../lib/chain";
import { applyPreset } from "../../lib/presetParts";
import { errorText, stash } from "../shared";

export const abMethods = {
  async abSelect(side: AbSide) {
    if (!this.state.config?.ab) {
      this.toast("Choose a side B preset in A/B compare first.");
      return;
    }
    await this.controlsQueue.run(async () => {
      try {
        const epoch = this.state.connEpoch;
        await this.call("ab_select", { side, crossfade_ms: 10 });
        const statusOrder = this.beginStatusRead();
        const status = await this.call<Status>("status");
        this.applyStatus(status, epoch, statusOrder);
      } catch (e) {
        this.toast(errorText(e), "error");
      }
    });
  },

  /** Side B: a stored preset, flat (no processing besides A's upsampling), or off. */
  async setAbSource(source: { preset: string; part?: PresetPart } | "flat" | "off") {
    if (!this.state.config) return;
    this.set({ abCustomSel: null });
    if (source === "off") {
      await this.mutate(() => this.call("set_ab", null), "A/B compare is off");
      return;
    }
    await this.mutate(async () => {
      const cfg = await this.freshConfig();
      const level: LevelMatch = cfg.ab?.level ?? { mode: "analytic", weighting: "k" };
      const headroom = cfg.ab?.headroom ?? { mode: "auto" as const };
      let ab: AbConfig;
      if (source === "flat") {
        // A patch on chain A: B keeps following A's other stages.
        ab = { b: { patch: FLAT_PATCH }, label: "Flat", level, headroom };
      } else {
        const preset = await this.call<Preset>("get_preset", source.part ? { name: source.preset, part: source.part } : { name: source.preset });
        // B is chain A with the preset's parts: a partial preset compares only what it holds.
        const chain = applyPreset(cfg.chain, preset);
        if (chain.eq) chain.eq = { ...chain.eq, name: source.preset };
        else chain.eq = emptyEq(source.preset);
        // An engine without the IR chain takes one object or null.
        if (this.state.caps.convChain === false) (chain as { convolution: unknown }).convolution = convList(chain)[0] ?? null;
        ab = { b: { chain }, label: source.preset, level, headroom };
      }
      const issue = liveRouteIssue({ ...cfg, ab }, this.state.transport);
      if (issue) throw new Error(issue);
      await this.call("set_ab", ab);
    });
  },

  /** The side-B editor's draft (kept while the view is closed); null drops it. */
  setAbCustomSel(sel: CustomSel | null) {
    this.set({ abCustomSel: sel });
  },

  /** Save a selection under a name (replacing one of that name); the name is its label. */
  saveCustomB(name: string, sel: CustomSel) {
    const list = withSaved(this.state.abCustomSaved, { name, sel: { ...sel, label: name } });
    storeSaved(list);
    this.set({ abCustomSaved: list });
  },

  deleteCustomB(name: string) {
    const list = this.state.abCustomSaved.filter((s) => s.name !== name);
    storeSaved(list);
    this.set({ abCustomSaved: list });
  },

  /** The custom filter design the builder can pin as B: A's own, else the last one run. */
  customDesignForB(): FilterDesign | null {
    const u = this.state.config?.chain.upsampler;
    return u && !u.preset && u.design ? u.design : this.lastCustomDesign;
  },

  /**
   * Side B from the custom builder: one merge patch with every change,
   * turning A/B on. Resolves to the engine's refusal, or null.
   */
  async setAbCustom(patch: Record<string, unknown>, label: string): Promise<string | null> {
    if (!this.state.config) return "Not connected to the engine.";
    let err: string | null = null;
    await this.mutate(
      async () => {
        const cfg = await this.freshConfig();
        const ab: AbConfig = {
          b: { patch } as AbB,
          label,
          level: cfg.ab?.level ?? { mode: "analytic", weighting: "k" },
          headroom: cfg.ab?.headroom ?? { mode: "auto" },
        };
        const issue = liveRouteIssue({ ...cfg, ab }, this.state.transport);
        if (issue) throw new Error(issue);
        await this.call("set_ab", ab);
      },
      undefined,
      () => {
        this.set({ abCustomSel: null });
        this.toast(`Comparing with B: ${label}. Press \` to flip.`);
      },
      (e) => {
        err = errorText(e);
        return true;
      },
    );
    await this.queue.run(() => this.refreshStatusNow());
    return err;
  },

  /** What an "on" stage compare starts from when chain A has dropped the stage's settings. */
  compareMemory(): CompareMemory {
    return { eq: stash<EqProfile>("eq") };
  },

  /**
   * A stage header's Compare: side B is chain A with that stage off (or on,
   * when A has it set up but off), and A/B turns on. Pressed again while
   * that compare runs, it turns A/B off.
   */
  async compareStage(stage: CompareStage) {
    await this.comparePatch((chain) => stagePatch(chain, stage, this.compareMemory()));
  },

  /** The Upsampling view's Compare: side B is chain A with another filter preset. */
  async compareFilter(preset: string) {
    await this.comparePatch(() => filterPatch(preset));
  },

  /** Pin a custom filter design as side B (so A can be edited or switched freely). */
  async compareFilterDesign(design: FilterDesign, label?: string) {
    await this.comparePatch(() => filterDesignPatch(design, label));
  },

  /** The Output view's Compare: side B is chain A with another bit depth and/or dither. */
  async compareOutput(bits: number, dither: DitherKind) {
    await this.comparePatch(() => outputPatch(bits, dither));
  },

  async comparePatch(make: (chain: ChainConfig) => BPatch | { error: string }) {
    if (!this.state.config) return;
    let stopped = false;
    let label = "";
    await this.mutate(async () => {
      const cfg = await this.freshConfig();
      const made = make(cfg.chain);
      if ("error" in made) throw new Error(made.error);
      if (comparing(cfg.ab, made.patch)) {
        stopped = true;
        await this.call("set_ab", null);
        return;
      }
      label = made.label;
      const ab: AbConfig = {
        b: { patch: made.patch } as AbB,
        label: made.label,
        level: cfg.ab?.level ?? { mode: "analytic", weighting: "k" },
        headroom: cfg.ab?.headroom ?? { mode: "auto" },
      };
      const issue = liveRouteIssue({ ...cfg, ab }, this.state.transport);
      if (issue) throw new Error(issue);
      await this.call("set_ab", ab);
    }, undefined, () => {
      this.set({ abCustomSel: null });
      this.toast(stopped ? "A/B compare is off" : `Comparing with B: ${label}. Press \` to flip.`);
    });
    await this.queue.run(() => this.refreshStatusNow());
  },

  /** The flip key: the other side. */
  async abFlip() {
    if (!this.state.config?.ab) return;
    await this.abSelect((this.state.status?.ab?.current ?? "a") === "a" ? "b" : "a");
  },

  /** A/B's shared headroom: automatic, or a fixed cut (0 to 12 dB). */
  async setAbHeadroom(headroom: AbConfig["headroom"]) {
    if (!this.state.config?.ab) return;
    await this.mutate(async () => {
      const ab = (await this.freshConfig()).ab;
      if (!ab) return;
      await this.call("set_ab", { ...ab, headroom });
    });
    await this.queue.run(() => this.refreshStatusNow());
  },

  async refreshStatusNow() {
    const epoch = this.state.connEpoch;
    const statusOrder = this.beginStatusRead();
    const status = await this.call<Status>("status").catch(() => null);
    if (status) this.applyStatus(status, epoch, statusOrder);
  },

  /**
   * "Match to this track" (`ab_measure`): start measuring both sides on the
   * music playing now, lock the running offset early ("accept"), or stop
   * and keep the current level ("cancel"). Progress comes in status events.
   * Resolves to the daemon's message when the call fails, for the view to
   * show next to the button.
   */
  async abMeasure(action: "start" | "accept" | "cancel", maxSeconds = MEASURE_MAX_DEFAULT): Promise<string | null> {
    if (!this.state.config?.ab) return null;
    return this.queue.run(async () => {
      let err: string | null = null;
      try {
        await this.call("ab_measure", action === "start" ? { max_seconds: maxSeconds } : action === "accept" ? { accept: true } : { cancel: true });
      } catch (e) {
        err = errorText(e);
      }
      // An accept writes the measured level to the config.
      if (action === "accept") await this.refreshConfig().catch(() => undefined);
      await this.refreshStatusNow();
      return err;
    });
  },

  async setLevelMatch(level: LevelMatch) {
    if (!this.state.config?.ab) return;
    await this.mutate(async () => {
      const ab = (await this.freshConfig()).ab;
      if (!ab) return;
      const epoch = this.state.connEpoch;
      await this.call("set_ab", { ...ab, level });
      const statusOrder = this.beginStatusRead();
      const status = await this.call<Status>("status").catch(() => null);
      if (status) this.applyStatus(status, epoch, statusOrder);
    });
  }
} satisfies ThisType<AppStore>;

export type AbSlice = typeof abMethods;

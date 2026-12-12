// EQ graph overlays: the file folder, colours, import and normalisation.

import type { AppStore } from "../store";
import { boundsFromCurves, type Overlay, OVERLAY_COLOURS, overlayData, type OverlayData, OverlayError, overlayFile, type OverlayKind, overlayNameFromFile, parseOverlayText, toOverlay, uniqueName } from "../../lib/plot/overlays";
import { errorText } from "../shared";

export const overlaysMethods = {
  /** Read the overlay files stored by the app process (in memory in the browser). */
  async refreshOverlays() {
    try {
      const raw = await this.transport.listOverlays();
      const seen = new Set<string>();
      const list: Overlay[] = [];
      for (const r of raw) {
        const d = overlayData(r);
        // A hand-edited file can repeat a name; the first one wins.
        if (!d || seen.has(d.name)) continue;
        seen.add(d.name);
        list.push(toOverlay(d));
      }
      this.set({ overlays: list });
    } catch (e) {
      this.set({ overlays: [] });
      this.toast(`Could not read the overlay files. ${errorText(e)}`, "error");
    }
  },

  /** A colour no other overlay uses yet. */
  nextColour(): string {
    const used = new Set(this.state.overlays.map((o) => o.colour.toLowerCase()));
    return OVERLAY_COLOURS.find((c) => !used.has(c.toLowerCase())) ?? OVERLAY_COLOURS[this.state.overlays.length % OVERLAY_COLOURS.length];
  },

  enqueueOverlayIo(name: string, job: () => Promise<void>): Promise<void> {
    const prev = this.overlayChains.get(name) ?? Promise.resolve();
    const run = prev.catch(() => undefined).then(job);
    const tail = run.finally(() => {
      if (this.overlayChains.get(name) === tail) this.overlayChains.delete(name);
    });
    this.overlayChains.set(name, tail);
    return run;
  },

  writeOverlay(o: Overlay): Promise<void> {
    const file = overlayFile(o);
    return this.enqueueOverlayIo(o.name, async () => {
      try {
        await this.transport.saveOverlay(o.name, file);
      } catch (e) {
        this.toast(`Could not save “${o.name}”. ${errorText(e)}`, "error");
      }
    });
  },

  /** Put a curve on the graph and in the overlay folder. */
  addOverlay(data: OverlayData, okText?: string): boolean {
    const existing = this.state.overlays.find((o) => o.name === data.name);
    if (existing) {
      if (!existing.visible) this.updateOverlay(existing.id, { visible: true });
      this.toast(`“${data.name}” is already on the graph.`);
      return false;
    }
    const o = toOverlay(data, { colour: this.nextColour() });
    this.set({ overlays: [...this.state.overlays, o] });
    void this.writeOverlay(o);
    this.toast(okText ?? `Added “${o.name}”`);
    return true;
  },

  /** Show/hide, recolour, offset or predict; the file keeps the change. */
  updateOverlay(id: string, patch: Partial<Pick<Overlay, "visible" | "colour" | "offsetDb" | "predicted">>) {
    const next = this.state.overlays.map((o) => (o.id === id ? { ...o, ...patch } : o));
    const o = next.find((x) => x.id === id);
    this.set({ overlays: next });
    if (o) void this.writeOverlay(o);
  },

  async removeOverlay(id: string) {
    const o = this.state.overlays.find((x) => x.id === id);
    if (!o) return;
    this.set({ overlays: this.state.overlays.filter((x) => x.id !== id) });
    await this.enqueueOverlayIo(o.name, async () => {
      try {
        await this.transport.deleteOverlay(o.name);
        this.toast(`Removed “${o.name}”`);
      } catch (e) {
        this.toast(`Could not remove “${o.name}”. ${errorText(e)}`, "error");
        void this.refreshOverlays();
      }
    });
  },

  /** Import a target or measurement file (or a three-column bounds file). */
  importOverlay(text: string, fileName: string, kind: OverlayKind) {
    const taken = this.state.overlays.map((o) => o.name);
    const name = uniqueName(overlayNameFromFile(fileName), taken);
    try {
      const data = parseOverlayText(text, { kind, name: fileName });
      data.name = name;
      this.addOverlay(data, `Imported “${name}”`);
    } catch (e) {
      this.toast(e instanceof OverlayError ? e.message : `Could not read ${fileName}. ${errorText(e)}`, "error");
    }
  },

  /** Preference bounds from two single-curve files. */
  importBounds(lower: { text: string; name: string }, upper: { text: string; name: string }) {
    const taken = this.state.overlays.map((o) => o.name);
    const name = uniqueName(`${overlayNameFromFile(lower.name)} bounds`, taken);
    try {
      this.addOverlay(boundsFromCurves(lower.text, upper.text, name), `Imported bounds “${name}”`);
    } catch (e) {
      this.toast(e instanceof OverlayError ? e.message : `Could not read ${lower.name}. ${errorText(e)}`, "error");
    }
  },

  setOverlayRef(hz: number) {
    if (!Number.isFinite(hz)) return;
    this.set({ overlayRef: Math.round(Math.max(10, Math.min(20000, hz))) });
  }
} satisfies ThisType<AppStore>;

export type OverlaysSlice = typeof overlaysMethods;

// "Your music" (browser demo only): enter and leave the mode, and the
// visitor's file, passage and system. The engine is demo-only code behind
// one gated dynamic import (`api/music/load`); the mock daemon delegates the
// A/B calls to it, so A/B compare and blind tests run on real audio.

import type { AppStore } from "../store";
import type { MockTransport } from "../../api/mock/transport";
import { musicBuildEnabled, type MusicEngineHandle, type MusicSystemId } from "../../api/musicMode";
import { checkMusicSupport, musicSupportEnv } from "../../api/musicSupport";
import type { AbConfig } from "../../api/types";
import { errorText } from "../shared";
import { meterStore } from "../meters";
import type { MusicUiState, ViewId } from "../types";

/** `?music` in the page URL opens the mode. */
export function musicRequested(): boolean {
  return typeof location !== "undefined" && new URLSearchParams(location.search).has("music");
}

function setMusicParam(on: boolean) {
  if (typeof location === "undefined" || typeof history === "undefined") return;
  const url = new URL(location.href);
  if (on === url.searchParams.has("music")) return;
  if (on) url.searchParams.set("music", "");
  else url.searchParams.delete("music");
  history.replaceState(history.state, "", url.pathname + url.search.replace(/music=(&|$)/, "music$1") + url.hash);
}

async function loadEngine(): Promise<MusicEngineHandle> {
  if (import.meta.env.VITE_DSP_DEMO_MUSIC === "1") {
    const music = await import("../../api/music/load");
    return new music.MusicEngine();
  }
  throw new Error("Your music is available only in the DSP demo build.");
}

/** The pages Your music shows; every other page is hidden while it is on. */
export const MUSIC_VIEWS: readonly ViewId[] = ["music", "ab"];

export const musicMethods = {
  /** Offered only in the demo build, on the browser mock, in the main window. */
  musicAvailable(): boolean {
    return musicBuildEnabled() && this.transport.kind === "mock" && !this.opts.secondary;
  },

  /** Open the mode once at start when the URL asks for it. */
  musicAutoEnter() {
    if (this.musicAutoDone) return;
    this.musicAutoDone = true;
    if (musicRequested()) void this.musicEnter();
  },

  setMusic(patch: Partial<MusicUiState>) {
    const cur = this.state.music;
    if (cur) this.set({ music: { ...cur, ...patch } });
  },

  async musicEnter() {
    if (!this.musicAvailable()) return;
    if (this.state.music) {
      this.setView("music");
      return;
    }
    if (this.state.blindRun) this.blindClose();
    const token = ++this.musicEnterToken;
    this.musicPrevView = this.state.view;
    setMusicParam(true);
    meterStore.clear();
    // Desktop only, and the browser must have what the engine needs: checked before any file is read.
    const support = checkMusicSupport(musicSupportEnv());
    if (!support.ok) {
      this.set({ music: { refused: support.reason, loading: false, snap: null, systems: [], error: null } });
      this.setView("music");
      return;
    }
    this.set({ music: { refused: null, loading: true, snap: null, systems: [], error: null } });
    this.setView("music");
    let engine: MusicEngineHandle;
    try {
      engine = await loadEngine();
    } catch (e) {
      if (token !== this.musicEnterToken) return;
      this.setMusic({ loading: false, error: errorText(e) });
      return;
    }
    if (token !== this.musicEnterToken || !this.state.music) {
      engine.dispose();
      return;
    }
    const daemon = (this.transport as MockTransport).daemon;
    this.musicEngine = engine;
    engine.attach({
      pairChanged: () => {
        daemon.musicPairChanged();
        void this.musicOfferPair();
      },
      playingChanged: () => daemon.emitStatus(),
    });
    this.musicUnsub = engine.subscribe(() => this.setMusic({ snap: engine.snapshot() }));
    await this.queue.run(async () => {
      daemon.musicEnter(engine);
      await this.refreshConfig().catch(() => undefined);
      await this.refreshStatusNow();
    });
    this.setMusic({ loading: false, snap: engine.snapshot(), systems: engine.systems() });
  },

  /** "Back to the simulated demo": stop the audio and restore the saved config. */
  async musicLeave() {
    this.musicEnterToken += 1;
    if (!this.state.music) return;
    if (this.state.blindRun) this.blindClose();
    const engine = this.musicEngine;
    this.musicEngine = null;
    this.musicUnsub?.();
    this.musicUnsub = null;
    engine?.dispose();
    setMusicParam(false);
    if (engine) {
      const daemon = (this.transport as MockTransport).daemon;
      await this.queue.run(async () => {
        daemon.musicLeave();
        await this.refreshConfig().catch(() => undefined);
        await this.refreshStatusNow();
      });
    }
    meterStore.clear();
    const back = this.musicPrevView && this.musicPrevView !== "music" ? this.musicPrevView : this.state.editorView === "music" ? "eq" : this.state.editorView;
    this.set({ music: null });
    this.setView(back);
  },

  /** A finished render is on offer: make it side B (`set_ab`), level matched on the whole passage. */
  async musicOfferPair() {
    const engine = this.musicEngine;
    const expected = engine?.expectedB();
    if (!engine || !expected) return;
    await this.mutate(async () => {
      const cfg = await this.freshConfig();
      if (this.musicEngine !== engine) return;
      const now = engine.expectedB();
      if (!now) return;
      if (cfg.ab && JSON.stringify(cfg.ab.b) === JSON.stringify(now.b)) return;
      const ab: AbConfig = {
        ...now,
        level: { mode: "measured", offset_db: 0, seconds: 0 },
        headroom: cfg.ab?.headroom ?? { mode: "auto" },
      };
      await this.call("set_ab", ab);
    });
    await this.queue.run(() => this.refreshStatusNow());
  },

  /** Run an engine action; a refusal shows as a toast. */
  async musicDo(action: (engine: MusicEngineHandle) => unknown) {
    const engine = this.musicEngine;
    if (!engine) return;
    try {
      await action(engine);
    } catch (e) {
      this.toast(errorText(e), "error");
    }
  },

  musicPickFile(file: File) {
    return this.musicDo((e) => e.pickFile(file));
  },
  musicSetDraft(start: number) {
    return this.musicDo((e) => e.setDraft(start));
  },
  musicAudition(on: boolean) {
    return this.musicDo((e) => e.audition(on));
  },
  musicUsePassage() {
    return this.musicDo((e) => e.usePassage());
  },
  musicChangePassage() {
    return this.musicDo((e) => e.changePassage());
  },
  musicShorten(seconds: 15 | 10) {
    return this.musicDo((e) => e.shortenPassage(seconds));
  },
  musicPickSystem(id: MusicSystemId) {
    return this.musicDo((e) => e.pickSystem(id));
  },
  musicCancelRender() {
    return this.musicDo((e) => e.cancelRender());
  },
  musicPlay(on: boolean) {
    return this.musicDo((e) => (on ? e.play() : e.pause()));
  },
  musicSeek(seconds: number) {
    return this.musicDo((e) => e.seek(seconds));
  },
  musicSetLoop(loop: boolean) {
    return this.musicDo((e) => e.setLoop(loop));
  },

  /** Why a blind run cannot start on your music now, or null when it can. */
  musicBlindBlocker(): string | null {
    const music = this.state.music;
    if (!music) return null;
    const engine = this.musicEngine;
    const snap = music.snap;
    if (!engine || !snap?.pair) return "Side B is not rendered yet.";
    if (snap.phase !== "ready") return "Side B is not ready yet.";
    if (engine.rendering() || snap.render) return "Side B is still rendering.";
    const ab = this.state.config?.ab;
    if (!ab || !engine.expectedB() || JSON.stringify(engine.expectedB()!.b) !== JSON.stringify(ab.b)) return "Side B is not ready yet.";
    if (ab.level.mode === "analytic") return "Pick Measured, Manual or Off for the level match first.";
    return null;
  },
} satisfies ThisType<AppStore>;

export type MusicStoreSlice = typeof musicMethods;

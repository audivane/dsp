/**
 * Demo-build gate for the offline "Your music" engine. The whole music tree
 * is opt-in behind `VITE_DSP_DEMO_MUSIC=1`; desktop and gateway builds must
 * carry no worker or `.wasm` asset.
 */

import { MusicError } from "./errors";

export const MUSIC_DEMO_ENV = "VITE_DSP_DEMO_MUSIC";

export function musicDemoBuildEnabled(): boolean {
  return import.meta.env.VITE_DSP_DEMO_MUSIC === "1";
}

export function assertMusicDemoBuildEnabled(): void {
  if (!musicDemoBuildEnabled()) {
    throw new MusicError(
      "demo-only",
      "Your music is available only in the DSP demo build.",
    );
  }
}

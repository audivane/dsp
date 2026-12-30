/**
 * "Your music" offline engine core: no UI, no MockDaemon wiring.
 *
 * Demo-only gate: nothing outside `src/api/music/` may statically import this
 * module or any other file in this tree. App code must use the single gated
 * dynamic entry:
 *
 *   if (import.meta.env.VITE_DSP_DEMO_MUSIC === "1") {
 *     const music = await import("./api/music/load");
 *   }
 *
 * Static imports pull the render worker and pinned `.wasm` asset into desktop
 * builds. `scripts/check-music-gate.mjs` (run by `npm run build`) fails a
 * desktop build whose `dist/` contains a `.wasm` asset or `render.worker`
 * chunk.
 */

import { assertMusicDemoBuildEnabled } from "./env";

assertMusicDemoBuildEnabled();

export * from "./alignment";
export * from "./analysis";
export * from "./cache";
export * from "./decode";
export * from "./engine";
export * from "./env";
export * from "./errors";
export * from "./harmonicsWasm";
export * from "./hash";
export * from "./level";
export * from "./lock";
export * from "./player";
export * from "./protocol";
export * from "./renderCore";
export * from "./renderWorkerCore";
export * from "./session";
export * from "./speed";
export * from "./workerClient";

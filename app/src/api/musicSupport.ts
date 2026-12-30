// Can this browser and device run "Your music"? Checked before any file is
// read or decoded. Desktop only in v1 (owner, 16 December 2026): phones,
// small screens and low-memory devices are refused with a plain reason, as
// are browsers missing WebAssembly, module workers, Web Audio or
// crypto.subtle.

export type MusicSupport =
  | { ok: true }
  | { ok: false; kind: "device" | "browser"; reason: string };

/** What the check reads, so tests can pass a fake. */
interface MusicSupportEnv {
  webAssembly: boolean;
  moduleWorker: boolean;
  audioContext: boolean;
  cryptoSubtle: boolean;
  /** `navigator.userAgentData.mobile`, when the browser reports it. */
  mobile: boolean | null;
  /** Only a coarse pointer (a touch screen with no mouse or trackpad). */
  touchOnly: boolean;
  /** Device screen size in CSS px. */
  screen: { width: number; height: number };
  /** Viewport size in CSS px. */
  viewport: { width: number; height: number };
  /** `navigator.deviceMemory` in GB, when reported. */
  deviceMemoryGb: number | null;
}

/** Smallest device screen side and viewport for the desktop layout this mode needs. */
export const MUSIC_MIN_SCREEN = { width: 1024, height: 600 } as const;
export const MUSIC_MIN_VIEWPORT_WIDTH = 900;
export const MUSIC_MIN_MEMORY_GB = 4;

const DEVICE_REASON = "Your music runs on a desktop or laptop computer only for now. Open this page on a computer to try it.";

export function checkMusicSupport(env: MusicSupportEnv): MusicSupport {
  const missing = [
    !env.webAssembly && "WebAssembly",
    !env.moduleWorker && "module workers",
    !env.audioContext && "Web Audio",
    !env.cryptoSubtle && "secure hashing (crypto.subtle, which needs HTTPS)",
  ].filter(Boolean) as string[];
  if (env.mobile === true || env.touchOnly) return { ok: false, kind: "device", reason: DEVICE_REASON };
  const longSide = Math.max(env.screen.width, env.screen.height);
  const shortSide = Math.min(env.screen.width, env.screen.height);
  if (longSide < MUSIC_MIN_SCREEN.width || shortSide < MUSIC_MIN_SCREEN.height) {
    return { ok: false, kind: "device", reason: DEVICE_REASON };
  }
  if (env.deviceMemoryGb !== null && env.deviceMemoryGb < MUSIC_MIN_MEMORY_GB) {
    return { ok: false, kind: "device", reason: `This device reports less than ${MUSIC_MIN_MEMORY_GB} GB of memory, which is not enough to decode and render a track here. Try a computer with more memory.` };
  }
  if (missing.length > 0) {
    return { ok: false, kind: "browser", reason: `This browser lacks ${missing.join(", ")}, which Your music needs. Try a current Chrome, Edge, Firefox or Safari.` };
  }
  if (env.viewport.width < MUSIC_MIN_VIEWPORT_WIDTH) {
    return { ok: false, kind: "device", reason: "Make the window wider (at least 900 px) to use Your music." };
  }
  return { ok: true };
}

/**
 * Module worker support without starting one: the options getter runs when
 * the constructor reads its options, and an unparsable URL then throws
 * before any request or CSP check.
 */
function moduleWorkerSupported(): boolean {
  if (typeof Worker === "undefined") return false;
  let read = false;
  const options = {
    get type(): WorkerType {
      read = true;
      return "module";
    },
  };
  try {
    new Worker("http://[", options).terminate();
  } catch {
    /* expected: the URL does not parse */
  }
  return read;
}

/** The live environment of this page. */
export function musicSupportEnv(): MusicSupportEnv {
  const nav = typeof navigator !== "undefined" ? (navigator as Navigator & { userAgentData?: { mobile?: boolean }; deviceMemory?: number }) : null;
  const media = (q: string) => typeof window !== "undefined" && !!window.matchMedia && window.matchMedia(q).matches;
  const AudioCtx = typeof window !== "undefined" ? (window.AudioContext ?? (window as unknown as { webkitAudioContext?: unknown }).webkitAudioContext) : undefined;
  return {
    webAssembly: typeof WebAssembly === "object" && typeof WebAssembly.instantiate === "function",
    moduleWorker: moduleWorkerSupported(),
    audioContext: typeof AudioCtx === "function",
    cryptoSubtle: typeof crypto !== "undefined" && !!crypto.subtle && (typeof isSecureContext === "undefined" || isSecureContext),
    mobile: typeof nav?.userAgentData?.mobile === "boolean" ? nav.userAgentData.mobile : null,
    touchOnly: media("(pointer: coarse)") && !media("(any-pointer: fine)"),
    screen: typeof screen !== "undefined" ? { width: screen.width, height: screen.height } : { width: 0, height: 0 },
    viewport: typeof window !== "undefined" ? { width: window.innerWidth, height: window.innerHeight } : { width: 0, height: 0 },
    deviceMemoryGb: typeof nav?.deviceMemory === "number" ? nav.deviceMemory : null,
  };
}

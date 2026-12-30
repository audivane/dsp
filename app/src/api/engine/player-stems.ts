// The player owns these files. They share its OPFS / IndexedDB filesystem,
// independently of the daemon's user-imported model library.
import type { EngineHost } from "./host";

export type StemTier = "small" | "medium" | "quality";
export interface PlayerStems {
  tier: StemTier;
  /** Linear gains in native order, including solo and mute. */
  gains: number[];
}

type Storage = Pick<EngineHost, "readHostFile" | "writeHostFile">;
type Pin = readonly [size: number, sha256: string];

const bundles: Record<StemTier, Record<string, Pin>> = {
  small: {
    "weights.bin": [5654172, "2f00d1737ae17903b94ddc80fcfbae293d675bf7c2abd00699eb9ae94cfbb7e9"],
    "model.json": [23517, "06b32a76eba37417479ac9a872d6671c04c17a31ec334e0e86d44f886fa3b122"],
  },
  medium: {
    "weights.bin": [27378300, "7635b9e4b1744eb9172c851f32057224e328ad52c1de229dfa9b6817a4a3c2de"],
    "model.json": [24355, "bb7dd43e32708970948ac89a30b02a6e84fd1ebf82fd2522f43b9399d941f513"],
  },
  quality: {
    "weights.bin": [27378812, "aa95e707bcb352d14a12f60cf6562ac61c8f83202f2e9286c4acae3aff458032"],
    "model.json": [24490, "4b4e57edc46bd3d8b8faeb0d7a0050bfa224c7419929ae925434ed1575c39fa7"],
  },
};

async function verified(data: Uint8Array | null, [size, hash]: Pin) {
  if (data?.byteLength !== size) return false;
  const raw = data.buffer instanceof ArrayBuffer ?
    new Uint8Array(data.buffer, data.byteOffset, data.byteLength) : data.slice();
  const digest = await crypto.subtle.digest("SHA-256", raw);
  return Array.from(new Uint8Array(digest), b => b.toString(16).padStart(2, "0")).join("") === hash;
}

export async function preparePlayerStems(host: Storage, tier: StemTier, signal: AbortSignal) {
  if (!Object.hasOwn(bundles, tier)) throw new Error("Unknown Stems model.");
  for (const [name, pin] of Object.entries(bundles[tier])) {
    signal.throwIfAborted();
    const path = `/data/stems-v1/${tier}/${name}`;
    if (await verified(await host.readHostFile(path), pin)) continue;
    signal.throwIfAborted();
    const url = new URL(`stems/v1/${tier}/${name}`, document.baseURI);
    const response = await fetch(url, { signal, mode: "same-origin", redirect: "error", cache: "no-store" });
    if (!response.ok) throw new Error("Could not download the Stems model. Try again.");
    const bytes = new Uint8Array(await response.arrayBuffer());
    if (!await verified(bytes, pin)) throw new Error("Stems model failed verification. Try again.");
    signal.throwIfAborted();
    await host.writeHostFile(path, bytes);
  }
  signal.throwIfAborted();
}

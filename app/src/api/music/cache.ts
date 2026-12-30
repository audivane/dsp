/**
 * In-memory render cache for "Your music".
 *
 * Keyed by the clipped passage hash, rate, channels, system, drive step and
 * the pinned wasm artifact hash. Max 4 entries (LRU); an optional pinned key
 * (the active B) is never evicted. Nothing is persisted.
 */

import { HARMONICS_STOCK_DRIVE_DB } from "./lock";

export interface RenderCacheKeyInput {
  readonly passageSha256: string;
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  readonly systemId: string;
  /** Fixed stock 0 dB in phase 1; included so phase 2 drive steps key separately. */
  readonly driveDb?: number;
  readonly wasmSha256: string;
}

export function renderCacheKey(input: RenderCacheKeyInput): string {
  const driveDb = input.driveDb ?? HARMONICS_STOCK_DRIVE_DB;
  return JSON.stringify([
    input.passageSha256,
    input.sampleRate,
    input.channels,
    input.systemId,
    driveDb,
    input.wasmSha256,
  ]);
}

export const RENDER_CACHE_MAX_ENTRIES = 4;

export class RenderCache<V> {
  readonly #maxEntries: number;
  /** Map insertion order is the LRU order: oldest first. */
  readonly #entries = new Map<string, V>();
  #pinned: string | null = null;

  constructor(maxEntries: number = RENDER_CACHE_MAX_ENTRIES) {
    if (!Number.isInteger(maxEntries) || maxEntries < 1) {
      throw new Error(`Render cache size must be a positive integer, got ${String(maxEntries)}`);
    }
    this.#maxEntries = maxEntries;
  }

  get maxEntries(): number {
    return this.#maxEntries;
  }

  get size(): number {
    return this.#entries.size;
  }

  get pinnedKey(): string | null {
    return this.#pinned;
  }

  has(key: string): boolean {
    return this.#entries.has(key);
  }

  /** LRU read; refreshes recency. */
  get(key: string): V | undefined {
    if (!this.#entries.has(key)) return undefined;
    const value = this.#entries.get(key)!;
    this.#entries.delete(key);
    this.#entries.set(key, value);
    return value;
  }

  /** Insert or replace and refresh recency; evicts the least-recently used unpinned entry. */
  set(key: string, value: V): void {
    if (this.#entries.has(key)) this.#entries.delete(key);
    this.#entries.set(key, value);
    this.#evict();
  }

  /** Pin the active render so eviction never touches it; null unpins. */
  pin(key: string | null): void {
    this.#pinned = key;
    if (key !== null && this.#entries.has(key)) this.get(key);
    this.#evict();
  }

  delete(key: string): boolean {
    if (this.#pinned === key) this.#pinned = null;
    return this.#entries.delete(key);
  }

  clear(): void {
    this.#entries.clear();
    this.#pinned = null;
  }

  keys(): string[] {
    return [...this.#entries.keys()];
  }

  #evict(): void {
    if (this.#entries.size <= this.#maxEntries) return;
    for (const key of this.#entries.keys()) {
      if (this.#entries.size <= this.#maxEntries) break;
      if (key === this.#pinned) continue;
      this.#entries.delete(key);
    }
    // If every entry were pinned (not possible with one pin), keep the cap sane.
    if (this.#entries.size > this.#maxEntries && this.#pinned !== null) {
      this.#entries.delete(this.#pinned);
      this.#pinned = null;
    }
  }
}

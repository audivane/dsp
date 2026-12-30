// The dispatcher's per-call context, shared by the handle slices: the
// call, the config it started from, the music guard's answer and the
// mutate helper (apply, re-normalize side B, end a stale measurement,
// emit the config). A slice returns UNHANDLED for methods it does not own.

import type { Call } from "../generated/Call";
import type { EngineConfig } from "../types";

export const UNHANDLED = Symbol("unhandled");

/**
 * A slice's refusal, carrying (as phantom properties, erased at runtime)
 * the `Call` its switch did not take: in the `default`, `call` is narrowed
 * by the slice's actual `case`s, so `unhandled(call)` records exactly the
 * calls that slice does not own. `handle.ts` intersects these across
 * slices: a call left in every slice's remainder is one no slice owns.
 * Deliberately not a subtype of `typeof UNHANDLED`: a slice's trailing
 * plain `return UNHANDLED` (the `break` fallthroughs, already accounted
 * by their `case`s) must not swallow the branded type in the union.
 */
export interface Unhandled<T> {
  readonly __unhandled: typeof UNHANDLED;
  readonly __unhandledCall: T;
}

export function unhandled<T>(_call: T): Unhandled<T> {
  return UNHANDLED as unknown as Unhandled<T>;
}

/** The calls a slice left over, recovered from its return type. */
export type UnhandledCall<R> = R extends Unhandled<infer T> ? T : never;

/** Method names of a leftover-call union (distributes over its members). */
type MethodOf<T> = T extends { readonly method: infer M } ? M : never;

export type UnhandledMethods<R> = MethodOf<UnhandledCall<R>>;

/** Compile-time assertion: instantiating this with a non-`never` is an error. */
export type AssertNever<T extends never> = T;

export interface HandleContext {
  call: Call;
  method: string;
  cfg: EngineConfig;
  music: boolean;
  mutate: (fn: () => void) => null;
}

/** Messages between the main thread and the module render worker. */

import type { LagCheckResult } from "./alignment";
import type { LevelMeasurement } from "./level";
import type { SpeedEstimate } from "./speed";

export type RenderPhase = "loading" | "constructing" | "rendering" | "analysing";

export interface RenderRequestMessage {
  readonly type: "render";
  readonly id: number;
  readonly systemId: string;
  readonly sampleRate: number;
  readonly channels: 1 | 2;
  /** Clipped planar Float64 passage; the client transfers copies to the worker. */
  readonly dry: Float64Array[];
}

export interface CancelMessage {
  readonly type: "cancel";
  readonly id?: number;
}

export type RenderWorkerRequest = RenderRequestMessage | CancelMessage;

export interface RenderTimingMessage {
  readonly constructionSeconds: number;
  readonly renderSeconds: number;
  readonly totalSeconds: number;
}

export interface RenderProgressMessage {
  readonly type: "progress";
  readonly id: number;
  readonly phase: RenderPhase;
  readonly done: number;
  readonly total: number;
  readonly speed: SpeedEstimate | null;
}

export interface RenderAnalysisMessage {
  readonly peaks: { readonly a: number; readonly b: number };
  readonly level: LevelMeasurement | null;
  readonly levelError: string | null;
  readonly lag: LagCheckResult;
}

export interface RenderDoneMessage {
  readonly type: "done";
  readonly id: number;
  /** Wet passage converted to Float32 planar for AudioBuffer wrapping. */
  readonly wet: Float32Array[];
  readonly analysis: RenderAnalysisMessage;
  readonly abiVersion: number;
  readonly latencyFrames: number;
  readonly timing: RenderTimingMessage;
  readonly speed: SpeedEstimate | null;
}

export interface RenderCancelledMessage {
  readonly type: "cancelled";
  readonly id: number;
}

export interface RenderErrorMessage {
  readonly type: "error";
  readonly id: number;
  readonly code: string;
  readonly message: string;
}

export type RenderWorkerResponse =
  | RenderProgressMessage
  | RenderDoneMessage
  | RenderCancelledMessage
  | RenderErrorMessage;

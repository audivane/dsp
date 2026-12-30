// The UI talks to the daemon through a Transport: the Tauri process (real
// daemon over the Unix socket), the web gateway (a browser on the network,
// api/web.ts) or an in-memory mock for the plain browser.

import type { EnginePlayer } from "./engine/player";
import type { PhoneControl } from "./phone";
import type { ShellTransport } from "./shell";
import type { DaemonEvent, EngineConfig, ImpedanceCurve, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse } from "./types";

export class DaemonError extends Error {
  constructor(
    public code: number,
    message: string,
  ) {
    super(message);
    this.name = "DaemonError";
  }
}

/** Error codes from crates/protocol/src/ipc.rs (`RpcError`) plus client-side ones. */
export const ErrorCode = {
  PARSE: -32700,
  INVALID_REQUEST: -32600,
  INVALID_PARAMS: -32602,
  INTERNAL: -32603,
  BAD_STATE: 1,
  IO: 2,
  /** `set_volume_guarded` bound (`if_instance`) to a daemon that has since restarted. */
  STALE_INSTANCE: 3,
  /** `set_volume_guarded`'s `if_revision` is not the current level revision. */
  STALE_REVISION: 4,
  /** Client side: no daemon connection. */
  DISCONNECTED: -1,
  /** Client side: no reply in time. */
  TIMEOUT: -2,
  /** Superseded by a newer analysis request (client side, or the daemon's code 5, mapped to this by the Tauri client). */
  SUPERSEDED: -3,
} as const;

/** A wire error ({code, message}) as DaemonError; anything else is INTERNAL with `fallback`. */
export function toError(e: unknown, fallback = "Unexpected error from the app process"): DaemonError {
  if (e && typeof e === "object" && "code" in e && "message" in e) {
    const o = e as { code: number; message: string };
    return new DaemonError(o.code, o.message);
  }
  return new DaemonError(ErrorCode.INTERNAL, typeof e === "string" ? e : fallback);
}

export type ConnState = "connecting" | "up" | "down";

/** See `Transport.appImageSetup`. */
export interface AppImageSetup {
  /** A system package is installed: the app uses its engine, no setup. */
  systemPackage: boolean;
  /** The user install's version, if there is one. */
  installed: string | null;
}

/** See `Transport.appUpdatePending`. */
export type AppUpdateState = "ready" | "failed";

export interface ConnectionInfo {
  /** Automatic restarts stopped after repeated crashes (in-page engine). */
  crashLoop?: boolean;
  /** The transport is restarting after a crash. */
  restarting?: boolean;
}

export interface TransportHandlers {
  onEvent(e: DaemonEvent): void;
  onConnection(state: ConnState, detail?: string, info?: ConnectionInfo): void;
}

/** An impedance curve parsed from text (`audivane_protocol::parse_impedance_text`). */
export interface ParsedImpedance {
  curve: ImpedanceCurve;
  /** Data rows read, before duplicates were merged and a dense export thinned. */
  raw_points: number;
  /** Rows whose phase was past ±90° and was clamped. */
  clamped_phase_points: number;
  /** Resampled to at most 500 log-spaced points. */
  thinned: boolean;
}

export type Companion = "roomcal" | "speakerLab";

export interface DesktopLibrary {
  roomcal: boolean;
  speakerLab: boolean;
  speaker: string[];
  physical?: string[];
  brir: string[];
  hrtf: string[];
  headphone: string[];
}

export interface IrInfo {
  channels: number;
  frames: number;
  rate: number;
}

export interface SpeakerResponse {
  hz: number[];
  db: [number[], number[]];
  phase: [(number | null)[], (number | null)[]];
  room_taps: [number, number];
  two_way: boolean;
  compensated: boolean;
  frames: number;
}

export interface Transport extends ShellTransport {
  readonly kind: "tauri" | "web" | "engine" | "mock";
  /** One request. `params === undefined` omits the field; `null` sends null. */
  call<T = unknown>(method: string, params?: unknown): Promise<T>;
  /** Start the event subscription (reconnects on its own). Returns a stop function. */
  start(handlers: TransportHandlers): () => void;
  /** Subscribe or unsubscribe from live `spectrum` events on the daemon. */
  setSpectrumEnabled(enabled: boolean): void;
  /** The config once the engine is done with every `set_upsampler` sent so
   *  far (a `get_config` behind them on their connection): how a change
   *  whose call timed out turned out, without sending it again. */
  afterUpsamplerBuild(): Promise<EngineConfig>;
  /** Measure the engine's own upsampler filter response (optionally with a zoom window evaluated from the cached measurement), or one stage of a tunable cascade alone (`stage`). */
  upsamplerResponse(config: UpsamplerConfig | null, sourceRate: number | null, window?: ResponseWindowRequest, stage?: number | null): Promise<UpsamplerResponse>;
  /** Start the engine's service: the systemd user unit `audivane-dsp.service`, or on Windows its scheduled task. */
  startEngine(): Promise<void>;
  /** Whether the engine starts at login (`null` if systemd or Task Scheduler cannot say). */
  engineAtLogin(): Promise<boolean | null>;
  /** Enable or disable the engine at login (does not start or stop it). */
  setEngineAtLogin(on: boolean): Promise<void>;
  /** The engine's own last error line when it failed to start (`null` if unknown). */
  engineLastError(): Promise<string | null>;
  /** Restart the engine's service (an upgrade left the old engine running). */
  restartEngine(): Promise<void>;
  /** This app's own version, compared with the engine's `status.version`. */
  appVersion(): Promise<string | null>;
  /** Relaunch the app process (it then runs the newly installed code). */
  restartApp(): Promise<void>;
  /** Where an upgrade of the app stands: "ready" (it relaunches itself once
   *  the user leaves the window), "failed" (it could not: restart by hand),
   *  null (nothing pending). */
  appUpdatePending(): Promise<AppUpdateState | null>;
  /** Running from the AppImage: what its per-user setup offer needs
   *  (null when not an AppImage). */
  appImageSetup(): Promise<AppImageSetup | null>;
  /** The AppImage's per-user setup (it starts the engine), then a relaunch
   *  into the installed app: resolves only if that relaunch failed. */
  installAppImage(loginStart: boolean): Promise<void>;
  /** Native file picker for an impulse response; null when cancelled. */
  pickImpulseResponse(): Promise<string | null>;
  /** Native file picker for a binaural response; null when cancelled. */
  pickBinauralResponse(): Promise<string | null>;
  /** Desktop Speaker Lab coefficient export. */
  speakerResponse?(path: string, level: number, gains: [number, number]): Promise<SpeakerResponse>;
  pickSpeaker?(): Promise<string | null>;
  /** Native file picker for a room-calibration bundle manifest; null when cancelled. */
  pickCalibrationBundle(): Promise<string | null>;
  /** Desktop only. Discovery never modifies the engine configuration. */
  desktopLibrary?(): Promise<DesktopLibrary>;
  openCompanion?(app: Companion): Promise<void>;
  /** Native folder picker for a stem model to import; null when cancelled. */
  pickStemsModel(): Promise<string | null>;
  /** WAV header facts of an impulse response, if readable by the UI process. */
  irInfo(path: string): Promise<IrInfo | null>;
  /** Open and parse an impedance export with the native dialog. Null on cancel. */
  importImpedance(): Promise<ParsedImpedance | null>;
  copyText(text: string): Promise<void>;
  /**
   * Overlay files (targets, bounds, measurements), stored by the app process in
   * the config directory. The browser mock keeps them in memory.
   */
  listOverlays(): Promise<unknown[]>;
  saveOverlay(name: string, data: unknown): Promise<void>;
  deleteOverlay(name: string): Promise<void>;
  /** Phone control (the web gateway, from the desktop app; the mock's fake
   *  with `?phone=`). Absent in the browser the gateway serves. */
  readonly phoneControl?: PhoneControl;
  /** Local file player of the in-page engine (only the "engine" transport). */
  readonly player?: EnginePlayer;
}

/** True when the daemon does not know the method (an older engine). */
export function isUnknownMethod(e: unknown): boolean {
  return (
    e instanceof DaemonError &&
    (e.code === ErrorCode.INVALID_REQUEST || /unknown (method|variant)/i.test(e.message))
  );
}

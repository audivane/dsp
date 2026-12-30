// What a connected Windows engine offers, read from its status so an older
// engine (or none yet) never gets controls it cannot honor. The app's own
// platform only decides wording elsewhere (`lib/platform`).

import type { FollowerStatus, Status, WindowsInput, WindowsRates } from "../../api/types";
import { onWindows } from "../platform";

type EngineStatus = Pick<Status, "windows_endpoints" | "windows_shared_format"> | null | undefined;

/**
 * The engine runs on Windows: it reports Windows endpoints or the shared
 * format, or (before any status) the app runs on Windows. Linux-only
 * controls (the ALSA mixer, keep-awake, PipeWire rate options) stay hidden
 * then, whatever else the engine supports.
 */
export function windowsEngine(status: EngineStatus): boolean {
  return !!status?.windows_endpoints || !!status?.windows_shared_format || onWindows();
}

/** The connected Windows engine plays extra outputs. False for an older one or before its status. */
function windowsFollowers(status: EngineStatus): boolean {
  return status?.windows_endpoints?.followers_supported === true;
}

/** Whether the Device page offers "Also play on": always on Linux, on Windows when the engine says so. */
export function extraOutputsOffered(status: EngineStatus): boolean {
  return windowsEngine(status) ? windowsFollowers(status) : true;
}

/**
 * The system-wide installation: the Audivane driver gives Windows apps the
 * Audivane endpoints, so there is a Windows mix to choose a rate for.
 * Without it (the player-only installation) only player outputs exist.
 */
export function windowsSystemWide(status: EngineStatus): boolean {
  const ep = status?.windows_endpoints;
  return !!ep && ep.driver?.state !== "not_installed";
}

export type WindowsRouteKey = keyof WindowsRates;

export interface WindowsRateRow {
  key: WindowsRouteKey;
  /** "Windows apps · DSP". */
  label: string;
  title: string;
  /** The rates, null while unknown. */
  rates: number[] | null;
  /** This route is the one heard now. */
  heard: boolean;
  /** It has audio but another route is heard (first come, first served). */
  muted: boolean;
}

function routeKey(input: Pick<WindowsInput, "sink" | "source">): WindowsRouteKey {
  const direct = input.sink === "direct";
  if (input.source === "player") return direct ? "player_direct" : "player_dsp";
  return direct ? "windows_direct" : "windows_dsp";
}

const ROUTES: { key: WindowsRouteKey; label: string; title: string }[] = [
  {
    key: "windows_dsp",
    label: "Windows apps / DSP",
    title: "Apps on DSP (Audivane). Shared apps reach the engine at the Windows mix rate, whatever the file's rate. An exclusive app chooses its own format.",
  },
  {
    key: "windows_direct",
    label: "Windows apps / Direct",
    title: "Apps on Direct (Audivane). A rate the DAC lacks is converted by the engine or refused, as set under When the DAC lacks the rate.",
  },
  {
    key: "player_dsp",
    label: "Player / DSP",
    title: "A player on the Audivane DSP output. It passes the file's own rate, and the processing converts it for the DAC where needed.",
  },
  {
    key: "player_direct",
    label: "Player / Direct",
    title: "A player on the Audivane Direct output. Only rates the DAC plays natively; others are refused so the player can choose another.",
  },
];

/**
 * The read-only rate rows of the Device page: Windows app rows in the
 * system-wide installation, player rows while the player outputs are up.
 */
export function windowsRateRows(status: EngineStatus): WindowsRateRow[] {
  const ep = status?.windows_endpoints;
  if (!ep) return [];
  const rates = ep.rates;
  const inputs = ep.inputs ?? [];
  const heard = inputs.find((i) => i.heard);
  const heardKey = heard ? routeKey(heard) : null;
  const mutedKeys = new Set(inputs.filter((i) => !i.heard).map(routeKey));
  const systemWide = windowsSystemWide(status);
  return ROUTES.filter((r) => (r.key.startsWith("windows_") ? systemWide : ep.player_outputs)).map((r) => {
    const list = rates?.[r.key];
    return {
      ...r,
      rates: Array.isArray(list) ? [...list].sort((a, b) => a - b) : null,
      heard: heardKey === r.key,
      muted: mutedKeys.has(r.key),
    };
  });
}

/**
 * Why an enabled follower is not heard at the rate the main output plays
 * now, from its own rate list: Windows followers negotiate each DAC
 * separately and may convert. Null when it can follow or nothing is known.
 */
export function followerRateLimit(s: FollowerStatus | null, graphRate: number | undefined): string | null {
  if (!s || !s.enabled || !graphRate || s.state === "parked") return null;
  const rates = s.playable_rates ?? [];
  if (rates.length === 0 || rates.includes(graphRate)) return null;
  return `Cannot follow at ${(graphRate / 1000).toLocaleString("en-US", { maximumFractionDigits: 1 })} kHz. This output cannot play that rate with its current settings.`;
}

/**
 * A Windows follower that could not start, with what to do about it. A lost
 * one already shows its error and that it reopens when it is back.
 */
export function windowsFollowerFailure(s: FollowerStatus | null): string | null {
  if (!s?.error || s.state !== "off") return null;
  return `${s.error[0].toUpperCase()}${s.error.slice(1).replace(/\.$/, "")}. Check the output device and its processing settings.`;
}

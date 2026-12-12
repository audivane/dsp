// The mock's fixed data: cards, formats and impulse-response facts, the starting
// EQ curves, the mock machine's limits and the demo measurement.

import { HIGH_OUTPUT_RATES } from "../../lib/upsampling/upsamplerRate";
import { type OverlayData, DRAW_FREQS, OVERLAY_COLOURS } from "../../lib/plot/overlays";
import type { Band, DeviceInfo, EngineLimits, PathLatency } from "../types";
import type { IrInfo } from "../transport";

/** The mock app's own version (and the mock engine's, unless `?engine_version=`). */
export const MOCK_APP_VERSION = "0.1.0";

export const clone = <T>(x: T): T => JSON.parse(JSON.stringify(x)) as T;

export const B = (kind: Band["kind"], freq_hz: number, gain_db: number, q: number): Band => ({ kind, freq_hz, gain_db, q, enabled: true });

export const HD650: Band[] = [
  B("low_shelf", 105, 5.5, 0.7),
  B("peaking", 57, 1.8, 0.9),
  B("peaking", 153, -1.0, 1.02),
  B("peaking", 1280, -1.1, 2.9),
  B("peaking", 2550, 1.6, 1.95),
  B("peaking", 4480, 1.5, 4.0),
  B("high_shelf", 10000, -2.5, 0.7),
];
export const ROOM: Band[] = [B("low_shelf", 80, 3.0, 0.7), B("peaking", 42, -4.0, 5.0), B("peaking", 118, -3.2, 4.2), B("high_shelf", 8000, -1.5, 0.7)];

export const IR_DIR = "/examples/impulse-responses/";
export const IR_FACTS: Record<string, IrInfo> = {
  "Living room correction.wav": { channels: 2, frames: 65536, rate: 48000 },
  "HD650 crossfeed.wav": { channels: 2, frames: 4096, rate: 44100 },
  "Near-field speakers.wav": { channels: 1, frames: 32768, rate: 48000 },
  "Subwoofer integration.wav": { channels: 2, frames: 16384, rate: 96000 },
};

export const DEVICES: DeviceInfo[] = [
  { id: "hw:CARD=USBMAIN,DEV=0", card: "USBMAIN", index: 0, name: "USB Audio DAC", hdmi: false, loopback: false, active: true, channels: [] },
  { id: "hw:CARD=PCH,DEV=0", card: "PCH", index: 1, name: "Built-in Audio", hdmi: false, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=HDMI,DEV=3", card: "HDMI", index: 2, name: "HDMI 0 (monitor)", hdmi: true, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=Loopback,DEV=0", card: "Loopback", index: 3, name: "Loopback", hdmi: false, loopback: true, active: false, channels: [] },
  { id: "hw:CARD=SPK,DEV=0", card: "SPK", index: 4, name: "USB speaker (48 kHz, 16-bit)", hdmi: false, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=USB,DEV=0", card: "USB", index: 5, name: "Hi-res USB DAC", hdmi: false, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=USB48,DEV=0", card: "USB48", index: 6, name: "USB DAC (48 kHz only)", hdmi: false, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=IFACE,DEV=0", card: "IFACE", index: 7, name: "USB audio interface (8 out)", hdmi: false, loopback: false, active: false, channels: [8] },
];

export const RATES_44 = [44100, 88200, 176400, 352800, 705600];
export const RATES_48 = [48000, 96000, 192000, 384000, 768000];
/** ×32 and ×64 of 44.1 and 48 kHz, like the protocol's `HIGH_OUTPUT_RATES`. */
export const RATES_HIGH = [...HIGH_OUTPUT_RATES];
/** Largest term of a rational ratio the engine opens (`MAX_RATIONAL_TERM`). */
export const MAX_RATIONAL_TERM = 4096;

/** The engine's limits on the mock "machine": 32 GB of RAM, so the 4 GiB
 * design workspace ceiling (a quarter of the RAM, 1.5 to 4 GiB). */
export const MOCK_LIMITS: EngineLimits = {
  max_kernel_taps: 8_388_608,
  intermediate_max_taps: 2_097_152,
  design_workspace_bytes: 4 * 2 ** 30,
  cpu_share: 0.9,
};

/**
 * What each mock card accepts, like the engine's probe (`status.device_caps`):
 * - USBMAIN: a typical USB DAC: S16/S24/S32 (24 significant bits) up to 768k,
 *   S24 3-byte only up to 192k.
 * - SPK: a USB speaker that plays 48 kHz S16 only (`?device=SPK` in the
 *   browser).
 * - USB: a hi-res DAC that also takes 1.4112 / 1.536 / 2.8224 / 3.072 MHz
 *   (×32 and ×64) in S32 (`?device=USB`).
 * - USB48: a USB DAC that plays 48 kHz only, S16/S24/S32 (24 significant
 *   bits), for the engine bypass resampler (`?device=USB48`).
 * - IFACE: an audio interface that plays 8 channels only (no stereo mode),
 *   44.1–192 kHz S32 (`?device=IFACE`): the output channel selector.
 */
/** A plausible in-room measurement for the browser mock (never a real one). */
export function mockMeasurement(): OverlayData {
  const bump = (f: number, centre: number, width: number, gain: number) =>
    gain * Math.exp(-Math.pow(Math.log2(f / centre) / width, 2));
  const points: OverlayData["points"] = DRAW_FREQS.map((f) => {
    const db =
      bump(f, 52, 0.5, 3.2) + bump(f, 210, 0.7, -2.4) + bump(f, 780, 0.55, 2.2) + bump(f, 2800, 0.7, -3.4) + bump(f, 7200, 0.9, -2.2) - 0.9 * Math.max(0, Math.log2(f / 9000));
    return [Math.round(f * 10) / 10, Math.round(db * 10) / 10];
  });
  return {
    version: 1,
    name: "Desk monitor (mock room)",
    kind: "measurement",
    source: "Simulated: this is the browser mock, not a real measurement.",
    points,
    view: { colour: OVERLAY_COLOURS[1], visible: true, offset_db: 0, predicted: true },
  };
}

/** A daemon instance id like the daemon's: 128 random bits in hex. */
export function newInstance(): string {
  const b = new Uint8Array(16);
  crypto.getRandomValues(b);
  return Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
}

/** A path latency with nothing in it, at `rate`. */
export function zeroLatency(rate: number): PathLatency {
  return {
    rate_hz: rate,
    chain_frames: 0,
    chain_us: 0,
    compensation_frames: 0,
    compensation_us: 0,
    alignment_frames: 0,
    alignment_us: 0,
    total_frames: 0,
    total_us: 0,
  };
}

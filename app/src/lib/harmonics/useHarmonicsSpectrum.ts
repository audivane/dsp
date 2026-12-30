import { useEffect, useMemo, useState } from "react";
import type { CircuitPreset, HarmonicsConfig, HarmonicsPreset, HarmonicsSpectrum, HarmonicsSpectrumBins, HarmonicsSpectrumTrace } from "../../api/types";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";
import { harmonicsDeviceName } from "../effects";
import { xPresetSpan, type HarmCompare, type XPreset, type YPreset } from "../plot/graphPrefs";
import { pathFromConfig } from "./harmonicsDevices";
import { readoutVolumeKey } from "./harmonicsDrive";
import { spectrumRequests } from "./harmonicsSpectrumRequests";
import { DEFAULT_MIN_SPAN_Y_DB, sameView, type ViewLimits, type ViewRange, type XScale } from "../plot/plotView";

const STATS_KEY = "avdsp-harm-spectrum-stats";

function loadFlag(key: string, fallback: boolean): boolean {
  try {
    const v = localStorage.getItem(key);
    return v === null ? fallback : v === "1";
  } catch {
    return fallback;
  }
}

function saveFlag(key: string, v: boolean): void {
  try {
    localStorage.setItem(key, v ? "1" : "0");
  } catch {
    /* storage unavailable */
  }
}

export const MAX_COMPARISON_TRACES = 15; // The engine accepts 16 traces, including Whole stage.

function tracesFor(config: HarmonicsConfig, compare: HarmCompare, presets: HarmonicsPreset[], circuitPresets: readonly CircuitPreset[]) {
  if (compare === "stage") return [];
  const isolated = compare === "alone";
  return (pathFromConfig(config)?.devices ?? []).flatMap((device) => {
    if (!device.id) return [];
    const name = harmonicsDeviceName(device, presets, circuitPresets);
    const trace: HarmonicsSpectrumTrace = { kind: "device", device: device.id, isolated };
    return [{ trace, label: isolated ? `${name} alone` : `After ${name}` }];
  });
}

/** The engine's spectrum of `config` for the tone, refreshed shortly after each change. */
function useSpectrum(config: HarmonicsConfig, freq: number, level: number, traces: HarmonicsSpectrumTrace[], rate: number | null, skip: boolean, following: boolean) {
  const st = store();
  const [result, setResult] = useState<{ tracesKey: string; key: string; data: HarmonicsSpectrum } | null>(null);
  const [failure, setFailure] = useState<{ key: string; message: string } | null>(null);
  const [requests] = useState(() => spectrumRequests<HarmonicsSpectrum>(
    (request, data) => {
      if (request.rate !== null && data.rate_hz !== request.rate) return;
      setResult({ tracesKey: request.tracesKey, key: request.key, data });
      setFailure(null);
    },
    (request, error) => setFailure({ key: request.key, message: errorText(error) }),
  ));
  // The master volume drives the path: the spectrum is at the volume now.
  const volume = useApp((a) => readoutVolumeKey(config, a.status?.volume?.volume_db));
  // A landing output calibration for the load moves the level heard.
  const loadCal = useApp((a) => JSON.stringify(a.status?.load_calibration?.map((s) => s?.load_calibration_db) ?? null));
  // Another source word moves the floor.
  const sourceBits = useApp((a) => a.status?.source_bits ?? null);
  const tracesKey = JSON.stringify(traces);
  const context = JSON.stringify([config, tracesKey, volume, rate, loadCal, sourceBits]);
  const key = JSON.stringify([context, freq, level]);
  useEffect(() => () => requests.update(null), [requests]);
  useEffect(() => {
    requests.update(skip ? null : {
      context,
      tracesKey,
      rate,
      key,
      following,
      send: (current) => st.harmonicsSpectrum(config, freq, level, traces, current),
    });
    // The serialized keys include the request inputs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [context, key, skip, following, requests, st]);
  // The last plot stays up until the next one lands (the same lines, so each
  // keeps its label), so nothing blanks out between edits or followed moves.
  const data = !skip && result?.tracesKey === tracesKey && (rate === null || result.data.rate_hz === rate) ? result.data : null;
  const error = !skip && failure?.key === key ? failure.message : null;
  return { data, error, updating: !skip && !error && (!data || result?.key !== key) };
}

/** Most bins a zoomed plot fetches at once (the engine sends up to 8192). */
const ZOOM_BINS = 6000;
/** Wait for zoom and pan to settle before fetching bins, ms. */
const ZOOM_SETTLE_MS = 250;

/**
 * The range (low, high Hz) whose bins a view needs, or null when the
 * plotted points already show every bin there (or it holds too many): when
 * zoomed in, a point would span more than a bin. Half a view to either side,
 * so a small pan needs nothing new.
 */
export function zoomRange(view: { x0: number; x1: number }, data: HarmonicsSpectrum): [number, number] | null {
  const nyq = data.rate_hz / 2;
  const x0 = Math.max(view.x0, 0);
  const x1 = Math.min(view.x1, nyq);
  if (x1 <= x0) return null;
  const bins = (x1 - x0) / data.bin_hz;
  const points = data.freqs_hz.filter((f) => f >= x0 && f <= x1).length;
  if (bins <= points || bins > ZOOM_BINS / 2) return null;
  const pad = Math.min(x1 - x0, ZOOM_BINS * data.bin_hz - (x1 - x0)) / 2;
  return [Math.max(0, x0 - pad), Math.min(nyq, x1 + pad)];
}

/** Whether fetched `bins` reach both ends of the view (DC and above Nyquist hold none). */
function covers(bins: HarmonicsSpectrumBins, view: { x0: number; x1: number }): boolean {
  const len = bins.lines.find((l) => l)?.length ?? 0;
  const half = bins.bin_hz / 2;
  const lo = bins.first_bin * bins.bin_hz;
  const hi = (bins.first_bin + len - 1) * bins.bin_hz;
  return len > 0 && lo <= Math.max(view.x0, bins.bin_hz) + half && hi >= Math.min(view.x1, bins.rate_hz / 2) - half;
}

/**
 * Each line's bins over a zoomed view, from the engine's cache, fetched once
 * zoom and pan settle; null when zoomed out (the plotted points show it) or
 * until they land. A response for other data is dropped.
 */
function useSpectrumBins(config: HarmonicsConfig, freq: number, level: number, traces: HarmonicsSpectrumTrace[], data: HarmonicsSpectrum | null, settled: boolean, view: { x0: number; x1: number }) {
  const st = store();
  const [zoom, setZoom] = useState<{ data: HarmonicsSpectrum; bins: HarmonicsSpectrumBins } | null>(null);
  const want = data && settled ? zoomRange(view, data) : null;
  const shown = want && zoom && zoom.data === data && covers(zoom.bins, view) ? zoom.bins : null;
  const fetch = want && !shown ? want : null;
  useEffect(() => {
    if (!fetch || !data) return;
    let live = true;
    const timer = setTimeout(() => {
      st.harmonicsSpectrumBins(config, freq, level, traces, fetch, () => live).then(
        (bins) => {
          if (live && bins.rate_hz === data.rate_hz && bins.freq_hz === data.freq_hz && bins.lines.length === data.lines.length) setZoom({ data, bins });
        },
        () => undefined,
      );
    }, ZOOM_SETTLE_MS);
    return () => {
      live = false;
      clearTimeout(timer);
    };
    // The data stands for the config, tone and traces it was fetched for.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, fetch?.[0], fetch?.[1], st]);
  return shown;
}

/** The spectrum's x span for a preset (Nyquist: up to half the output rate; a linear axis starts at 0 Hz). */
export function xPresetRange(p: XPreset, scale: XScale, nyq: number): { x0: number; x1: number } {
  const { lo, hi } = xPresetSpan(p, nyq);
  return { x0: scale === "log" ? lo : 0, x1: hi };
}

/** The y span of a preset: +5 dBr down to −160, −200, or a little under the output word's floor (Fit). */
export function yPresetRange(p: YPreset, floorDb: number): { y0: number; y1: number } {
  const y0 = p === "160" ? -160 : p === "200" ? -200 : Math.max(-250, Math.floor((floorDb - 10) / 10) * 10);
  return { y0, y1: 5 };
}

/** The default view: +5 to −160 dBr over 20 Hz–20 kHz (0 Hz on a linear axis). */
export function spectrumHome(scale: XScale): ViewRange {
  return { ...xPresetRange("audio", scale, 48000), ...yPresetRange("160", 0) };
}

/** The view after a scale change: x starts at 0 Hz on a linear axis, at 10 or 20 Hz (or where it was) on a log one. */
export function viewForScale(v: ViewRange, scale: XScale): ViewRange {
  if (scale === "lin") return { ...v, x0: 0 };
  return { ...v, x0: v.x0 > 0 ? v.x0 : v.x1 >= 100000 ? 10 : 20 };
}

/** A view that reached the old Nyquist follows the new one (another output rate); any other stays. */
export function followNyquist(v: ViewRange, oldNyq: number, nyq: number): ViewRange {
  return Math.abs(v.x1 - oldNyq) < 1e-6 ? { ...v, x1: nyq } : v;
}

/**
 * The spectrum's state. Its settings (tone, level, lines, scale, view) live
 * in the app store, so they survive leaving the page and, per viewer,
 * restarts; only the data is fetched again.
 */
export function useSpectrumState(config: HarmonicsConfig, presets: HarmonicsPreset[], circuitPresets: readonly CircuitPreset[], skip: boolean) {
  const st = store();
  const prefs = useApp((a) => a.harmGraph);
  const { level, compare, scale } = prefs;
  const rate = useApp((a) => a.status?.output_rate || null);
  // harmonics_spectrum accepts fundamental frequencies up to 45% of the output rate.
  const maxFreq = rate === null ? 20000 : Math.min(20000, Math.floor(rate * 0.45));
  const freq = Math.min(prefs.freq, maxFreq);
  const setFreq = (f: number) => st.setHarmGraph({ freq: f });
  const setLevel = (l: number) => st.setHarmGraph({ level: l });
  const setCompare = (c: HarmCompare) => st.setHarmGraph({ compare: c });
  const [stats, setStatsState] = useState(() => loadFlag(STATS_KEY, true));
  const activeCount = pathFromConfig(config)?.devices.length ?? 0;
  const effCompare: HarmCompare = activeCount < 2 ? "stage" : compare;
  const tracked = useMemo(() => tracesFor(config, effCompare, presets, circuitPresets), [config, effCompare, presets, circuitPresets]);
  const [tracePage, setTracePage] = useState(0);
  const tracePages = Math.max(1, Math.ceil(tracked.length / MAX_COMPARISON_TRACES));
  const shownPage = Math.min(tracePage, tracePages - 1);
  const named = useMemo(() => [
    ...tracked.slice(shownPage * MAX_COMPARISON_TRACES, (shownPage + 1) * MAX_COMPARISON_TRACES),
    { trace: { kind: "stage" } as const, label: "Whole stage" },
  ], [tracked, shownPage]);
  const traces = useMemo(() => named.map((n) => n.trace), [named]);
  const { data, error, updating } = useSpectrum(config, freq, level, traces, rate, skip, prefs.followSpec !== "off");
  const nyq = rate !== null ? rate / 2 : data ? data.rate_hz / 2 : prefs.nyq;
  const last = data?.lines[data.lines.length - 1];
  const stageLine = last?.failure ? undefined : last;
  const floor = stageLine?.floor_db ?? -170;
  const home = useMemo(() => spectrumHome(scale), [scale]);
  const limits: ViewLimits = { x0: scale === "log" ? 10 : 0, x1: Math.max(nyq, 100000), y0: -260, y1: 20, minSpanX: scale === "log" ? 1.05 : 10, minSpanY: Math.max(1, DEFAULT_MIN_SPAN_Y_DB) };
  const view = prefs.view ?? home;
  const zoom = useSpectrumBins(config, freq, level, traces, data, !updating && !error, view);
  const setView = (v: ViewRange) => st.setHarmGraph({ view: sameView(v, home) ? null : v, nyq });
  const setScale = (sc: XScale) => {
    const next = spectrumHome(sc);
    const v = prefs.view ? viewForScale(prefs.view, sc) : null;
    st.setHarmGraph({ scale: sc, view: v && !sameView(v, next) ? v : null });
  };
  // Another output rate: a view up to Nyquist follows it.
  useEffect(() => {
    const p = st.getState().harmGraph;
    if (p.nyq === nyq) return;
    st.setHarmGraph({ nyq, view: p.view ? followNyquist(p.view, p.nyq, nyq) : null });
  }, [nyq, st]);
  const setStats = (v: boolean) => {
    setStatsState(v);
    saveFlag(STATS_KEY, v);
  };
  return { tracePages, shownPage, setTracePage, comparisonCount: tracked.length, freq, maxFreq, setFreq, level, setLevel, effCompare, setCompare, scale, setScale, view, setView, home, limits, nyq, floor, data, zoom, error, updating, named, stageLine, activeCount, stats, setStats };
}

export type SpectrumState = ReturnType<typeof useSpectrumState>;

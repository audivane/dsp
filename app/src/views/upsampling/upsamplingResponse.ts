import { useCallback, useEffect, useRef, useState } from "react";
import { DaemonError, ErrorCode } from "../../api/transport";
import type { ResponseWindow, ResponseWindowRequest, UpsamplerConfig, UpsamplerResponse } from "../../api/types";
import { nextWindowToFetch, sameWindow } from "../../lib/upsampling/upsamplerPlot";
import { errorText } from "../../store/shared";

type MeasureResponse = (config: UpsamplerConfig | null, sourceRate: number, window?: ResponseWindowRequest, stage?: number | null) => Promise<UpsamplerResponse>;

const RESPONSE_DEBOUNCE_MS = 140;
const WINDOW_DEBOUNCE_MS = 220;

function superseded(e: unknown): boolean {
  return e instanceof DaemonError && e.code === ErrorCode.SUPERSEDED;
}

/** Debounce the base measurement and ignore a reply after its effect is replaced. */
function scheduleBaseResponse(
  send: () => Promise<UpsamplerResponse>,
  onResponse: (response: UpsamplerResponse) => void,
  onError: (message: string) => void,
): () => void {
  let current = true;
  const timer = setTimeout(() => {
    void send()
      .then((response) => {
        if (current) onResponse(response);
      })
      .catch((e: unknown) => {
        if (!current || superseded(e)) return;
        onError(e instanceof DaemonError && e.code === ErrorCode.TIMEOUT
          ? "Filter measurement timed out (long filters can take a while)."
          : errorText(e));
      });
  }, RESPONSE_DEBOUNCE_MS);
  return () => {
    current = false;
    clearTimeout(timer);
  };
}

/**
 * Keep the last completed measurement visible while its replacement is
 * pending. `stage` measures one stage of a tunable cascade alone.
 */
export function useUpsamplingResponse(
  config: UpsamplerConfig | null,
  deviceKey: string,
  sourceRate: number,
  measure: MeasureResponse,
  stage: number | null = null,
) {
  const designKey = config ? JSON.stringify(config) + deviceKey : "";
  const key = `${designKey}@${sourceRate}${stage === null ? "" : `#${stage}`}`;
  const stageRef = useRef(stage);
  stageRef.current = stage;
  const configRef = useRef(config);
  configRef.current = config;
  const [result, setResult] = useState<{ response: UpsamplerResponse; key: string } | null>(null);
  const [loading, setLoading] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [retryTick, setRetryTick] = useState(0);
  const retry = () => setRetryTick((n) => n + 1);

  useEffect(() => {
    const config = configRef.current;
    if (!config) return;
    setLoading(true);
    setErr(null);
    return scheduleBaseResponse(
      () => measure(config, sourceRate, undefined, stageRef.current),
      (response) => {
        setResult({ response, key });
        setLoading(false);
      },
      (message) => {
        setErr(message);
        setLoading(false);
      },
    );
  }, [key, sourceRate, measure, retryTick]);

  const fetchWindow = useCallback((request: ResponseWindowRequest) => measure(configRef.current, sourceRate, request, stageRef.current), [measure, sourceRate]);
  return {
    response: result?.response ?? null,
    responseKey: result?.key ?? "",
    current: result?.key === key,
    loading,
    err,
    retry,
    fetchWindow,
  };
}

type WindowSelection = { key: string; req: ResponseWindowRequest };
type CachedWindow = WindowSelection & { win: ResponseWindow };

export async function fetchResponseWindow(
  selection: WindowSelection,
  send: (req: ResponseWindowRequest) => Promise<UpsamplerResponse>,
  isWanted: (selection: WindowSelection) => boolean,
  onWindow: (window: CachedWindow) => void,
  onRefused: (selection: WindowSelection) => void,
): Promise<void> {
  try {
    const { window } = await send(selection.req);
    if (window && isWanted(selection)) onWindow({ ...selection, win: window });
  } catch (e: unknown) {
    // Superseded by a newer call: try again; refused: wait for a new selection.
    if (!superseded(e)) onRefused(selection);
  }
}

/** Fetch one denser transition window at a time, after the current base measurement. */
export function useResponseWindow(
  base: UpsamplerResponse | null,
  baseKey: string,
  ready: boolean,
  wanted: ResponseWindowRequest | null,
  fetchWindow: (w: ResponseWindowRequest) => Promise<UpsamplerResponse>,
): ResponseWindow | null {
  const [window, setWindow] = useState<CachedWindow | null>(null);
  const [failed, setFailed] = useState<WindowSelection | null>(null);
  const inflight = useRef(false);
  const [tick, setTick] = useState(0);
  const selection = useRef({ baseKey, wanted });
  selection.current = { baseKey, wanted };

  const lo = wanted?.f_lo_hz;
  const hi = wanted?.f_hi_hz;
  const points = wanted?.points;
  useEffect(() => {
    if (!base || !ready || inflight.current || lo === undefined || hi === undefined || points === undefined) return;
    const req = { f_lo_hz: lo, f_hi_hz: hi, points };
    if (!nextWindowToFetch({ trans: req }, { trans: window }, { trans: failed }, baseKey)) return;
    const timer = setTimeout(() => {
      inflight.current = true;
      void fetchResponseWindow(
        { key: baseKey, req },
        fetchWindow,
        ({ key, req }) => selection.current.baseKey === key && sameWindow(selection.current.wanted, req),
        setWindow,
        setFailed,
      ).finally(() => {
        inflight.current = false;
        setTick((t) => t + 1);
      });
    }, WINDOW_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [base, baseKey, ready, lo, hi, points, window, failed, tick, fetchWindow]);

  return window && window.key === baseKey && wanted !== null ? window.win : null;
}

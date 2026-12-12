import { afterEach, describe, expect, it, vi } from "vitest";
import { MockTransport } from "../../api/mock/mock";
import { DaemonError, ErrorCode } from "../../api/transport";
import type { ResponseWindow, UpsamplerResponse } from "../../api/types";
import { nextWindowToFetch, sameWindow } from "../../lib/upsampling/upsamplerPlot";
import { fetchResponseWindow, scheduleBaseResponse } from "./upsamplingResponse";

const req = { f_lo_hz: 20_000, f_hi_hz: 24_000, points: 1200 };
const selection = { key: "saved@48000", req };
const zoom: ResponseWindow = { f_lo_hz: 20_000, f_hi_hz: 24_000, freqs_hz: [20_000, 24_000], magnitude_db: [0, -60] };

async function responseAt(sourceRate: number): Promise<UpsamplerResponse> {
  return new MockTransport().upsamplerResponse({ target: "off", preset: null, design: null }, sourceRate);
}

function pendingResponse() {
  let resolve!: (response: UpsamplerResponse) => void;
  const promise = new Promise<UpsamplerResponse>((done) => { resolve = done; });
  return { promise, resolve };
}

afterEach(() => vi.useRealTimers());

describe("upsampling response requests", () => {
  it("ignores a base response for the old rate after the next request starts", async () => {
    const oldResponse = await responseAt(44100);
    const newResponse = await responseAt(48000);
    vi.useFakeTimers();
    const old = pendingResponse();
    const oldSend = vi.fn(() => old.promise);
    const onResponse = vi.fn();
    const onError = vi.fn();
    const cancelOld = scheduleBaseResponse(oldSend, onResponse, onError);
    await vi.advanceTimersByTimeAsync(140);
    expect(oldSend).toHaveBeenCalledOnce();

    cancelOld();
    scheduleBaseResponse(async () => newResponse, onResponse, onError);
    await vi.advanceTimersByTimeAsync(140);
    old.resolve(oldResponse);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResponse.mock.calls).toEqual([[newResponse]]);
    expect(onError).not.toHaveBeenCalled();
  });

  it("ignores a zoom reply when the selected window has moved", async () => {
    const base = await responseAt(48000);
    const pending = pendingResponse();
    const onWindow = vi.fn();
    const onRefused = vi.fn();
    let wanted = req;
    const result = fetchResponseWindow(
      selection,
      () => pending.promise,
      (asked) => asked.key === selection.key && sameWindow(wanted, asked.req),
      onWindow,
      onRefused,
    );
    wanted = { ...req, f_lo_hz: 21_000 };
    pending.resolve({ ...base, window: zoom });
    await result;
    expect(onWindow).not.toHaveBeenCalled();
    expect(onRefused).not.toHaveBeenCalled();
  });

  it("skips a refused window for the same design and rate and retries superseded windows", async () => {
    const onWindow = vi.fn();
    const onRefused = vi.fn();
    const send = vi.fn()
      .mockRejectedValueOnce(new DaemonError(ErrorCode.SUPERSEDED, "Superseded"))
      .mockRejectedValueOnce(new DaemonError(ErrorCode.INVALID_PARAMS, "Window refused"));

    await fetchResponseWindow(selection, send, () => true, onWindow, onRefused);
    expect(onRefused).not.toHaveBeenCalled();
    await fetchResponseWindow(selection, send, () => true, onWindow, onRefused);
    expect(onRefused).toHaveBeenCalledExactlyOnceWith(selection);
    expect(onWindow).not.toHaveBeenCalled();

    const failed = { trans: onRefused.mock.calls[0][0] };
    const empty = { trans: null };
    expect(nextWindowToFetch({ trans: req }, empty, failed, selection.key)).toBeNull();
    expect(nextWindowToFetch({ trans: { ...req, f_lo_hz: 21_000 } }, empty, failed, selection.key)).toBe("trans");
    expect(nextWindowToFetch({ trans: req }, empty, failed, "saved@44100")).toBe("trans");
    expect(nextWindowToFetch({ trans: req }, empty, failed, "edited@48000")).toBe("trans");
  });

  it("caches a completed window by design, source rate and request bounds", async () => {
    const response = await responseAt(48000);
    const onWindow = vi.fn();
    const onRefused = vi.fn();
    await fetchResponseWindow(selection, async () => ({ ...response, window: zoom }), () => true, onWindow, onRefused);
    expect(onWindow).toHaveBeenCalledExactlyOnceWith({ ...selection, win: zoom });
    expect(onRefused).not.toHaveBeenCalled();

    const cached = { trans: onWindow.mock.calls[0][0] };
    const empty = { trans: null };
    expect(nextWindowToFetch({ trans: { ...req } }, cached, empty, selection.key)).toBeNull();
    expect(nextWindowToFetch({ trans: { ...req, points: 600 } }, cached, empty, selection.key)).toBe("trans");
    expect(nextWindowToFetch({ trans: req }, cached, empty, "saved@44100")).toBe("trans");
  });
});

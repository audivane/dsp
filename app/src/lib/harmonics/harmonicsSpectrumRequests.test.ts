import { afterEach, describe, expect, it, vi } from "vitest";
import { spectrumRequests } from "./harmonicsSpectrumRequests";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}

function harness() {
  vi.useFakeTimers();
  const onResult = vi.fn();
  const onError = vi.fn();
  const queue = spectrumRequests<number>(onResult, onError);
  const enqueue = (key: string, context = "wiring-A", following = true) => {
    const reply = deferred<number>();
    const send = vi.fn(() => reply.promise);
    const request = { context, tracesKey: "traces", rate: 192000, key, following, send };
    queue.update(request);
    return { request, send, ...reply };
  };
  return { onResult, onError, queue, enqueue };
}

afterEach(() => vi.useRealTimers());

describe("spectrum requests", () => {
  it("publishes the running followed tone and sends only the newest waiting tone", async () => {
    const { enqueue, onResult } = harness();
    const first = enqueue("first");
    await vi.advanceTimersByTimeAsync(200);
    const dropped = enqueue("dropped");
    await vi.advanceTimersByTimeAsync(1250);
    const latest = enqueue("latest");
    await vi.advanceTimersByTimeAsync(1250);
    expect(first.send).toHaveBeenCalledOnce();
    expect(dropped.send).not.toHaveBeenCalled();
    expect(latest.send).not.toHaveBeenCalled();

    first.resolve(1);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResult).toHaveBeenNthCalledWith(1, first.request, 1);
    expect(dropped.send).not.toHaveBeenCalled();
    expect(latest.send).toHaveBeenCalledOnce();
    latest.resolve(3);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResult).toHaveBeenNthCalledWith(2, latest.request, 3);
  });

  it("discards a response for old wiring, then discards one after disabling analysis", async () => {
    const { enqueue, onResult, onError, queue } = harness();
    const old = enqueue("old");
    await vi.advanceTimersByTimeAsync(200);
    const latest = enqueue("latest", "wiring-B");
    old.resolve(1);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResult).not.toHaveBeenCalled();
    expect(latest.send).toHaveBeenCalledOnce();
    queue.update(null);
    latest.reject(new Error("late"));
    await vi.advanceTimersByTimeAsync(0);
    expect(onError).not.toHaveBeenCalled();
  });

  it("delivers only the current manual request and recovers from a stale rejection", async () => {
    const { enqueue, onResult, onError } = harness();
    const first = enqueue("first", "wiring-A", false);
    await vi.advanceTimersByTimeAsync(200);
    const second = enqueue("second", "wiring-A", false);
    first.resolve(1);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResult).not.toHaveBeenCalled();

    const last = enqueue("last", "wiring-A", false);
    second.reject(new Error("stale"));
    await vi.advanceTimersByTimeAsync(0);
    expect(onError).not.toHaveBeenCalled();
    last.resolve(3);
    await vi.advanceTimersByTimeAsync(0);
    expect(onResult).toHaveBeenCalledWith(last.request, 3);
  });
});

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FileStream } from "./stream";

const rate = 44100;
function deferred() {
  let resolve!: (value: Float32Array) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<Float32Array>((ok, fail) => {
    resolve = ok;
    reject = fail;
  });
  return { promise, resolve, reject };
}
class Source {
  buffer!: AudioBuffer;
  loop = false;
  onended: (() => void) | null = null;
  start = vi.fn<(time: number, offset: number) => void>();
  stop = vi.fn();
  connect = vi.fn();
  disconnect = vi.fn();
  get time() {
    return this.start.mock.calls[0][0];
  }
}

class Context {
  currentTime = 0;
  sources: Source[] = [];
  gain = { value: 1, setTargetAtTime: vi.fn() };
  createGain = () => ({ gain: this.gain, connect: vi.fn(), disconnect: vi.fn() });
  resume = vi.fn(async () => {});
  close = vi.fn(async () => {});
  createBufferSource() {
    const source = new Source();
    this.sources.push(source);
    return source;
  }
  createBuffer(channels: number, count: number, sampleRate: number) {
    if (sampleRate > 192000) throw Error();
    const data = Array.from({ length: channels }, () => new Float32Array(count));
    return { sampleRate, length: count, getChannelData: (channel: number) => data[channel] };
  }
}

function stereo(start: number, count: number) {
  const samples = new Float32Array(2 * count);
  samples.set([start + 1, -1]);
  return samples;
}

let context: Context;
let read: ReturnType<typeof vi.fn<(start: number, count: number) => Promise<Float32Array>>>;
let error: ReturnType<typeof vi.fn<(message: string) => void>>;
let stream: FileStream;
beforeEach(() => {
  vi.useFakeTimers();
  context = new Context();
  vi.stubGlobal(
    "AudioContext",
    class {
      constructor() {
        return context;
      }
    },
  );
  read = vi.fn(async (start, count) => stereo(start, count));
  error = vi.fn();
  stream = new FileStream(rate, rate * 20, read, error);
});
afterEach(() => {
  stream.dispose();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});
const flush = () => vi.advanceTimersByTimeAsync(0);

it("queues bounded stereo buffers on one clock and refills from ended events", async () => {
  expect(context.resume).not.toHaveBeenCalled();
  await stream.play();
  expect(context.gain.value).toBeCloseTo(10 ** (-18 / 20));
  stream.setVolume(-6);
  expect(context.gain.setTargetAtTime).toHaveBeenCalledWith(10 ** (-6 / 20), 0, 0.005);
  expect(read.mock.calls).toEqual([
    [0, rate],
    [rate, rate],
    [2 * rate, rate],
  ]);
  const [a, b, c] = context.sources;
  expect(b.buffer.sampleRate).toBe(rate);
  expect(b.buffer.getChannelData(0)[0]).toBe(rate + 1);
  expect(b.buffer.getChannelData(1)[0]).toBe(-1);
  expect(b.time).toBe(a.time + 1);
  expect(c.time).toBe(b.time + 1);
  context.currentTime = c.time + 0.25;
  expect(stream.position()).toBe(2.25);
  a.onended!();
  b.onended!();
  await flush();
  expect(context.sources[4].time).toBe(c.time + 2);
  stream.pause();
  expect(stream.position()).toBe(2.25);
  expect(c.stop).toHaveBeenCalledOnce();
  context.currentTime = 9;
  await stream.play();
  expect(read.mock.calls[5][0]).toBe(2.25 * rate);
  stream.seek(0);
  await flush();
  expect(read).toHaveBeenCalledTimes(8);
  expect(context.sources.at(-3)?.buffer).toBe(a.buffer);
});

it("plays the exact tail once and rewinds on replay", async () => {
  stream.seek(19.5);
  await stream.play();
  expect(read.mock.calls).toEqual([[19.5 * rate, rate / 2]]);
  context.currentTime = 1;
  context.sources[0].onended!();
  expect(stream.playing).toBe(false);
  expect(stream.position()).toBe(20);
  await stream.play();
  expect(stream.position()).toBe(0);
});

it("loops subsecond ranges natively from an interior offset", async () => {
  stream.setLoop([3, 3.5]);
  stream.seek(3.25);
  await stream.play();
  const [source] = context.sources;
  expect(source.loop).toBe(true);
  expect(source.start).toHaveBeenCalledWith(source.time, 0.25);
  expect(read.mock.calls).toEqual([[3 * rate, rate / 2]]);
  context.currentTime = source.time + 12.375;
  expect(stream.position()).toBe(Math.round(3.125 * rate) / rate);
  stream.setLoop(null);
  await flush();
  expect(source.stop).toHaveBeenCalledOnce();
  expect(stream.position()).toBe(Math.round(3.125 * rate) / rate);
});

it("uses cached chunks at long loop boundaries", async () => {
  stream.setLoop([1, 2.25]);
  await stream.play();
  const [a, , wrap] = context.sources;
  expect(wrap.time).toBe(a.time + 1.25);
  expect(wrap.buffer).toBe(a.buffer);
  expect(read).toHaveBeenCalledTimes(2);
  context.currentTime = wrap.time + 0.25;
  expect(stream.position()).toBe(1.25);
});

it("retains a 30 second stereo loop at 48 kHz through a full replay", async () => {
  stream = new FileStream(48000, 48000 * 30, read, error);
  stream.setLoop([0, 30]);
  await stream.play();
  for (let i = 0; i < 57; i++) {
    context.currentTime = context.sources[i].time + 1;
    context.sources[i].onended!();
    await flush();
  }
  expect(context.sources).toHaveLength(60);
  expect(context.sources[59].buffer).toBe(context.sources[29].buffer);
  expect(read).toHaveBeenCalledTimes(30);
});

it("evicts the least recently played PCM when the byte budget fills", async () => {
  // 16 MiB holds ten full seconds at 192 kHz.
  const hz = 192000;
  stream = new FileStream(hz, hz * 20, read, error);
  await stream.play();
  for (const time of [3, 6, 7, 0, 8]) {
    stream.seek(time);
    await flush();
  }
  expect(read).toHaveBeenCalledTimes(11);
  stream.seek(0);
  await flush();
  expect(read).toHaveBeenCalledTimes(11);
  stream.seek(3);
  await flush();
  expect(read.mock.calls[11]).toEqual([3 * hz, hz]);
});

it("coalesces seeks and ignores stale failures", async () => {
  const pending = deferred();
  read.mockReturnValueOnce(pending.promise);
  const playing = stream.play();
  await flush();
  stream.seek(4);
  stream.seek(7);
  await flush();
  expect(read).toHaveBeenCalledOnce();
  pending.reject(Error("old"));
  await playing;
  await flush();
  expect(error).not.toHaveBeenCalled();
  expect(context.sources[0].buffer.getChannelData(0)[0]).toBe(rate * 7 + 1);
});

it("holds the playhead through starvation and schedules the missing frame", async () => {
  const pending = deferred();
  read.mockResolvedValueOnce(stereo(0, rate)).mockReturnValueOnce(pending.promise);
  const playing = stream.play();
  await flush();
  context.currentTime = 3;
  context.sources[0].onended!();
  expect(stream.position()).toBe(1);
  pending.resolve(stereo(rate, rate));
  await playing;
  expect(context.sources[1].time).toBeGreaterThan(3);
  expect(stream.position()).toBe(1);
});

it("closes once and never schedules after disposal", async () => {
  const pending = deferred();
  read.mockReturnValueOnce(pending.promise);
  const playing = stream.play();
  await flush();
  stream.dispose();
  await playing;
  expect(vi.getTimerCount()).toBe(0);
  pending.resolve(stereo(0, rate));
  await stream.play();
  stream.dispose();
  expect(context.close).toHaveBeenCalledOnce();
  expect(context.sources).toHaveLength(0);
  expect(error).not.toHaveBeenCalled();
});

it("stops on stalled reads, incomplete data or unsupported rates", async () => {
  read.mockReturnValueOnce(new Promise(() => {}));
  const playing = stream.play();
  await vi.advanceTimersByTimeAsync(10_000);
  await playing;
  expect(stream.playing).toBe(false);
  expect(error).toHaveBeenCalledWith(expect.stringMatching(/timed out/));
  read.mockResolvedValueOnce(new Float32Array(1));
  await stream.play();
  expect(error).toHaveBeenCalledWith(expect.stringMatching(/Incomplete/));
  stream.dispose();
  stream = new FileStream(384000, 500, read, error);
  await stream.play();
  expect(error).toHaveBeenCalledWith(expect.stringMatching(/384000/));
  expect(context.sources).toHaveLength(0);
});

it("opens the current output afresh after a failed device start", async () => {
  const old = context;
  old.resume.mockRejectedValueOnce(Error("Failed to start the audio device"));
  await stream.play();
  expect(error).toHaveBeenCalledWith(expect.stringContaining("default playback device"));
  expect(old.close).toHaveBeenCalledOnce();
  expect(stream.playing).toBe(false);
  context = new Context();
  await stream.play();
  expect(context.resume).toHaveBeenCalledOnce();
  expect(context.sources.length).toBeGreaterThan(0);
});

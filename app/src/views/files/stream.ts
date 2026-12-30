interface Segment {
  source: AudioBufferSourceNode;
  when: number;
  start: number;
  end: number;
}

const DEPTH = 3;
// Stereo float PCM. Also cap entry overhead for very short tails.
const CACHE_FRAMES = (16 * 1024 * 1024) / (2 * Float32Array.BYTES_PER_ELEMENT);
const CACHE_ENTRIES = 128;
const TIMEOUT_MS = 10_000;

async function withTimeout<T>(work: Promise<T>, signal: AbortSignal): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let cancel!: () => void;
  try {
    return await Promise.race([
      work,
      new Promise<never>((_, reject) => {
        cancel = () => reject(Error("File closed."));
        signal.addEventListener("abort", cancel, { once: true });
        timer = setTimeout(() => reject(Error("Audio playback timed out.")), TIMEOUT_MS);
      }),
    ]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener("abort", cancel);
  }
}

/** One immutable file per stream. Only play() opens the output device. */
export class FileStream {
  private context?: AudioContext;
  private gain?: GainNode;
  private volume = 10 ** (-18 / 20);
  private loop: [number, number] | null = null;
  private cursor = 0;
  private queue: Segment[] = [];
  private cache = new Map<string, AudioBuffer>();
  private cachedFrames = 0;
  private generation = 0;
  private active = false;
  private readonly lifetime = new AbortController();
  private filling = false;
  private ready = false;

  constructor(
    private readonly rate: number,
    private readonly frames: number,
    private readonly read: (start: number, frames: number) => Promise<Float32Array>,
    private readonly onError: (message: string) => void,
  ) {}

  get playing() {
    return this.active;
  }

  private currentFrame() {
    const now = this.context?.currentTime ?? 0;
    // Ended events can reach the main thread several buffers late.
    for (let i = this.queue.length - 1; i >= 0; i--) {
      const { when, start, end, source } = this.queue[i];
      if (now < when) continue;
      const frame = start + Math.round((now - when) * this.rate);
      if (source.loop && this.loop) {
        const [a, b] = this.loop;
        return a + ((frame - a) % (b - a));
      }
      return Math.min(end, frame);
    }
    return this.cursor;
  }

  position() {
    return this.currentFrame() / this.rate;
  }

  async play(): Promise<void> {
    if (this.lifetime.signal.aborted || this.active) return;
    const generation = ++this.generation;
    this.active = true;
    let opening = false;
    try {
      if (!Number.isSafeInteger(this.rate) || this.rate <= 0 || !Number.isSafeInteger(this.frames) || this.frames <= 0) {
        throw Error("Invalid audio file length or sample rate.");
      }
      if (this.cursor >= (this.loop?.[1] ?? this.frames)) this.cursor = this.loop?.[0] ?? 0;
      opening = true;
      if (this.context?.state === "closed") this.releaseOutput();
      if (!this.context) {
        const context = new AudioContext();
        this.context = context;
        this.gain = context.createGain();
        this.gain.gain.value = this.volume;
        this.gain.connect(context.destination);
      }
      await withTimeout(this.context.resume(), this.lifetime.signal);
      if (generation !== this.generation) return;
      opening = false;
      this.ready = true;
      await this.fill();
    } catch (error) {
      if (opening && generation === this.generation) {
        // WebKit may leave a rejected output context suspended indefinitely.
        // The next user gesture must try the current system device afresh.
        this.releaseOutput();
        if (error instanceof Error && /failed to start the audio device/i.test(error.message)) {
          error = Error("System output unavailable. Check the default playback device, then press Play again.");
        }
      }
      this.fail(generation, error);
    }
  }

  pause() {
    this.cursor = this.currentFrame();
    this.generation++;
    this.active = this.ready = false;
    for (const { source } of this.queue) {
      source.onended = null;
      source.stop();
      source.disconnect();
    }
    this.queue = [];
  }

  private frame(seconds: number) {
    return Math.max(0, Math.min(this.frames, Math.round(seconds * this.rate)));
  }

  seek(seconds: number) {
    if (this.lifetime.signal.aborted || !Number.isFinite(seconds)) return;
    const resume = this.active;
    this.pause();
    const frame = this.frame(seconds);
    this.cursor = this.loop && (frame < this.loop[0] || frame >= this.loop[1]) ? this.loop[0] : frame;
    if (resume && this.cursor < this.frames) void this.play();
  }

  setLoop(range: [number, number] | null) {
    const a = range && this.frame(range[0]);
    const b = range && this.frame(range[1]);
    const next: [number, number] | null = a !== null && b !== null && b > a ? [a, b] : null;
    if (next?.[0] === this.loop?.[0] && next?.[1] === this.loop?.[1]) return;
    const position = this.position();
    this.loop = next;
    this.seek(position);
  }

  setVolume(db: number) {
    if (Number.isNaN(db)) return;
    this.volume = 10 ** (Math.min(0, db) / 20);
    if (this.gain && this.context) {
      this.gain.gain.setTargetAtTime(this.volume, this.context.currentTime, 0.005);
    }
  }

  dispose() {
    if (this.lifetime.signal.aborted) return;
    this.lifetime.abort();
    this.pause();
    this.cache.clear();
    this.cachedFrames = 0;
    this.releaseOutput();
  }

  private releaseOutput() {
    this.gain?.disconnect();
    void this.context?.close().catch(() => {});
    this.context = this.gain = undefined;
  }

  private fail(generation: number, error: unknown) {
    if (generation !== this.generation) return;
    this.pause();
    this.onError(error instanceof Error ? error.message : String(error));
  }

  private async buffer(context: AudioContext, start: number, count: number, generation: number) {
    const key = start + "/" + count;
    const cached = this.cache.get(key);
    if (cached) {
      this.cache.delete(key);
      this.cache.set(key, cached);
      return cached;
    }
    let buffer: AudioBuffer;
    try {
      // Web Audio converts from the file rate to the device rate.
      buffer = context.createBuffer(2, count, this.rate);
    } catch {
      throw Error(`Unsupported audio sample rate (${this.rate} Hz).`);
    }
    const data = await withTimeout(this.read(start, count), this.lifetime.signal);
    if (generation !== this.generation) return;
    if (data.length !== count * 2) throw Error("Incomplete stereo audio chunk.");
    const left = buffer.getChannelData(0);
    const right = buffer.getChannelData(1);
    for (let i = 0; i < count; i++) {
      left[i] = data[2 * i];
      right[i] = data[2 * i + 1];
      if (!Number.isFinite(left[i]) || !Number.isFinite(right[i])) throw Error("Invalid audio samples.");
    }
    if (count > CACHE_FRAMES) return buffer;
    while (this.cachedFrames + count > CACHE_FRAMES || this.cache.size >= CACHE_ENTRIES) {
      const [oldest, evicted] = this.cache.entries().next().value!;
      this.cache.delete(oldest);
      this.cachedFrames -= evicted.length;
    }
    this.cachedFrames += count;
    this.cache.set(key, buffer);
    return buffer;
  }

  // One reader across seeks. A pending read may finish, but only the latest
  // generation can schedule audio. Ended events replenish the lookahead.
  private async fill() {
    if (this.filling || !this.ready) return;
    const generation = this.generation;
    const context = this.context!;
    this.filling = true;
    try {
      while (this.queue.length < DEPTH) {
        const tail = this.queue.at(-1);
        const limit = this.loop?.[1] ?? this.frames;
        let start = tail?.end ?? this.cursor;
        if (start >= limit) {
          if (!this.loop) break;
          start = this.loop[0];
        }
        const repeat = !!this.loop && limit - this.loop[0] <= this.rate;
        const base = repeat ? this.loop![0] : start;
        const end = Math.min(base + this.rate, limit);
        const buffer = await this.buffer(context, base, end - base, generation);
        if (!buffer || generation !== this.generation) return;
        const source = context.createBufferSource();
        source.buffer = buffer;
        source.loop = repeat;
        source.connect(this.gain!);
        // After starvation re-anchor at the first unplayed frame.
        const planned = tail ? tail.when + (tail.end - tail.start) / this.rate : 0;
        const now = context.currentTime;
        const when = planned > now ? planned : now + 0.02;
        source.onended = () => {
          if (generation !== this.generation) return;
          source.disconnect();
          this.queue = this.queue.filter((item) => item.source !== source);
          this.cursor = this.loop && end === limit ? this.loop[0] : end;
          if (!this.loop && end === limit) this.pause();
          else void this.fill();
        };
        source.start(when, (start - base) / this.rate);
        this.queue.push({ source, when, start, end });
        if (repeat) break;
      }
    } catch (error) {
      this.fail(generation, error);
    } finally {
      this.filling = false;
      if (generation !== this.generation && this.ready) void this.fill();
    }
  }
}

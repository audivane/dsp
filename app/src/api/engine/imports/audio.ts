// Browser audio host for the io-web DAC:
//   audio_open(header_ptr, rate, channels) -> actual context rate (>0) or
//       negative error; blocks until the worklet is attached to the ring at
//       header_ptr. header_ptr == 0 probes a rate without attaching a worklet.
//   audio_close(header_ptr) -> detach the worklet for that ring.
//   audio_latency_frames() -> baseLatency + outputLatency at context rate.
//
// The engine calls these imports from wasm worker threads. createAudioImports
// runs in the worker and blocks on a SharedArrayBuffer reply while the page's
// main thread (AudioHost) owns the AudioContext, created in a user gesture.

import type { AudivaneImports, HostImportsContext } from './types';

export interface AudioRequestSink {
  postMessage(message: any): void;
}

export interface AudioHostPort {
  onmessage: ((ev: { data: any }) => void) | null;
}

export interface AudioHostOptions {
  /** URL of worklet.js (served same-origin, cross-origin isolated). */
  workletUrl?: string;
  /** Called when the AudioContext enters or leaves the suspended state. */
  onSuspendedChange?: (suspended: boolean) => void;
}

export interface AudioWorkerContext {
  memory: WebAssembly.Memory;
  /** Port (or send function) delivering requests to the page's AudioHost. */
  port?: AudioRequestSink;
  send?: (message: any) => void;
}

export interface AudioImports {
  audio_open(headerPtr: number, rate: number, channels: number): number;
  audio_close(headerPtr: number): void;
  audio_latency_frames(): number;
}

// Reply SAB layout (Int32Array):
//   0 status: 0 pending, 1 replied by the main thread, 2 abandoned by worker
//   1 reply value
//   2 gave-up flag: 1 once the worker abandoned the request on timeout
const REPLY_STATUS = 0;
const REPLY_VALUE = 1;
const REPLY_GAVE_UP = 2;

/** Worker-side imports: implementation of the `audivane` audio imports. */
export function createAudioImports(ctx: AudioWorkerContext): AudioImports {
  const memory = ctx.memory;
  const send = ctx.port ? (m: any) => ctx.port!.postMessage(m) : ctx.send;
  if (!send) {
    throw new Error('createAudioImports: ctx.port.postMessage or ctx.send is required');
  }
  const call = (kind: string, fields: Record<string, number> = {}): number => {
    const replySab = new SharedArrayBuffer(12);
    const reply = new Int32Array(replySab);
    const msg: any = { kind, ...fields, sab: memory.buffer, reply: replySab };
    send(msg);
    const deadline = Date.now() + 10000;
    for (;;) {
      const status = Atomics.load(reply, REPLY_STATUS);
      if (status === 1) return Atomics.load(reply, REPLY_VALUE) | 0;
      if (status === 2) return -99;
      const left = deadline - Date.now();
      if (left <= 0) {
        const prev = Atomics.compareExchange(reply, REPLY_STATUS, 0, 2);
        if (prev === 0) {
          Atomics.store(reply, REPLY_GAVE_UP, 1);
          return -99;
        }
        if (prev === 1) return Atomics.load(reply, REPLY_VALUE) | 0;
        return -99;
      }
      Atomics.wait(reply, REPLY_STATUS, 0, Math.min(left, 100));
    }
  };
  return {
    audio_open(headerPtr: number, rate: number, channels: number): number {
      return call('audio_open', {
        headerPtr: headerPtr >>> 0,
        rate: rate >>> 0,
        channels: channels >>> 0,
      });
    },
    audio_close(headerPtr: number): void {
      call('audio_close', { headerPtr: headerPtr >>> 0 });
    },
    audio_latency_frames(): number {
      return call('audio_latency_frames');
    },
  };
}

/** S5 registry adapter: expose the three audio imports through ctx.rpc so
 *  the main-thread EngineHost handlers (AudioHost.hostCall) answer them. */
export function createAudivaneImports(ctx: HostImportsContext): Partial<AudivaneImports> {
  return {
    audio_open(headerPtr: number, rate: number, channels: number): number {
      return ctx.rpc('audio_open', [headerPtr >>> 0, rate >>> 0, channels >>> 0]) | 0;
    },
    audio_close(headerPtr: number): void {
      ctx.rpc('audio_close', [headerPtr >>> 0]);
    },
    audio_latency_frames(): number {
      return ctx.rpc('audio_latency_frames', []) | 0;
    },
  };
}

/** Page main-thread owner of the AudioContext and AudioWorkletNode. */
export class AudioHost {
  private ctx: AudioContext | null = null;
  private node: AudioWorkletNode | null = null;
  private nodeHeader = 0;
  private nodeSeq = 0;
  private requestSeq = 0;
  private moduleCtx: AudioContext | null = null;
  private readonly workletUrl: string;
  private readonly probeCache = new Map<number, number>();
  private sinkId = 'default';
  private suspendedValue = false;
  private resumeGestureCleanup: (() => void) | null = null;

  /** Notified when the context becomes suspended (needs a gesture) or resumes. */
  onSuspendedChange: ((suspended: boolean) => void) | null = null;

  constructor(options: AudioHostOptions = {}) {
    this.workletUrl = options.workletUrl ?? new URL('../worklet.js', import.meta.url).href;
    this.onSuspendedChange = options.onSuspendedChange ?? null;
  }

  /** True while the AudioContext is suspended and waiting for a gesture. */
  get suspended(): boolean {
    return this.suspendedValue;
  }

  /** Wire a port connected to an engine worker's audio requests. */
  attach(port: AudioHostPort): void {
    port.onmessage = (ev: { data: any }) => this.handleMessage(ev.data);
  }

  /** Handle one request message (alternative to attach for a shared bus). */
  handleMessage(msg: any): void {
    if (!msg || typeof msg.kind !== 'string') return;
    switch (msg.kind) {
      case 'audio_open': {
        const headerPtr = (msg.headerPtr as number) >>> 0;
        const seq = headerPtr === 0 ? 0 : ++this.requestSeq;
        void this.onOpen(msg, seq);
        break;
      }
      case 'audio_close': {
        const seq = ++this.requestSeq;
        this.onClose(msg, seq);
        this.reply(msg, 0);
        break;
      }
      case 'audio_latency_frames':
        this.reply(msg, this.latencyFrames);
        break;
      default:
        break;
    }
  }

  /**
   * Create and resume the AudioContext inside the user gesture (click
   * handler). Reuses a live context; `rate` defaults to the existing
   * context's rate or 48000.
   */
  async unlock(rate?: number): Promise<void> {
    if (!this.ctx || this.ctx.state === 'closed') {
      const wanted = rate ?? 48000;
      try {
        this.ctx = new AudioContext({ sampleRate: wanted, latencyHint: 'interactive' });
      } catch (_e) {
        try {
          this.ctx = new AudioContext({ latencyHint: 'interactive' });
        } catch (_e2) {
          this.ctx = null;
        }
      }
      if (this.ctx) this.watchContext(this.ctx);
    }
    if (this.ctx) {
      const ctx = this.ctx;
      await this.applySinkId(ctx);
      try {
        await ctx.resume();
      } catch (_e) {
        // A suspended context still attaches worklets; playback stays silent
        // until the next gesture resumes it.
      }
      this.syncSuspended(ctx);
    }
  }

  /** Answer one S5 EngineHost host-call RPC (`audio_open`, `audio_close`,
   *  `audio_latency_frames`) using the same AudioHost state. */
  hostCall(
    name: string,
    args: Array<number | string>,
    memory: WebAssembly.Memory,
    isAbandoned?: () => boolean,
  ): Promise<number> | number {
    if (name !== 'audio_open' && name !== 'audio_close' && name !== 'audio_latency_frames') {
      return -38;
    }
    const fields: any = { kind: name };
    if (name !== 'audio_latency_frames') fields.headerPtr = Number(args[0] ?? 0) >>> 0;
    if (name === 'audio_open') {
      fields.rate = Number(args[1] ?? 0) >>> 0;
      fields.channels = Number(args[2] ?? 0) >>> 0;
      fields.sab = memory.buffer;
    }
    if (typeof isAbandoned === 'function') fields.isAbandoned = isAbandoned;
    let done = false;
    let syncValue = 0;
    let resolveFn: ((value: number) => void) | null = null;
    const pending = new Promise<number>((resolve) => {
      resolveFn = resolve;
    });
    fields.onReply = (value: number) => {
      if (!done) {
        done = true;
        syncValue = value;
      }
      resolveFn?.(value);
    };
    this.handleMessage(fields);
    return done ? syncValue : pending;
  }

  /** Apply the chosen output sink (`set_device`): AudioContext.setSinkId where present. */
  async setSinkId(id: string): Promise<number> {
    this.sinkId = id || 'default';
    if (!this.ctx || this.ctx.state === 'closed' || this.sinkId === 'default') return 0;
    const set = (this.ctx as unknown as { setSinkId?: (id: string) => Promise<void> }).setSinkId;
    if (typeof set !== 'function') return -38;
    try {
      await set.call(this.ctx, this.sinkId);
      return 0;
    } catch (_e) {
      return -2;
    }
  }

  private async applySinkId(ctx: AudioContext): Promise<void> {
    if (this.sinkId === 'default') return;
    const set = (ctx as unknown as { setSinkId?: (id: string) => Promise<void> }).setSinkId;
    if (typeof set !== 'function') return;
    try {
      await set.call(ctx, this.sinkId);
    } catch (_e) {
      // Browser refused the sink; audio stays on the default output.
    }
  }

  /** The context rate in Hz, or null while no context exists. */
  get sampleRate(): number | null {
    return this.ctx && this.ctx.state !== 'closed' ? Math.round(this.ctx.sampleRate) : null;
  }

  /** baseLatency + outputLatency in frames at the context rate. */
  get latencyFrames(): number {
    return this.computeLatencyFrames();
  }

  /** Detach any worklet node and close the context (release_device). */
  async dispose(): Promise<void> {
    this.dropNode();
    const ctx = this.ctx;
    this.ctx = null;
    this.moduleCtx = null;
    if (ctx) {
      try {
        ctx.onstatechange = null;
      } catch (_e) {
        // Ignore.
      }
    }
    this.syncSuspended(null);
    if (ctx && ctx.state !== 'closed') {
      try {
        await ctx.close();
      } catch (_e) {
        // Already closed.
      }
    }
  }

  private reply(msg: any, value: number): boolean {
    if (!msg) return false;
    if (typeof msg.onReply === 'function') {
      msg.onReply(value | 0);
      return true;
    }
    if (!msg.reply) return false;
    const r = new Int32Array(msg.reply);
    Atomics.store(r, REPLY_VALUE, value | 0);
    const prev = Atomics.compareExchange(r, REPLY_STATUS, 0, 1);
    if (prev !== 0) return false;
    Atomics.notify(r, REPLY_STATUS, 1);
    return true;
  }

  private abandoned(msg: any): boolean {
    if (msg && typeof msg.isAbandoned === 'function') {
      try {
        if (msg.isAbandoned()) return true;
      } catch (_e) {
        return true;
      }
    }
    if (!msg || !msg.reply) return false;
    const r = new Int32Array(msg.reply);
    return (
      Atomics.load(r, REPLY_STATUS) === 2 || Atomics.load(r, REPLY_GAVE_UP) !== 0
    );
  }

  private watchContext(ctx: AudioContext): void {
    try {
      ctx.onstatechange = () => this.syncSuspended(ctx);
    } catch (_e) {
      // Some fake/test contexts refuse the setter.
    }
  }

  private setSuspended(value: boolean): void {
    if (this.suspendedValue === value) return;
    this.suspendedValue = value;
    try {
      this.onSuspendedChange?.(value);
    } catch (_e) {
      // A listener failure must not break the audio open path.
    }
  }

  private syncSuspended(ctx: AudioContext | null = this.ctx): void {
    if (ctx && this.ctx !== ctx) return;
    const suspended = !!ctx && ctx.state === 'suspended';
    if (suspended && ctx) this.armResumeGesture(ctx);
    else this.clearResumeGesture();
    this.setSuspended(suspended);
  }

  private armResumeGesture(ctx: AudioContext): void {
    if (this.resumeGestureCleanup) return;
    if (typeof window === 'undefined' || typeof window.addEventListener !== 'function') return;
    const onGesture = () => {
      this.clearResumeGesture();
      try {
        const resumed = ctx.resume();
        if (resumed && typeof resumed.then === 'function') {
          void resumed.then(() => this.syncSuspended(ctx)).catch(() => undefined);
        } else {
          this.syncSuspended(ctx);
        }
      } catch (_e) {
        // Still suspended: the next rate change or start can try again.
      }
    };
    window.addEventListener('pointerdown', onGesture, true);
    window.addEventListener('keydown', onGesture, true);
    this.resumeGestureCleanup = () => {
      window.removeEventListener('pointerdown', onGesture, true);
      window.removeEventListener('keydown', onGesture, true);
    };
  }

  private clearResumeGesture(): void {
    const cleanup = this.resumeGestureCleanup;
    this.resumeGestureCleanup = null;
    if (!cleanup) return;
    try {
      cleanup();
    } catch (_e) {
      // Ignore.
    }
  }

  private computeLatencyFrames(): number {
    if (!this.ctx || this.ctx.state === 'closed') return 0;
    const base = (this.ctx as any).baseLatency ?? 0;
    const output = (this.ctx as any).outputLatency ?? 0;
    return Math.max(0, Math.round((base + output) * this.ctx.sampleRate));
  }

  private dropNode(): void {
    if (this.node) {
      const node = this.node;
      this.node = null;
      this.nodeHeader = 0;
      this.nodeSeq = 0;
      try {
        node.port.postMessage('detach');
      } catch (_e) {
        // Port already closed.
      }
      try {
        node.disconnect();
      } catch (_e) {
        // Already disconnected.
      }
      // Close the port on a later tick so the detach message can be delivered.
      // The worklet constructor's generation check is the hard guard against
      // a late-constructed processor adopting a newer ring at the same address.
      setTimeout(() => {
        try {
          node.port.close();
        } catch (_e) {
          // Port already closed.
        }
      }, 0);
    }
  }

  private dropNodeIf(seq: number, headerPtr: number): void {
    if (this.node && this.nodeHeader === headerPtr && this.nodeSeq === seq) {
      this.dropNode();
    }
  }

  private async onOpen(msg: any, seq: number): Promise<void> {
    try {
      const headerPtr = (msg.headerPtr as number) >>> 0;
      if (headerPtr === 0) {
        const actual = await this.probeRate((msg.rate as number) >>> 0);
        this.reply(msg, actual);
        return;
      }
      const rate = await this.openRing(msg, headerPtr, seq);
      if (rate === null || this.abandoned(msg) || seq !== this.requestSeq) {
        this.dropNodeIf(seq, headerPtr);
        this.reply(msg, -1);
        return;
      }
      if (!this.reply(msg, rate)) {
        // The worker abandoned this open (timeout gave-up flag) or a newer
        // request superseded it: never leave its node attached.
        this.dropNodeIf(seq, headerPtr);
      }
    } catch (_e) {
      this.reply(msg, -1);
    }
  }

  private async probeRate(rate: number): Promise<number> {
    if (!rate) return -1;
    if (this.ctx && this.ctx.state !== 'closed' && Math.round(this.ctx.sampleRate) === rate) {
      return rate;
    }
    const cached = this.probeCache.get(rate);
    if (cached !== undefined) return cached;
    let actual = -1;
    try {
      // Check the same sample-rate range AudioContext accepts without opening
      // the output device; many real probe contexts can stall Firefox.
      if (typeof OfflineAudioContext !== 'undefined') {
        new OfflineAudioContext(2, 128, rate);
        actual = rate;
      } else {
        const ctx = new AudioContext({ sampleRate: rate });
        actual = Math.round(ctx.sampleRate);
        void ctx.close().catch(() => {});
      }
    } catch (_e) {
      actual = -1;
    }
    this.probeCache.set(rate, actual);
    return actual;
  }

  private async ensureContext(rate: number): Promise<AudioContext> {
    if (this.ctx && this.ctx.state !== 'closed' && Math.round(this.ctx.sampleRate) === rate) {
      return this.ctx;
    }
    if (this.ctx) {
      this.dropNode();
      const old = this.ctx;
      this.ctx = null;
      this.moduleCtx = null;
      try {
        old.onstatechange = null;
      } catch (_e) {
        // Ignore.
      }
      this.syncSuspended(null);
      if (old.state !== 'closed') {
        try {
          void old.close().catch(() => {});
        } catch (_e) {
          // Ignore.
        }
      }
    }
    let ctx: AudioContext | null = null;
    try {
      ctx = new AudioContext({ sampleRate: rate, latencyHint: 'interactive' });
    } catch (_e) {
      try {
        ctx = new AudioContext({ sampleRate: rate });
      } catch (_e2) {
        ctx = null;
      }
    }
    if (!ctx) throw new Error('AudioContext creation failed');
    if (Math.round(ctx.sampleRate) !== rate) {
      try {
        void ctx.close().catch(() => {});
      } catch (_e) {
        // Ignore.
      }
      throw new Error('AudioContext opened at another rate');
    }
    this.ctx = ctx;
    this.watchContext(ctx);
    await this.applySinkId(ctx);
    return ctx;
  }

  private async openRing(
    msg: any,
    headerPtr: number,
    seq: number,
  ): Promise<number | null> {
    const rate = (msg.rate as number) >>> 0;
    const sab = msg.sab as SharedArrayBuffer | undefined;
    if (!sab) throw new Error('audio_open: no shared memory buffer');
    const ctx = await this.ensureContext(rate);
    if (this.abandoned(msg) || seq !== this.requestSeq) return null;
    if (this.moduleCtx !== ctx) {
      await ctx.audioWorklet.addModule(this.workletUrl);
      this.moduleCtx = ctx;
    }
    if (this.abandoned(msg) || seq !== this.requestSeq) return null;
    this.dropNode();
    // Rust is blocked in audio_open while the ring is live; read the open
    // generation here so a late-constructed processor cannot adopt a newer
    // ring that reuses the same address.
    const H_GEN = 20;
    const header = new Int32Array(sab, headerPtr, 32);
    const gen = Atomics.load(header, H_GEN) >>> 0;
    if (gen === 0) throw new Error('audio_open: ring generation is 0');
    const node = new AudioWorkletNode(ctx, 'audivane-ring', {
      numberOfInputs: 0,
      numberOfOutputs: 1,
      outputChannelCount: [2],
      processorOptions: { sab, headerPtr, gen },
    });
    node.onprocessorerror = () => {
      console.error('audivane-ring processor error');
    };
    node.connect(ctx.destination);
    this.node = node;
    this.nodeHeader = headerPtr;
    this.nodeSeq = seq;
    if (this.abandoned(msg) || seq !== this.requestSeq) {
      this.dropNodeIf(seq, headerPtr);
      return null;
    }
    if (ctx.state === 'suspended') {
      // Do not await: some browsers leave resume() pending until a gesture.
      try {
        const resumed = ctx.resume();
        if (resumed && typeof resumed.then === 'function') {
          void resumed.then(() => this.syncSuspended(ctx)).catch(() => this.syncSuspended(ctx));
        }
      } catch (_e) {
        // Ignore.
      }
    }
    this.syncSuspended(ctx);
    return Math.round(ctx.sampleRate);
  }

  private onClose(msg: any, seq: number): void {
    const headerPtr = (msg.headerPtr as number) >>> 0;
    if (
      this.node &&
      this.nodeHeader === headerPtr &&
      this.nodeSeq <= seq
    ) {
      this.dropNode();
    }
  }
}

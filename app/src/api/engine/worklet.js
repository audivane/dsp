// JS-only AudioWorklet consumer for the Audivane browser output ring.
// No wasm, no locks, no allocation and no waiting in process().
//
// Header layout (32 u32 words at headerPtr in shared wasm memory, mirrored in
// crates/io-web/src/ring.rs):
//   0  MAGIC            0x41554456 ("AUDV"), cleared before dealloc
//   1  CAP              capacity in frames, power of two
//   2  CHANNELS         1 (duplicated to stereo) or 2
//   3  RATE             sample rate, Hz
//   4  WRITE            producer free-running u32 frame counter
//   5  READ             consumer free-running u32 frame counter
//   6  STATE            park/notify word; every process() adds 1 and notifies
//   7  DATA_OFFSET      byte offset from headerPtr to interleaved f32 payload
//   8  UNDERRUNS_LO     stream underrun count, low 32 bits
//   9  UNDERRUNS_HI     stream underrun count, high 32 bits
//   10 PLAYED_LO        frames consumed this stream, low 32 bits
//   11 PLAYED_HI        frames consumed this stream, high 32 bits
//   12 STOP             1: stream closed or open failed; final bump, STOP_ACK,
//                       ok=false, drop views, silence, return false
//   13 LEAD             lead frames this ring was opened with (informational)
//   14 PERIOD           producer write period frames (informational)
//   15 ACTIVE           0 idle (silence, no consuming/counting), 1 playing
//   16 QUANTUM          worklet quantum frames (128)
//   17 STARTED          set to 1 on the first process() with valid magic/gen
//   18 UNDERRUNS_TOTAL  lifetime u32 underruns for this open
//   19 STOP_ACK         set to 1 after the final STATE bump when STOP is seen
//   20 GEN              nonzero open generation captured at construction
//   21 EPOCH            stream epoch; re-checked before committing counters
//   22 PRIMED           0 until the first copied quantum of a stream
//   23 WAITERS          1 while the producer is parked on STATE (cleared on exit)
//   24..31 reserved
//
// Payload: interleaved f32 at headerPtr + DATA_OFFSET, frame n at slot
// (n & (CAP - 1)) * CHANNELS. A short read (fewer than 128 frames while
// ACTIVE) outputs zeros for the whole quantum and counts one underrun without
// consuming once PRIMED is 1; before the first copied quantum it is priming
// silence and counts no underrun. The producer's wait wakes on the STATE word
// after every quantum.

const H_MAGIC = 0;
const H_CAP = 1;
const H_CHANNELS = 2;
const H_RATE = 3;
const H_WRITE = 4;
const H_READ = 5;
const H_STATE = 6;
const H_DATA_OFFSET = 7;
const H_UNDERRUNS_LO = 8;
const H_UNDERRUNS_HI = 9;
const H_PLAYED_LO = 10;
const H_PLAYED_HI = 11;
const H_STOP = 12;
const H_LEAD = 13;
const H_PERIOD = 14;
const H_ACTIVE = 15;
const H_QUANTUM = 16;
const H_STARTED = 17;
const H_UNDERRUNS_TOTAL = 18;
const H_STOP_ACK = 19;
const H_GEN = 20;
const H_EPOCH = 21;
const H_PRIMED = 22;
const H_WAITERS = 23;
const MAGIC = 0x41554456;

// Top-level helpers keep process() allocation-free: no per-quantum closures.
function zeroOutput(l, r, n) {
  for (let i = 0; i < n; i++) {
    l[i] = 0;
    r[i] = 0;
  }
}

function dropProcessor(p) {
  p.ok = false;
  p.hdr = null;
  p.data = null;
}

function alive(hdr, gen) {
  return (
    (Atomics.load(hdr, H_MAGIC) >>> 0) === MAGIC &&
    (Atomics.load(hdr, H_GEN) >>> 0) === gen
  );
}

function bumpState(hdr) {
  Atomics.add(hdr, H_STATE, 1);
  if (Atomics.load(hdr, H_WAITERS) !== 0) {
    Atomics.notify(hdr, H_STATE, 1);
  }
}

function stopFinal(p, hdr, l, r, n) {
  // The producer may be parked on STATE waiting for the stop ack; always wake
  // it even when WAITERS was not observed set.
  Atomics.add(hdr, H_STATE, 1);
  Atomics.notify(hdr, H_STATE, 1);
  Atomics.store(hdr, H_STOP_ACK, 1);
  Atomics.notify(hdr, H_STOP_ACK, 1);
  dropProcessor(p);
  zeroOutput(l, r, n);
  return false;
}

class AudivaneRingProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    this.hdr = null;
    this.data = null;
    this.cap = 0;
    this.mask = 0;
    this.ch = 2;
    this.gen = 0;
    this.ok = false;
    if (this.port) {
      this.port.onmessage = (ev) => {
        if (ev && ev.data === 'detach') {
          this.ok = false;
          this.hdr = null;
          this.data = null;
        }
      };
    }
    const o = options && options.processorOptions ? options.processorOptions : null;
    if (!o || !o.sab) return;
    try {
      const expectedGen = o.gen >>> 0;
      if (expectedGen === 0) return;
      const headerPtr = o.headerPtr >>> 0;
      const hdr = new Int32Array(o.sab, headerPtr, 32);
      if ((Atomics.load(hdr, H_MAGIC) >>> 0) !== MAGIC) return;
      const gen = Atomics.load(hdr, H_GEN) >>> 0;
      if (gen === 0 || gen !== expectedGen) return;
      const cap = Atomics.load(hdr, H_CAP) >>> 0;
      const ch = Atomics.load(hdr, H_CHANNELS) >>> 0;
      const dataOffset = Atomics.load(hdr, H_DATA_OFFSET) >>> 0;
      if (cap < 2 || (cap & (cap - 1)) !== 0 || (ch !== 1 && ch !== 2)) return;
      if ((Atomics.load(hdr, H_GEN) >>> 0) !== expectedGen) return;
      const data = new Float32Array(o.sab, headerPtr + dataOffset, cap * ch);
      this.hdr = hdr;
      this.data = data;
      this.cap = cap;
      this.mask = cap - 1;
      this.ch = ch;
      this.gen = gen;
      this.ok = true;
    } catch (_e) {
      this.ok = false;
      this.hdr = null;
      this.data = null;
    }
  }

  process(inputs, outputs) {
    const out = outputs[0];
    const l = out[0];
    const r = out[1] || out[0];
    const n = l.length;
    if (!this.ok || !this.hdr) {
      zeroOutput(l, r, n);
      return false;
    }
    const hdr = this.hdr;
    if (!alive(hdr, this.gen)) {
      dropProcessor(this);
      zeroOutput(l, r, n);
      return false;
    }
    if (Atomics.load(hdr, H_STOP) !== 0) return stopFinal(this, hdr, l, r, n);
    if (Atomics.load(hdr, H_STARTED) === 0) Atomics.store(hdr, H_STARTED, 1);
    const epoch = Atomics.load(hdr, H_EPOCH) >>> 0;
    const active = Atomics.load(hdr, H_ACTIVE);
    if (active === 0) {
      zeroOutput(l, r, n);
      bumpState(hdr);
      return true;
    }
    const write = Atomics.load(hdr, H_WRITE) >>> 0;
    const read = Atomics.load(hdr, H_READ) >>> 0;
    const avail = (write - read) >>> 0;
    const cap = this.cap;
    const ch = this.ch;
    const mask = this.mask;
    const data = this.data;
    if (avail >= n && avail <= cap) {
      if (!alive(hdr, this.gen)) {
        dropProcessor(this);
        zeroOutput(l, r, n);
        return false;
      }
      if (Atomics.load(hdr, H_STOP) !== 0) return stopFinal(this, hdr, l, r, n);
      if ((Atomics.load(hdr, H_EPOCH) >>> 0) !== epoch || Atomics.load(hdr, H_ACTIVE) === 0) {
        zeroOutput(l, r, n);
        bumpState(hdr);
        return true;
      }
      if (ch === 1) {
        for (let i = 0; i < n; i++) {
          const s = data[(read + i) & mask];
          l[i] = s;
          r[i] = s;
        }
      } else {
        for (let i = 0; i < n; i++) {
          const slot = ((read + i) & mask) * 2;
          l[i] = data[slot];
          r[i] = data[slot + 1];
        }
      }
      if (!alive(hdr, this.gen)) {
        dropProcessor(this);
        zeroOutput(l, r, n);
        return false;
      }
      if (Atomics.load(hdr, H_STOP) !== 0) return stopFinal(this, hdr, l, r, n);
      if ((Atomics.load(hdr, H_EPOCH) >>> 0) !== epoch || Atomics.load(hdr, H_ACTIVE) === 0) {
        zeroOutput(l, r, n);
        bumpState(hdr);
        return true;
      }
      const nextRead = (read + n) >>> 0;
      if (Atomics.compareExchange(hdr, H_READ, read, nextRead) !== read) {
        zeroOutput(l, r, n);
        bumpState(hdr);
        return true;
      }
      const lo = Atomics.load(hdr, H_PLAYED_LO) >>> 0;
      const nextLo = (lo + n) >>> 0;
      Atomics.store(hdr, H_PLAYED_LO, nextLo);
      if (nextLo < lo) Atomics.add(hdr, H_PLAYED_HI, 1);
      if (Atomics.load(hdr, H_PRIMED) === 0) Atomics.store(hdr, H_PRIMED, 1);
    } else {
      zeroOutput(l, r, n);
      if (!alive(hdr, this.gen)) {
        dropProcessor(this);
        return false;
      }
      if (Atomics.load(hdr, H_STOP) !== 0) return stopFinal(this, hdr, l, r, n);
      if ((Atomics.load(hdr, H_EPOCH) >>> 0) !== epoch || Atomics.load(hdr, H_ACTIVE) === 0) {
        bumpState(hdr);
        return true;
      }
      if (Atomics.load(hdr, H_PRIMED) !== 0) {
        const lo = Atomics.load(hdr, H_UNDERRUNS_LO) >>> 0;
        const nextLo = (lo + 1) >>> 0;
        Atomics.store(hdr, H_UNDERRUNS_LO, nextLo);
        if (nextLo === 0) Atomics.add(hdr, H_UNDERRUNS_HI, 1);
        Atomics.add(hdr, H_UNDERRUNS_TOTAL, 1);
      }
    }
    bumpState(hdr);
    return true;
  }
}

registerProcessor('audivane-ring', AudivaneRingProcessor);

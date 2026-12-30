// Engine IPC table contract (shared memory SPSC rings, newline JSON lines).
//
// Table header: 4 u32 words (count, doorbell, reserved, reserved).
// Each connection block: 16 u32 words. Counters are free-running u32 byte
// counts; ring indices are `counter & (cap - 1)` with power-of-two caps.

export const IPC_MAGIC = 0x50494156; // "VAIP"
export const IPC_VERSION = 1;

export const IPC_HEADER_WORDS = 4;
export const IPC_BLOCK_WORDS = 16;

// Header word offsets.
export const IPC_H_COUNT = 0;
export const IPC_H_DOORBELL = 1;

// Block word offsets (relative to a block base).
export const IPC_B_MAGIC = 0;
export const IPC_B_VERSION = 1;
export const IPC_B_STATE = 2;
export const IPC_B_IN_PTR = 3;
export const IPC_B_IN_CAP = 4;
export const IPC_B_IN_WRITE = 5;
export const IPC_B_IN_READ = 6;
export const IPC_B_OUT_PTR = 7;
export const IPC_B_OUT_CAP = 8;
export const IPC_B_OUT_WRITE = 9;
export const IPC_B_OUT_READ = 10;
export const IPC_B_GEN = 11;

// Connection block states.
export const IPC_STATE_FREE = 0;
export const IPC_STATE_CLAIMED = 1;
export const IPC_STATE_ACCEPTED = 2;
export const IPC_STATE_HOST_CLOSED = 3;
export const IPC_STATE_ENGINE_CLOSED = 4;

export const IPC_RING_MAX_BYTES = 1 << 20;
export const IPC_MIN_BLOCKS = 4;

/** Block base word index in a view whose index 0 is the header's first word. */
export function ipcBlockBase(index: number): number {
  return IPC_HEADER_WORDS + index * IPC_BLOCK_WORDS;
}

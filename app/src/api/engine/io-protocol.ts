// Shared layout and opcodes between the engine workers and the I/O worker.
// Lifted from the S0 spike host (s0/host/io-protocol.ts).

export const IO_MAX_SLOTS = 8;
export const IO_SLOT_STRIDE = 32; // i32 words per slot
export const IO_FREE_WORD = IO_MAX_SLOTS * IO_SLOT_STRIDE;
export const IO_CTRL_WORDS = IO_FREE_WORD + 4;

// Slot word offsets (relative to slot base).
export const S_LOCK = 0;
export const S_STATE = 1;
export const S_OP = 2;
export const S_ARGS = 3; // 9 i32 args: S_ARGS .. S_ARGS+8
export const S_ERRNO = 16;
export const S_R0 = 17;
export const S_R1 = 18;
export const S_R2 = 19;

// WASI preview1 errno values used by the host.
export const E_SUCCESS = 0;
export const E_ACCES = 2;
export const E_BADF = 8;
export const E_EXIST = 20;
export const E_INVAL = 28;
export const E_IO = 29;
export const E_ISDIR = 31;
export const E_NOENT = 44;
export const E_NOSPC = 51;
export const E_NOSYS = 52;
export const E_NOTDIR = 54;
export const E_NOTEMPTY = 55;
export const E_NOTSUP = 58;
export const E_PERM = 63;
export const E_ROFS = 69;

// WASI filetypes.
export const FT_UNKNOWN = 0;
export const FT_CHAR_DEVICE = 2;
export const FT_DIRECTORY = 3;
export const FT_REGULAR_FILE = 4;

// WASI oflags / fdflags / rights bits.
export const O_CREAT = 1;
export const O_DIRECTORY = 2;
export const O_EXCL = 4;
export const O_TRUNC = 8;
export const FDFLAG_APPEND = 1;
export const RIGHT_FD_READ = 1 << 1;
export const RIGHT_FD_SEEK = 1 << 2;
export const RIGHT_FD_WRITE = 1 << 6;
export const ALL_RIGHTS = 0x1fffffff;

// I/O operations serviced by the I/O worker.
export const OP_FD_READ = 1;
export const OP_FD_WRITE = 2;
export const OP_FD_CLOSE = 3;
export const OP_FD_SEEK = 4;
export const OP_FD_FDSTAT_GET = 5;
export const OP_FD_FILESTAT_GET = 6;
export const OP_FD_READDIR = 7;
export const OP_PATH_OPEN = 8;
export const OP_PATH_FILESTAT_GET = 9;
export const OP_PATH_CREATE_DIRECTORY = 10;
export const OP_PATH_REMOVE_DIRECTORY = 11;
export const OP_PATH_UNLINK_FILE = 12;
export const OP_PATH_RENAME = 13;
export const OP_FD_SYNC = 14;
export const OP_FD_FILESTAT_SET_SIZE = 15;

export const OPS = {
  [OP_FD_READ]: "fd_read",
  [OP_FD_WRITE]: "fd_write",
  [OP_FD_CLOSE]: "fd_close",
  [OP_FD_SEEK]: "fd_seek",
  [OP_FD_FDSTAT_GET]: "fd_fdstat_get",
  [OP_FD_FILESTAT_GET]: "fd_filestat_get",
  [OP_FD_READDIR]: "fd_readdir",
  [OP_PATH_OPEN]: "path_open",
  [OP_PATH_FILESTAT_GET]: "path_filestat_get",
  [OP_PATH_CREATE_DIRECTORY]: "path_create_directory",
  [OP_PATH_REMOVE_DIRECTORY]: "path_remove_directory",
  [OP_PATH_UNLINK_FILE]: "path_unlink_file",
  [OP_PATH_RENAME]: "path_rename",
  [OP_FD_SYNC]: "fd_sync",
  [OP_FD_FILESTAT_SET_SIZE]: "fd_filestat_set_size",
} as Record<number, string>;

// Audio ring header word indices (S0 number, S7 owns the final layout).
export const H_MAGIC = 0;
export const H_CAP = 1;
export const H_CHANNELS = 2;
export const H_RATE = 3;
export const H_WRITE = 4;
export const H_READ = 5;
export const H_STATE = 6;
export const H_PHASE = 7;
export const H_UNDERRUNS_A = 8;
export const H_UNDERRUNS_B = 9;
export const H_FRAMES_A = 10;
export const H_FRAMES_B = 11;
export const H_STOP = 12;
export const H_BLOCK_A = 13;
export const H_BLOCK_B = 14;
export const H_LEAD_A = 15;
export const H_LEAD_B = 16;
export const H_STARTED = 17;
export const H_UNDERRUNS_TOTAL = 18;
export const H_PEAK_A = 19;
export const H_PEAK_B = 20;
export const H_ZC_A = 21;
export const H_ZC_B = 22;
export const H_MAGIC_VALUE = 0x53305231;

//! The browser (`target_os = "wasi"`) IPC transport over the shared memory
//! IPC table.
//!
//! The module has `Listener` and `Stream` with the `std::os::unix::net`
//! surface the daemon uses (`accept`, `connect`, `try_clone`, `shutdown`,
//! read/write timeouts, `Read`/`Write`). The listener publishes one table
//! through the host import `audivane::ipc_ready`; the host claims a block
//! for each connection and speaks newline JSON over two SPSC byte rings in
//! shared memory, exactly the desktop socket protocol.
//!
//! Table layout (u32 words, byte address in wasm linear memory):
//!
//! - header: `0` count, `1` doorbell, `2..3` reserved;
//! - `count` blocks of 16 words: `0` magic `0x50494156`, `1` version `1`,
//!   `2` state (`0` free, `1` claimed by host, `2` accepted by engine,
//!   `3` closed by host, `4` closed by engine), `3` in_ptr, `4` in_cap,
//!   `5` in_write, `6` in_read, `7` out_ptr, `8` out_cap, `9` out_write,
//!   `10` out_read, `11` generation, `12..15` reserved.
//!
//! The rings are byte rings of a power-of-two capacity whose write and read
//! words count bytes with wrapping u32 arithmetic. A writer copies bytes,
//! advances its write word (Release) and notifies it; a reader copies bytes,
//! advances its read word (Release) and notifies it to wake a blocked
//! writer. Host requests go into `in` (host writer, engine reader); engine
//! replies and events go into `out` (engine writer, host reader). Waiters
//! use `memory.atomic.wait32` on the doorbell and on the ring counter words.
//!
//! Claim and close handshake:
//!
//! - Host claim: while the block is free (`state == 0`), write the four ring
//!   counters as zero, CAS `state 0 -> 1`, bump `generation`, then increment
//!   the doorbell and notify it. The ring counters and generation are
//!   written before the doorbell release happens, so the engine accepts only
//!   claims announced by the doorbell.
//! - Engine accept: CAS `state 1 -> 2` and reserve the block.
//! - Host close: CAS `state 1|2 -> 3`, increment and notify the doorbell.
//!   An engine stream that observes `3` releases the block (`3 -> 0`).
//! - Engine close: CAS `state 2 -> 4` and notify the state word and
//!   `out_write`. The host observes `4`, cleans up its end and returns the
//!   block to free (`4 -> 0`).
//!
//! A block is never claimed again until the closing side returned it, so an
//! old engine stream never overlaps a new generation.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HEADER_WORDS: usize = 4;
const BLOCK_WORDS: usize = 16;
const MAGIC: u32 = 0x5049_4156;
const VERSION: u32 = 1;

const B_STATE: usize = 2;
const B_IN_PTR: usize = 3;
const B_IN_CAP: usize = 4;
const B_IN_WRITE: usize = 5;
const B_IN_READ: usize = 6;
const B_OUT_PTR: usize = 7;
const B_OUT_CAP: usize = 8;
const B_OUT_WRITE: usize = 9;
const B_OUT_READ: usize = 10;
const B_GENERATION: usize = 11;

const STATE_FREE: u32 = 0;
const STATE_CLAIMED: u32 = 1;
const STATE_ACCEPTED: u32 = 2;
const STATE_HOST_CLOSED: u32 = 3;
const STATE_ENGINE_CLOSED: u32 = 4;

/// How often a blocked ring operation wakes to check a close state or
/// timeout when the peer does not notify its word on close.
const CLOSE_POLL: Duration = Duration::from_millis(20);

/// The table and its rings live for the module's lifetime (or one test), so
/// raw pointers into the leaked backing store are stable.
struct Table {
    base: *mut u8,
    /// True on wasm: `in_ptr`/`out_ptr` hold absolute linear-memory
    /// addresses. False in native tests: they hold offsets from `base`.
    absolute: bool,
    count: usize,
    cap: u32,
    table_bytes: usize,
    active: Vec<AtomicBool>,
}

// SAFETY: the backing store is a leaked, fixed allocation whose words are
// only touched through atomics (counters/state) or the SPSC ring protocol.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    fn new(count: usize, cap: u32, absolute: bool) -> Arc<Self> {
        assert!(count > 0 && count <= 64);
        assert!(cap.is_power_of_two() && cap >= 64);
        let table_bytes = (HEADER_WORDS * 4 + count * BLOCK_WORDS * 4 + 63) & !63;
        let ring = cap as usize;
        let total = table_bytes + count * 2 * ring;
        assert_eq!(total % 4, 0);
        let backing: &'static mut [u32] = Box::leak(vec![0u32; total / 4].into_boxed_slice());
        let base = backing.as_mut_ptr() as *mut u8;
        let table = Self {
            base,
            absolute,
            count,
            cap,
            table_bytes,
            active: (0..count).map(|_| AtomicBool::new(false)).collect(),
        };
        table.init();
        Arc::new(table)
    }

    fn word(&self, index: usize) -> &AtomicU32 {
        // SAFETY: every table word is 4-byte aligned inside the leaked
        // backing allocation.
        unsafe { &*(self.base as *const AtomicU32).add(index) }
    }

    fn block_word(&self, block: usize, index: usize) -> &AtomicU32 {
        self.word(HEADER_WORDS + block * BLOCK_WORDS + index)
    }

    fn addr_of(&self, offset: usize) -> u32 {
        if self.absolute {
            (self.base as usize + offset) as u32
        } else {
            offset as u32
        }
    }

    fn resolve(&self, address: u32) -> *mut u8 {
        if self.absolute {
            address as usize as *mut u8
        } else {
            // SAFETY: test addresses are checked layout offsets below.
            unsafe { self.base.add(address as usize) }
        }
    }

    fn init(&self) {
        self.word(0).store(self.count as u32, Ordering::Relaxed);
        self.word(1).store(0, Ordering::Relaxed);
        let ring = self.cap as usize;
        for block in 0..self.count {
            let base = HEADER_WORDS + block * BLOCK_WORDS;
            let in_off = self.table_bytes + 2 * block * ring;
            let out_off = in_off + ring;
            self.word(base).store(MAGIC, Ordering::Relaxed);
            self.word(base + 1).store(VERSION, Ordering::Relaxed);
            self.word(base + B_STATE)
                .store(STATE_FREE, Ordering::Relaxed);
            self.word(base + B_IN_PTR)
                .store(self.addr_of(in_off), Ordering::Relaxed);
            self.word(base + B_IN_CAP)
                .store(self.cap, Ordering::Relaxed);
            self.word(base + B_IN_WRITE).store(0, Ordering::Relaxed);
            self.word(base + B_IN_READ).store(0, Ordering::Relaxed);
            self.word(base + B_OUT_PTR)
                .store(self.addr_of(out_off), Ordering::Relaxed);
            self.word(base + B_OUT_CAP)
                .store(self.cap, Ordering::Relaxed);
            self.word(base + B_OUT_WRITE).store(0, Ordering::Relaxed);
            self.word(base + B_OUT_READ).store(0, Ordering::Relaxed);
            self.word(base + B_GENERATION).store(0, Ordering::Relaxed);
        }
    }

    fn doorbell(&self) -> &AtomicU32 {
        self.word(1)
    }

    fn state_word(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_STATE)
    }

    fn in_addr(&self, block: usize) -> u32 {
        self.block_word(block, B_IN_PTR).load(Ordering::Relaxed)
    }

    fn in_cap(&self, block: usize) -> u32 {
        self.block_word(block, B_IN_CAP).load(Ordering::Relaxed)
    }

    fn out_addr(&self, block: usize) -> u32 {
        self.block_word(block, B_OUT_PTR).load(Ordering::Relaxed)
    }

    fn out_cap(&self, block: usize) -> u32 {
        self.block_word(block, B_OUT_CAP).load(Ordering::Relaxed)
    }

    fn in_write(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_IN_WRITE)
    }

    fn in_read(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_IN_READ)
    }

    fn out_write(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_OUT_WRITE)
    }

    fn out_read(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_OUT_READ)
    }

    #[cfg(test)]
    fn generation(&self, block: usize) -> &AtomicU32 {
        self.block_word(block, B_GENERATION)
    }

    fn is_active(&self, block: usize) -> bool {
        self.active[block].load(Ordering::Acquire)
    }

    fn set_active(&self, block: usize, active: bool) {
        self.active[block].store(active, Ordering::Release);
    }
}

#[cfg(all(target_os = "wasi", target_feature = "atomics"))]
fn futex_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) {
    let timeout_ns = match timeout {
        None => -1,
        Some(duration) => duration
            .as_nanos()
            .min(i64::MAX as u128)
            .try_into()
            .unwrap_or(i64::MAX),
    };
    // SAFETY: a wait on a live, 4-byte-aligned u32 in this process's shared
    // memory.
    unsafe {
        core::arch::wasm32::memory_atomic_wait32(
            word.as_ptr().cast::<i32>(),
            expected as i32,
            timeout_ns,
        );
    }
}

#[cfg(all(target_os = "wasi", target_feature = "atomics"))]
fn futex_notify(word: &AtomicU32) {
    // SAFETY: notifies waiters on a live, aligned u32 of this process.
    unsafe {
        core::arch::wasm32::memory_atomic_notify(word.as_ptr().cast::<i32>(), i32::MAX as u32);
    }
}

/// Native builds and the single-threaded wasi bench target emulate the futex with one global lock and condvar:
/// notify wakes every waiter, which rechecks its word.
#[cfg(not(all(target_os = "wasi", target_feature = "atomics")))]
mod test_futex {
    use super::*;
    use std::sync::{Condvar, OnceLock};

    fn pair() -> &'static (Mutex<()>, Condvar) {
        static PAIR: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
        PAIR.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    pub fn wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) {
        let (lock, cv) = pair();
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if word.load(Ordering::SeqCst) != expected {
            return;
        }
        match timeout {
            Some(duration) => {
                let (released, _timed_out) = cv
                    .wait_timeout_while(guard, duration, |_| {
                        word.load(Ordering::SeqCst) == expected
                    })
                    .unwrap_or_else(|e| e.into_inner());
                drop(released);
            }
            None => {
                while word.load(Ordering::SeqCst) == expected {
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    pub fn notify(_word: &AtomicU32) {
        let (lock, cv) = pair();
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_all();
    }
}

#[cfg(not(all(target_os = "wasi", target_feature = "atomics")))]
use test_futex::{notify as futex_notify, wait as futex_wait};

struct StreamShared {
    table: Arc<Table>,
    block: usize,
    read_shut: AtomicBool,
    write_shut: AtomicBool,
    /// No new ring operation may start and blocked ones return.
    closed: AtomicBool,
    /// The block state handshake with the host ran once.
    released: AtomicBool,
    /// Ring operations in progress; the block is freed only once zero.
    ops: AtomicU32,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}

impl StreamShared {
    fn new(table: Arc<Table>, block: usize) -> Self {
        Self {
            table,
            block,
            read_shut: AtomicBool::new(false),
            write_shut: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            released: AtomicBool::new(false),
            ops: AtomicU32::new(0),
            read_timeout: Mutex::new(None),
            write_timeout: Mutex::new(None),
        }
    }

    fn state(&self) -> u32 {
        self.table.state_word(self.block).load(Ordering::Acquire)
    }

    fn enter(&self) -> Option<Op<'_>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        self.ops.fetch_add(1, Ordering::AcqRel);
        let guard = Op { shared: self };
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        Some(guard)
    }

    fn leave(&self) {
        let previous = self.ops.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 && self.closed.load(Ordering::Acquire) {
            self.finish_release();
        }
    }

    fn wake_ring_waiters(&self) {
        futex_notify(self.table.in_write(self.block));
        futex_notify(self.table.out_read(self.block));
    }

    /// Stop operating on the block (host or engine closed it), then hand
    /// the state word over once no ring operation is in flight.
    fn begin_close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.wake_ring_waiters();
        futex_notify(self.table.out_write(self.block));
        futex_notify(self.table.state_word(self.block));
        if self.ops.load(Ordering::Acquire) == 0 {
            self.finish_release();
        }
    }

    fn finish_release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        self.table.set_active(self.block, false);
        let state_word = self.table.state_word(self.block);
        loop {
            match state_word.load(Ordering::Acquire) {
                STATE_ACCEPTED => {
                    if state_word
                        .compare_exchange(
                            STATE_ACCEPTED,
                            STATE_ENGINE_CLOSED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        futex_notify(self.table.out_write(self.block));
                        futex_notify(state_word);
                        return;
                    }
                }
                STATE_HOST_CLOSED => {
                    if state_word
                        .compare_exchange(
                            STATE_HOST_CLOSED,
                            STATE_FREE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return;
                    }
                }
                // Closed by engine (host returns it to free) or a free/new
                // claim that should not be touched.
                _ => return,
            }
        }
    }

    fn copy_ring(&self, address: u32, cap: u32, counter: u32, src: &[u8]) {
        let mask = cap as usize - 1;
        let start = (counter as usize) & mask;
        let first = src.len().min(cap as usize - start);
        // SAFETY: `address` names a ring of `cap` bytes in the table's
        // memory and the caller holds the ring's write word.
        unsafe {
            let dst = self.table.resolve(address);
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(start), first);
            if src.len() > first {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), dst, src.len() - first);
            }
        }
    }

    fn take_ring(&self, address: u32, cap: u32, counter: u32, dst: &mut [u8]) {
        let mask = cap as usize - 1;
        let start = (counter as usize) & mask;
        let first = dst.len().min(cap as usize - start);
        // SAFETY: `address` names a ring of `cap` bytes in the table's
        // memory and the caller holds the ring's read word.
        unsafe {
            let src = self.table.resolve(address);
            std::ptr::copy_nonoverlapping(src.add(start), dst.as_mut_ptr(), first);
            if dst.len() > first {
                std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(first), dst.len() - first);
            }
        }
    }

    fn in_cap(&self) -> u32 {
        self.table.in_cap(self.block)
    }

    fn out_cap(&self) -> u32 {
        self.table.out_cap(self.block)
    }

    fn read(&self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let _op = match self.enter() {
            Some(op) => op,
            None => return Ok(0),
        };
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if self.read_shut.load(Ordering::Acquire) {
                return Ok(0);
            }
            let write_word = self.table.in_write(self.block);
            let read_word = self.table.in_read(self.block);
            let write = write_word.load(Ordering::Acquire);
            let read = read_word.load(Ordering::Acquire);
            let available = write.wrapping_sub(read);
            if available > 0 {
                let n = (buf.len() as u32).min(available) as usize;
                let address = self.table.in_addr(self.block);
                let cap = self.in_cap();
                self.take_ring(address, cap, read, &mut buf[..n]);
                read_word.store(read.wrapping_add(n as u32), Ordering::Release);
                futex_notify(read_word);
                return Ok(n);
            }
            let state = self.state();
            if state != STATE_ACCEPTED || self.closed.load(Ordering::Acquire) {
                self.begin_close();
                return Ok(0);
            }
            let wait = match deadline {
                Some(at) => {
                    let now = Instant::now();
                    if now >= at {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "read timed out"));
                    }
                    (at - now).min(CLOSE_POLL)
                }
                None => CLOSE_POLL,
            };
            futex_wait(write_word, write, Some(wait));
        }
    }

    fn write(&self, buf: &[u8], timeout: Option<Duration>) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let _op = match self.enter() {
            Some(op) => op,
            None => return Err(io::ErrorKind::BrokenPipe.into()),
        };
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut written = 0usize;
        while written < buf.len() {
            if self.write_shut.load(Ordering::Acquire) {
                return if written > 0 {
                    Ok(written)
                } else {
                    Err(io::ErrorKind::BrokenPipe.into())
                };
            }
            if self.state() != STATE_ACCEPTED {
                self.begin_close();
                return if written > 0 {
                    Ok(written)
                } else {
                    Err(io::ErrorKind::BrokenPipe.into())
                };
            }
            let write_word = self.table.out_write(self.block);
            let read_word = self.table.out_read(self.block);
            let write = write_word.load(Ordering::Acquire);
            let read = read_word.load(Ordering::Acquire);
            let cap = self.out_cap();
            let used = write.wrapping_sub(read);
            let free = cap.wrapping_sub(used);
            if free > 0 {
                let n = (buf.len() - written).min(free as usize);
                let address = self.table.out_addr(self.block);
                self.copy_ring(address, cap, write, &buf[written..written + n]);
                write_word.store(write.wrapping_add(n as u32), Ordering::Release);
                futex_notify(write_word);
                written += n;
                continue;
            }
            let wait = match deadline {
                Some(at) => {
                    let now = Instant::now();
                    if now >= at {
                        return if written > 0 {
                            Ok(written)
                        } else {
                            Err(io::Error::new(io::ErrorKind::WouldBlock, "write timed out"))
                        };
                    }
                    (at - now).min(CLOSE_POLL)
                }
                None => CLOSE_POLL,
            };
            futex_wait(read_word, read, Some(wait));
        }
        Ok(written)
    }

    fn shutdown(&self, how: Shutdown) {
        let read = matches!(how, Shutdown::Read | Shutdown::Both);
        let write = matches!(how, Shutdown::Write | Shutdown::Both);
        if read {
            self.read_shut.store(true, Ordering::Release);
            futex_notify(self.table.in_write(self.block));
        }
        if write {
            self.write_shut.store(true, Ordering::Release);
            futex_notify(self.table.out_read(self.block));
        }
        if read && write {
            self.begin_close();
        }
    }
}

impl Drop for StreamShared {
    fn drop(&mut self) {
        self.begin_close();
    }
}

struct Op<'a> {
    shared: &'a StreamShared,
}

impl Drop for Op<'_> {
    fn drop(&mut self) {
        self.shared.leave();
    }
}

/// One accepted IPC connection on the engine side.
pub struct Stream {
    shared: Arc<StreamShared>,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("block", &self.shared.block)
            .finish()
    }
}

impl Stream {
    /// The engine side never dials a path: the host claims a block in the
    /// table and the listener accepts it. Kept for `ipc::probe`, which
    /// treats the error as "nothing answering".
    pub fn connect<P: AsRef<Path>>(_path: P) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "no client connections to the in-module IPC table",
        ))
    }

    fn from_accepted(table: &Arc<Table>, block: usize) -> Self {
        Self {
            shared: Arc::new(StreamShared::new(Arc::clone(table), block)),
        }
    }

    /// Another handle to the same connection, sharing shutdown state and
    /// timeouts.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            shared: Arc::clone(&self.shared),
        })
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.shared.shutdown(how);
        Ok(())
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        check_timeout(dur)?;
        *self
            .shared
            .read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dur;
        Ok(())
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        check_timeout(dur)?;
        *self
            .shared
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = dur;
        Ok(())
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(*self
            .shared
            .read_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(*self
            .shared
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()))
    }

    fn read_some(&self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = self.read_timeout()?;
        self.shared.read(buf, timeout)
    }

    fn write_some(&self, buf: &[u8]) -> io::Result<usize> {
        let timeout = self.write_timeout()?;
        self.shared.write(buf, timeout)
    }
}

fn check_timeout(dur: Option<Duration>) -> io::Result<()> {
    if dur == Some(Duration::ZERO) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot set a 0 duration timeout",
        ));
    }
    Ok(())
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_some(buf)
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_some(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_some(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_some(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct ListenerState {
    last_bell: u32,
    announced: bool,
    pending: std::collections::VecDeque<Stream>,
}

/// The engine's IPC listener: accepts blocks the host claimed in the table.
pub struct Listener {
    table: Arc<Table>,
    nonblocking: AtomicBool,
    state: Mutex<ListenerState>,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("count", &self.table.count)
            .finish()
    }
}

impl Listener {
    fn from_table(table: Arc<Table>) -> Self {
        Self {
            table,
            nonblocking: AtomicBool::new(false),
            state: Mutex::new(ListenerState::default()),
        }
    }

    /// Bind `path` (ignored: the transport lives in the IPC table) and
    /// publish the table once through `ipc_ready`.
    #[cfg(target_os = "wasi")]
    pub fn bind<P: AsRef<Path>>(_path: P) -> io::Result<Self> {
        Ok(Self::from_table(global_table()))
    }

    /// Native tests create a listener over a table they also hold.
    #[cfg(test)]
    fn bind_table(table: Arc<Table>) -> Self {
        Self::from_table(table)
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.nonblocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    pub fn accept(&self) -> io::Result<(Stream, ())> {
        loop {
            let bell = self.table.doorbell().load(Ordering::Acquire);
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.last_bell != bell {
                    state.last_bell = bell;
                    state.announced = true;
                }
                if state.announced {
                    // Drain every claim announced so far into the queue;
                    // accept returns one stream per call.
                    for block in 0..self.table.count {
                        let state_word = self.table.state_word(block);
                        let current = state_word.load(Ordering::Acquire);
                        if current == STATE_CLAIMED && !self.table.is_active(block) {
                            if state_word
                                .compare_exchange(
                                    STATE_CLAIMED,
                                    STATE_ACCEPTED,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                self.table.set_active(block, true);
                                state
                                    .pending
                                    .push_back(Stream::from_accepted(&self.table, block));
                            }
                        } else if current == STATE_HOST_CLOSED && !self.table.is_active(block) {
                            // The host aborted a claim before the engine took it.
                            let _ = state_word.compare_exchange(
                                STATE_HOST_CLOSED,
                                STATE_FREE,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                        }
                    }
                    state.announced = false;
                }
                if let Some(stream) = state.pending.pop_front() {
                    return Ok((stream, ()));
                }
            }
            if self.nonblocking.load(Ordering::Acquire) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let expected = self.table.doorbell().load(Ordering::Acquire);
            futex_wait(self.table.doorbell(), expected, None);
        }
    }
}

#[cfg(target_os = "wasi")]
fn global_table() -> Arc<Table> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Arc<Table>> = OnceLock::new();
    Arc::clone(TABLE.get_or_init(|| {
        let table = Table::new(4, 1 << 20, true);
        crate::host::ipc_ready(table.addr_of(0), table.count as u32);
        table
    }))
}

#[cfg(target_os = "wasi")]
fn global_player_table() -> Arc<Table> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Arc<Table>> = OnceLock::new();
    Arc::clone(TABLE.get_or_init(|| {
        let table = Table::new(1, 1 << 20, true);
        crate::host::player_ready(table.addr_of(0), table.count as u32);
        table
    }))
}

/// The local player's control channel: one connection block over a second
/// shared-memory table, published once through `audivane::player_ready`.
#[cfg(target_os = "wasi")]
pub fn player_listener() -> Listener {
    Listener::from_table(global_player_table())
}

#[cfg(test)]
mod tests;

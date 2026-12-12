//! The COM objects (class factories, driver instances) and the host
//! thread.
//!
//! Locking: the host's control calls (`init`, `createBuffers`, `start`,
//! `stop`, ...) take the instance's state lock, and never wait for a host
//! thread or a host callback while holding it. Calls a host may make from
//! inside its buffer switch (`getSamplePosition`, `getLatencies`,
//! `getSampleRate`, `setSampleRate`) only touch atomics and a read lock
//! that writers take only while no run is active.
//!
//! Each `start` begins a run ([`Live`]): a host thread that calls the
//! buffer switch, a dispatcher thread that delivers at most one reset
//! request, and the connection both use. The instance is idle, running,
//! stopping (a `stop` waits for the run outside the lock) or retiring (a
//! stop timed out while host code still ran on the run's threads). While
//! a run is stopping or retiring, or a reset handler runs on another
//! thread (it may outlive the run that delivered it), `stop`, `start`,
//! `createBuffers`, `disposeBuffers` and `init` wait for it (bounded,
//! outside the lock) or refuse, so two runs never call the host at once.
//!
//! The connection is per engine run (every engine run has its own
//! sections) and per claim (a nonce in the owner word): an old connection
//! can only touch its own stream. After the engine restarts, the next
//! `init` or `start` connects again; a running host thread waits (bounded)
//! for the new engine before it asks for a reset, so the host's reopen
//! finds the engine up.

use crate::abi::*;
use crate::plan::{self, BlockClock};
use audivane_win_player_out_contract::security::{self, READ_CONTROL, User};
use audivane_win_player_out_contract::{
    DRIVERS, EP_DIRECT, EP_DSP, INDEX_BYTES, INDEX_MAGIC, INDEX_NAME, Index, RATES, SECTION_BYTES,
    View, pack, rate_mask, section_name, space_event_name, unpack,
};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, STILL_ACTIVE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::Media::timeGetTime;
use windows_sys::Win32::System::LibraryLoader::{
    FreeLibraryAndExitThread, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleHandleExW,
};
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, CreateThread,
    EVENT_MODIFY_STATE, GetCurrentProcessId, GetCurrentThreadId, GetExitCodeProcess, INFINITE,
    OpenEventW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};

const SYNCHRONIZE: u32 = 0x0010_0000;
const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_POINTER: i32 = 0x8000_4003_u32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110_u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: i32 = 0x8004_0111_u32 as i32;
const IID_IUNKNOWN: Guid = Guid::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_ICLASSFACTORY: Guid = Guid::from_u128(0x00000001_0000_0000_c000_000000000046);

const NOT_RUNNING: &str = "Audivane is not running. Start Audivane, then choose this output again.";
const OTHER_ACCOUNT: &str = "Audivane runs in another Windows account. Start it in this account.";
const MISMATCH: &str = "This output does not match the running Audivane. Run Audivane setup again.";
const FOREIGN: &str =
    "Another Windows account holds this output. Sign it out or restart Windows, then try again.";
const STILL_STOPPING: &str =
    "The previous playback is still stopping. Wait a moment, then play again.";
const RATE_GONE: &str =
    "The DAC cannot play the chosen sample rate on this output. Choose another rate.";

/// How long a stream waits for the previous one to play out.
const DRAIN_WAIT: Duration = Duration::from_millis(500);
/// How long `stop` (and the calls that wait for a stopping run) wait for
/// a run's threads to leave host code.
const STOP_WAIT: Duration = Duration::from_secs(2);
/// How long a rate change may take until the DAC plays it; after that the
/// run asks for a reset.
const ACK_WAIT: Duration = Duration::from_secs(3);
/// How long a running host waits for a restarted engine before it asks
/// for a reset anyway.
const ENGINE_WAIT: Duration = Duration::from_secs(10);

/// Live driver instances and threads, for `DllCanUnloadNow`.
static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn busy_message(ep: usize) -> &'static str {
    if ep == EP_DIRECT {
        "Another player is using Audivane Direct. Close it, or choose Audivane DSP."
    } else {
        "Another player is using Audivane DSP. Close it, or choose Audivane Direct."
    }
}

/// Copy `text` NUL-terminated into a host buffer of `cap` bytes.
unsafe fn put_text(dst: *mut u8, cap: usize, text: &str) {
    if dst.is_null() || cap == 0 {
        return;
    }
    let n = text.len().min(cap - 1);
    // SAFETY: the host passes a buffer of at least `cap` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), dst, n);
        *dst.add(n) = 0;
    }
}

/// Whether process `pid` still runs (unknown counts as running).
fn alive(pid: u32) -> bool {
    // SAFETY: a query-only handle, closed below.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0;
        let ok = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        ok == 0 || code == STILL_ACTIVE as u32
    }
}

fn system_time_ns() -> u64 {
    // SAFETY: no arguments. The interface asks for a timeGetTime() base.
    u64::from(unsafe { timeGetTime() }) * 1_000_000
}

fn current_thread() -> u32 {
    // SAFETY: no arguments.
    unsafe { GetCurrentThreadId() }
}

/// Run `f` on a new thread that keeps this DLL loaded until it exited:
/// it takes a module reference first and leaves through
/// `FreeLibraryAndExitThread`, so `DllCanUnloadNow` never lets COM unmap
/// code the thread still runs (its `OBJECTS` count drops inside `f`).
fn spawn_pinned(f: impl FnOnce() + Send + 'static) -> bool {
    struct Start {
        module: HMODULE,
        f: Box<dyn FnOnce() + Send>,
    }
    unsafe extern "system" fn entry(p: *mut c_void) -> u32 {
        // SAFETY: the box `spawn_pinned` handed over.
        let start = unsafe { Box::from_raw(p.cast::<Start>()) };
        let module = start.module;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(start.f));
        // SAFETY: the reference taken in `spawn_pinned`; does not return.
        unsafe { FreeLibraryAndExitThread(module, 0) }
    }
    let mut module: HMODULE = null_mut();
    // SAFETY: an address inside this DLL; the reference is ours.
    let pinned = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            (current_thread as fn() -> u32 as *const ()).cast(),
            &mut module,
        )
    } != 0;
    if !pinned {
        return false;
    }
    let start = Box::into_raw(Box::new(Start {
        module,
        f: Box::new(f),
    }));
    // SAFETY: `entry` takes ownership of `start` when the thread runs.
    let thread = unsafe { CreateThread(null(), 0, Some(entry), start.cast(), 0, null_mut()) };
    if thread.is_null() {
        // SAFETY: the thread never ran: the box and the reference are ours.
        unsafe {
            drop(Box::from_raw(start));
            FreeLibrary(module);
        }
        return false;
    }
    // SAFETY: our handle; the thread runs on without it.
    unsafe { CloseHandle(thread) };
    true
}

/// Wait until `done`, at most until `until` (1 ms steps).
fn wait_until(until: Instant, done: impl Fn() -> bool) -> bool {
    while !done() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    done()
}

// ------------------------------------------------------------------ section

/// The engine's index and one endpoint's objects of its current run,
/// opened by a player.
struct Section {
    index_map: HANDLE,
    index_base: MEMORY_MAPPED_VIEW_ADDRESS,
    mapping: HANDLE,
    base: MEMORY_MAPPED_VIEW_ADDRESS,
    space: HANDLE,
    engine: HANDLE,
    /// The engine run's token.
    token: u64,
}

impl Section {
    /// Open the index and the current run's section and event for `ep`,
    /// check they are this user's only and laid out as this driver
    /// expects. The index's engine process ID is only used to see whether
    /// that process runs.
    fn open(ep: usize, user: &User) -> Result<Self, &'static str> {
        let mut s = Self {
            index_map: null_mut(),
            index_base: MEMORY_MAPPED_VIEW_ADDRESS { Value: null_mut() },
            mapping: null_mut(),
            base: MEMORY_MAPPED_VIEW_ADDRESS { Value: null_mut() },
            space: null_mut(),
            engine: null_mut(),
            token: 0,
        };
        let absent = || {
            // SAFETY: no arguments.
            if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
                OTHER_ACCOUNT
            } else {
                NOT_RUNNING
            }
        };
        // SAFETY: plain Win32 calls; every handle is owned by `s` and
        // closed on the error paths by its drop.
        unsafe {
            let name = wide(INDEX_NAME);
            s.index_map = OpenFileMappingW(FILE_MAP_READ | READ_CONTROL, 0, name.as_ptr());
            if s.index_map.is_null() {
                return Err(absent());
            }
            security::check(s.index_map, user).map_err(|_| FOREIGN)?;
            s.index_base = MapViewOfFile(s.index_map, FILE_MAP_READ, 0, 0, INDEX_BYTES);
            if s.index_base.Value.is_null() {
                return Err(MISMATCH);
            }
            let Some((token, pid)) = s.index().current() else {
                return Err(if s.index().magic.load(Acquire) == INDEX_MAGIC {
                    MISMATCH
                } else {
                    NOT_RUNNING
                });
            };
            s.token = token;
            let name = wide(&section_name(token, ep));
            let access = FILE_MAP_READ | FILE_MAP_WRITE | READ_CONTROL;
            s.mapping = OpenFileMappingW(access, 0, name.as_ptr());
            if s.mapping.is_null() {
                return Err(absent());
            }
            security::check(s.mapping, user).map_err(|_| FOREIGN)?;
            s.base = MapViewOfFile(
                s.mapping,
                FILE_MAP_READ | FILE_MAP_WRITE,
                0,
                0,
                SECTION_BYTES,
            );
            if s.base.Value.is_null() || !s.view().valid() {
                return Err(MISMATCH);
            }
            if s.view().closing() {
                return Err(NOT_RUNNING);
            }
            let event = wide(&space_event_name(token, ep));
            s.space = OpenEventW(
                SYNCHRONIZE | EVENT_MODIFY_STATE | READ_CONTROL,
                0,
                event.as_ptr(),
            );
            if s.space.is_null() {
                return Err(NOT_RUNNING);
            }
            security::check(s.space, user).map_err(|_| FOREIGN)?;
            s.engine = OpenProcess(SYNCHRONIZE, 0, pid);
            if s.engine.is_null() || WaitForSingleObject(s.engine, 0) == WAIT_OBJECT_0 {
                return Err(NOT_RUNNING);
            }
            Ok(s)
        }
    }

    fn index(&self) -> &Index {
        // SAFETY: the view maps INDEX_BYTES, page aligned, until drop.
        unsafe { Index::from_raw(self.index_base.Value.cast()) }
    }

    fn view(&self) -> View<'_> {
        // SAFETY: the view maps SECTION_BYTES, page aligned, until drop.
        unsafe { View::from_raw(self.base.Value.cast()) }
    }

    fn engine_alive(&self) -> bool {
        // SAFETY: a live process handle.
        unsafe { WaitForSingleObject(self.engine, 0) != WAIT_OBJECT_0 }
    }

    /// The engine run this section belongs to is over or ending.
    fn engine_gone(&self) -> bool {
        let v = self.view();
        !v.valid()
            || v.closing()
            || self.index().current().is_none_or(|(t, _)| t != self.token)
            || !self.engine_alive()
    }

    /// A newer engine run than ours is up.
    fn new_engine_up(&self) -> bool {
        self.index()
            .current()
            .is_some_and(|(t, pid)| t != self.token && alive(pid))
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        // SAFETY: owned handles and views (null ones are skipped).
        unsafe {
            for v in [self.base, self.index_base] {
                if !v.Value.is_null() {
                    UnmapViewOfFile(v);
                }
            }
            for h in [self.engine, self.space, self.mapping, self.index_map] {
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
        }
    }
}

// --------------------------------------------------------------- connection

/// Outcomes of a rate change, for [`Shared::outcome`].
const ACCEPTED: u32 = 1;
const REFUSED: u32 = 2;
const TIMED_OUT: u32 = 3;

/// One claim of one endpoint in one engine run: what the driver instance
/// and its run share. Lives until both let go; releases its claim once.
struct Shared {
    ep: usize,
    section: Section,
    /// Our owner word (claim nonce and process ID).
    owner: u64,
    /// The section's reset epoch when connecting.
    epoch: u32,
    released: AtomicBool,
    rate: AtomicU32,
    buffer: AtomicU32,
    /// A run is active (between `start` and `stop`).
    running: AtomicBool,
    /// A rate change for the host thread ([`pack`]: request ID, rate; 0:
    /// none), and the last applied one ([`pack`]: request ID, `seq`).
    pending: AtomicU64,
    applied: AtomicU64,
    requests: AtomicU32,
    /// The outcome of the last watched rate change ([`pack`]: `seq`, one
    /// of [`ACCEPTED`], [`REFUSED`], [`TIMED_OUT`]).
    outcome: AtomicU64,
    /// The current stream ([`pack`]: its `seq` and rate; 0: none yet).
    stream: AtomicU64,
    /// Rates the DAC refused ([`rate_mask`] bits), while the published
    /// rates stay what they were then (`refused_under`), so a host that
    /// resets does not choose the same rate again.
    refused: AtomicU32,
    refused_under: AtomicU32,
    /// The host thread's ID while it runs (0: none).
    callback_thread: AtomicU32,
    /// Sample position and system time of the current block.
    position: AtomicU64,
    stamp_ns: AtomicU64,
    advancing: AtomicBool,
    /// The run asked for a reset: its stream is over.
    dead: AtomicBool,
}

// SAFETY: handles are process-wide; the views are only used through
// atomics.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        self.release();
    }
}

impl Shared {
    /// Connect to the engine's endpoint `ep` and claim it.
    fn connect(ep: usize, prev: Option<&Shared>) -> Result<Self, &'static str> {
        let user = User::current().map_err(|_| NOT_RUNNING)?;
        let section = Section::open(ep, &user)?;
        // SAFETY: no arguments.
        let pid = unsafe { GetCurrentProcessId() };
        let v = section.view();
        let owner = v.claim(pid, alive).map_err(|_| busy_message(ep))?;
        let (_, last) = v.format();
        let rate = [
            prev.map_or(0, |p| p.rate.load(Relaxed)),
            last,
            44_100,
            48_000,
        ]
        .into_iter()
        .chain(RATES.iter().copied())
        .find(|&r| v.accepts(r))
        .unwrap_or(48_000);
        let epoch = v.header.reset_epoch.load(Acquire);
        let sh = Self {
            ep,
            owner,
            epoch,
            released: AtomicBool::new(false),
            rate: AtomicU32::new(rate),
            buffer: AtomicU32::new(plan::preferred_buffer(rate) as u32),
            running: AtomicBool::new(false),
            pending: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            requests: AtomicU32::new(0),
            outcome: AtomicU64::new(0),
            stream: AtomicU64::new(0),
            refused: AtomicU32::new(0),
            refused_under: AtomicU32::new(0),
            callback_thread: AtomicU32::new(0),
            position: AtomicU64::new(0),
            stamp_ns: AtomicU64::new(0),
            advancing: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            section,
        };
        if let Some(p) = prev {
            sh.buffer.store(p.buffer.load(Relaxed), Relaxed);
            // The same engine run: what its DAC refused stays refused.
            if p.section.token == sh.section.token {
                sh.refused.store(p.refused.load(Relaxed), Relaxed);
                sh.refused_under
                    .store(p.refused_under.load(Relaxed), Relaxed);
            }
        }
        Ok(sh)
    }

    fn view(&self) -> View<'_> {
        self.section.view()
    }

    /// Give the endpoint up (once; a later claim is untouched).
    fn release(&self) {
        if !self.released.swap(true, AcqRel) {
            self.view().release(self.owner);
        }
    }

    /// End our stream (a later claim's is untouched).
    fn end(&self) {
        self.view().end(self.owner);
    }

    /// The engine went away, restarted, lost the DAC or freed us.
    fn lost(&self) -> bool {
        let v = self.view();
        self.section.engine_gone()
            || v.header.reset_epoch.load(Acquire) != self.epoch
            || !v.owns(self.owner)
    }

    fn usable(&self) -> bool {
        !self.dead.load(Acquire) && !self.released.load(Acquire) && !self.lost()
    }

    fn target(&self, buffer: usize) -> usize {
        let h = self.view().header;
        plan::target_frames(
            self.ep,
            self.rate.load(Relaxed),
            buffer,
            h.period_ns.load(Relaxed),
        )
    }

    /// Whether the endpoint takes `rate` now: published, and not refused
    /// by the DAC since the rates were published.
    fn accepts(&self, rate: u32) -> bool {
        let v = self.view();
        let refused = self.refused.load(Acquire) & rate_mask([rate]) != 0
            && self.refused_under.load(Acquire) == v.header.rate_mask.load(Acquire);
        v.accepts(rate) && !refused
    }

    /// The DAC refused `rate`.
    fn note_refused(&self, rate: u32) {
        let mask = self.view().header.rate_mask.load(Acquire);
        if self.refused_under.swap(mask, AcqRel) != mask {
            self.refused.store(0, Release);
        }
        self.refused.fetch_or(rate_mask([rate]), AcqRel);
    }

    /// Start our stream at `rate` (nothing when the claim is gone).
    fn begin(&self, rate: u32) -> Option<u64> {
        let seq = self.view().begin(self.owner, rate)?;
        self.rate.store(rate, Relaxed);
        self.stream.store(pack(seq, rate), Release);
        Some(seq)
    }

    /// The engine said the DAC cannot play the current stream.
    fn refused_now(&self) -> Option<u32> {
        let (seq, rate) = unpack(self.stream.load(Acquire));
        (seq != 0 && self.view().header.refused_seq.load(Acquire) == seq).then_some(rate)
    }

    /// Wait (at most `limit`) until everything queued played out. `false`
    /// when `stop` was set meanwhile.
    fn drain(&self, limit: Duration, stop: HANDLE) -> bool {
        let until = Instant::now() + limit;
        let handles = [stop, self.section.space];
        while self.view().queued() > 0 && Instant::now() < until && !self.lost() {
            // SAFETY: live handles.
            if unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 5) } == WAIT_OBJECT_0 {
                return false;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------- run

/// The reset handlers running now, by dispatcher thread, across an
/// instance's runs: a handler may stop and restart the instance, so it
/// can outlive the run that delivered it.
#[derive(Default)]
struct Deliveries(Mutex<Vec<u32>>);

impl Deliveries {
    fn list(&self) -> MutexGuard<'_, Vec<u32>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No reset handler runs, other than on the calling thread.
    fn calm(&self) -> bool {
        let me = current_thread();
        self.list().iter().all(|&t| t == me)
    }
}

/// Reset delivery of a run ([`Run::delivery`]).
const NO_RESET: u8 = 0;
const RESET_PENDING: u8 = 1;
const RESET_IN_FLIGHT: u8 = 2;
const RESET_DONE: u8 = 3;
const RESET_CANCELLED: u8 = 4;

/// One `start` to `stop`: its own events and completion flags, so a late
/// thread never sees a later run's.
struct Run {
    /// Manual-reset: the run stops.
    stop: HANDLE,
    /// Auto-reset: the dispatcher has a reset request to deliver.
    reset: HANDLE,
    delivery: AtomicU8,
    /// The host thread left host code and ended our stream.
    finished: AtomicBool,
    thread_id: AtomicU32,
    /// The dispatcher thread's ID.
    dispatcher_id: AtomicU32,
}

// SAFETY: process-wide event handles and atomics.
unsafe impl Send for Run {}
unsafe impl Sync for Run {}

impl Run {
    fn new() -> Option<Arc<Self>> {
        // SAFETY: unnamed events, owned by the run.
        let (stop, reset) = unsafe {
            (
                CreateEventW(null(), 1, 0, null()),
                CreateEventW(null(), 0, 0, null()),
            )
        };
        let run = Arc::new(Self {
            stop,
            reset,
            delivery: AtomicU8::new(NO_RESET),
            finished: AtomicBool::new(false),
            thread_id: AtomicU32::new(0),
            dispatcher_id: AtomicU32::new(0),
        });
        (!stop.is_null() && !reset.is_null()).then_some(run)
    }

    fn stopped(&self) -> bool {
        // SAFETY: a live event.
        unsafe { WaitForSingleObject(self.stop, 0) == WAIT_OBJECT_0 }
    }

    /// Stop the run: no reset is delivered from now on.
    fn cancel(&self) {
        // SAFETY: a live event.
        unsafe { SetEvent(self.stop) };
        for from in [NO_RESET, RESET_PENDING] {
            let _ = self
                .delivery
                .compare_exchange(from, RESET_CANCELLED, AcqRel, Acquire);
        }
    }

    /// Ask the dispatcher to deliver a reset request (once per run).
    fn ask_reset(&self) {
        if self
            .delivery
            .compare_exchange(NO_RESET, RESET_PENDING, AcqRel, Acquire)
            .is_ok()
        {
            // SAFETY: a live event.
            unsafe { SetEvent(self.reset) };
        }
    }

    /// No thread of this run is in host code (the caller's own dispatcher
    /// thread excepted: a host may stop from its reset handler).
    fn quiescent(&self) -> bool {
        self.finished.load(Acquire)
            && (self.delivery.load(Acquire) != RESET_IN_FLIGHT
                || self.dispatcher_id.load(Acquire) == current_thread())
    }

    /// Deliver at most one reset request, never after the run stopped.
    /// Runs on its own thread: a host may stop, rebuild and restart inside
    /// its handler.
    fn dispatch(&self, message: Option<AsioMessageFn>, deliveries: &Deliveries) {
        let me = current_thread();
        self.dispatcher_id.store(me, Release);
        let handles = [self.stop, self.reset];
        // SAFETY: live events.
        let woke = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if woke == WAIT_OBJECT_0 + 1 && !self.stopped() {
            // Listed before it can be in flight, until the handler
            // returned: the instance waits for it whatever its phase.
            deliveries.list().push(me);
            if self
                .delivery
                .compare_exchange(RESET_PENDING, RESET_IN_FLIGHT, AcqRel, Acquire)
                .is_ok()
            {
                if let Some(message) = message {
                    // SAFETY: the host's callback; asking for a reset is
                    // allowed from any thread.
                    unsafe { message(MSG_RESET_REQUEST, 0, null_mut(), null_mut()) };
                }
                self.delivery.store(RESET_DONE, Release);
            }
            deliveries.list().retain(|&t| t != me);
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // SAFETY: owned events (null ones are skipped).
        unsafe {
            for h in [self.stop, self.reset] {
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
        }
    }
}

/// A started run, as the instance tracks it. Its threads are detached:
/// they drop what they hold on their way out, so nothing joins them.
struct Live {
    run: Arc<Run>,
    shared: Arc<Shared>,
}

impl Live {
    /// Signal the stop and end the stream (our claim's only).
    fn signal_stop(&self) {
        self.run.cancel();
        self.shared.running.store(false, Release);
        self.shared.advancing.store(false, Release);
        self.shared.end();
    }
}

/// The host's double buffers: per channel, two halves of `size` samples.
struct Buffers {
    ptrs: [*mut u32; 2],
    active: [bool; 2],
    size: usize,
    kind: AsioSampleType,
}

// SAFETY: plain heap blocks shared with the host thread; freed on drop
// only, after both sides let go.
unsafe impl Send for Buffers {}
unsafe impl Sync for Buffers {}

impl Buffers {
    fn new(size: usize, kind: AsioSampleType) -> Self {
        let block = || Box::into_raw(vec![0u32; 2 * size].into_boxed_slice()).cast::<u32>();
        Self {
            ptrs: [block(), block()],
            active: [false; 2],
            size,
            kind,
        }
    }

    fn half(&self, ch: usize, half: usize) -> *mut u32 {
        // SAFETY: within the block of 2 * size samples.
        unsafe { self.ptrs[ch].add(half * self.size) }
    }

    /// One half of a channel as written by the host, or `None` when the
    /// host did not activate it.
    fn read(&self, ch: usize, half: usize) -> Option<&[u32]> {
        // SAFETY: the host finished this half (double-buffer protocol).
        self.active[ch]
            .then(|| unsafe { std::slice::from_raw_parts(self.half(ch, half), self.size) })
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        for p in self.ptrs {
            // SAFETY: allocated in `new` with this length.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, 2 * self.size)) });
        }
    }
}

// ------------------------------------------------------------- host thread

/// Everything the host thread needs, moved into it at `start`.
struct Stream {
    shared: Arc<Shared>,
    run: Arc<Run>,
    buffers: Arc<Buffers>,
    callbacks: AsioCallbacks,
    time_info: bool,
}

impl Stream {
    /// The stream is over: ask the host to reset (from the dispatcher).
    fn request_reset(&self) {
        let sh = &self.shared;
        if sh.dead.swap(true, AcqRel) {
            return;
        }
        sh.advancing.store(false, Release);
        sh.end();
        if !self.run.stopped() {
            self.run.ask_reset();
        }
    }

    /// Copy a half the host filled into the ring.
    fn push(&self, half: usize) {
        let b = &*self.buffers;
        let v = self.shared.view();
        let (l, r) = (b.read(0, half), b.read(1, half));
        let at = |s: Option<&[u32]>, i: usize| s.map_or(0, |s| s[i]);
        if b.kind == ST_FLOAT32_LSB {
            v.write(b.size, |i| {
                [
                    plan::from_f32(f32::from_bits(at(l, i))),
                    plan::from_f32(f32::from_bits(at(r, i))),
                ]
            });
        } else {
            v.write(b.size, |i| {
                [
                    plan::from_i32(at(l, i) as i32),
                    plan::from_i32(at(r, i) as i32),
                ]
            });
            let fine = |s: Option<&[u32]>| {
                s.is_some_and(|s| s.iter().fold(0, |acc, x| acc | x) & 0xff != 0)
            };
            if fine(l) || fine(r) {
                v.header.pcm32.store(1, Relaxed);
            }
        }
    }

    fn switch(&self, time: &mut AsioTime, index: i32, position: u64, clock: &mut BlockClock) {
        let sh = &self.shared;
        let rate = sh.rate.load(Relaxed);
        // A stall longer than the queue plus 100 ms re-anchors the clock.
        let slack = (sh.target(self.buffers.size) as u64 * 1_000_000_000)
            .checked_div(u64::from(rate))
            .unwrap_or(0)
            + 100_000_000;
        let stamp = clock.stamp(position, rate, system_time_ns(), slack);
        sh.position.store(position, Relaxed);
        sh.stamp_ns.store(stamp, Release);
        sh.advancing.store(true, Release);
        // SAFETY: the host's callbacks, called on our thread as the
        // interface defines.
        unsafe {
            if self.time_info
                && let Some(cb) = self.callbacks.buffer_switch_time_info
            {
                let info = &mut time.time_info;
                info.speed = 1.0;
                info.system_time = AsioU64::from(stamp);
                info.sample_position = AsioU64::from(position);
                info.sample_rate = f64::from(rate);
                info.flags = SYSTEM_TIME_VALID | SAMPLE_POSITION_VALID | SAMPLE_RATE_VALID;
                cb(time, index, ASIO_TRUE);
            } else if let Some(cb) = self.callbacks.buffer_switch {
                cb(index, ASIO_TRUE);
            }
        }
    }

    /// Let the previous stream play out (bounded), then begin one at
    /// `rate`, after checking the claim still holds. `None`: stopped
    /// meanwhile, or the claim is gone (the loop then handles the loss).
    fn begin_after_drain(&self, rate: u32) -> Option<u64> {
        let sh = &self.shared;
        // A stop that came while draining (an empty ring never waits)
        // ends here; one after this check is undone on exit.
        if !sh.drain(DRAIN_WAIT, self.run.stop) || self.run.stopped() || sh.lost() {
            return None;
        }
        sh.begin(rate)
    }

    /// The connection is lost. When the engine itself is gone, wait (at
    /// most [`ENGINE_WAIT`] since `since`) for its next run before asking
    /// for a reset, so the host's reopen finds it. `true`: keep waiting.
    fn hold(&self, since: &mut Option<Instant>) -> bool {
        let sh = &self.shared;
        if !sh.section.engine_gone() {
            return false;
        }
        let t0 = *since.get_or_insert_with(Instant::now);
        sh.advancing.store(false, Release);
        !sh.section.new_engine_up() && t0.elapsed() < ENGINE_WAIT
    }

    /// Follow a watched rate change: accepted once the DAC started it,
    /// else refused or timed out (and the run asks for a reset).
    fn watch(&self, watched: &mut Option<(u64, Instant)>) {
        let Some((seq, until)) = *watched else {
            return;
        };
        let sh = &self.shared;
        let h = sh.view().header;
        let code = if h.accepted_seq.load(Acquire) == seq {
            ACCEPTED
        } else if h.refused_seq.load(Acquire) == seq {
            REFUSED
        } else if Instant::now() >= until {
            TIMED_OUT
        } else {
            return;
        };
        *watched = None;
        sh.outcome.store(pack(seq, code), Release);
        if code == TIMED_OUT {
            self.request_reset();
        }
    }

    fn run(self) {
        let sh = Arc::clone(&self.shared);
        let me = current_thread();
        self.run.thread_id.store(me, Release);
        sh.callback_thread.store(me, Release);
        // SAFETY: the MMCSS handle is reverted below.
        let task = unsafe {
            let mut index = 0;
            AvSetMmThreadCharacteristicsW(wide("Pro Audio").as_ptr(), &mut index)
        };
        let v = sh.view();
        let size = self.buffers.size;
        let handles = [self.run.stop, sh.section.space, sh.section.engine];
        // SAFETY: plain data, all zero is valid.
        let mut time: AsioTime = unsafe { std::mem::zeroed() };
        let mut index = 0i32;
        let mut position = 0u64;
        let mut clock = BlockClock::default();
        // The half the host filled at the last switch, not queued yet.
        let mut filled: Option<usize> = None;
        let mut holding = None;
        let mut watched: Option<(u64, Instant)> = None;
        // The first stream: after the previous one played out.
        let mut begun = self.begin_after_drain(sh.rate.load(Relaxed)).is_some();
        loop {
            if self.run.stopped() {
                break;
            }
            if !sh.dead.load(Acquire) {
                if sh.lost() || !begun {
                    if sh.lost() && self.hold(&mut holding) {
                        // SAFETY: a live event.
                        unsafe { WaitForSingleObject(self.run.stop, 50) };
                        continue;
                    }
                    self.request_reset();
                } else if let Some(rate) = sh.refused_now() {
                    sh.note_refused(rate);
                    self.watch(&mut watched);
                    self.request_reset();
                }
            }
            if sh.dead.load(Acquire) {
                // Parked until the host stops this run.
                // SAFETY: a live event.
                unsafe { WaitForSingleObject(self.run.stop, 50) };
                continue;
            }
            self.watch(&mut watched);
            // Pending until applied, so a second setter for the same rate
            // waits for this one.
            let pending = sh.pending.load(Acquire);
            if pending != 0 {
                let (req, rate) = unpack(pending);
                // The last half the host filled is still the old rate's.
                if let Some(half) = filled.take() {
                    self.push(half);
                }
                sh.end();
                let begun_now = self.begin_after_drain(rate);
                if let Some(seq) = begun_now {
                    sh.applied.store(pack(req, seq as u32), Release);
                    watched = Some((seq, Instant::now() + ACK_WAIT));
                }
                let _ = sh.pending.compare_exchange(pending, 0, AcqRel, Relaxed);
                match begun_now {
                    Some(_) => {}
                    None if self.run.stopped() => break,
                    None => begun = false,
                }
                continue;
            }
            let target = sh.target(size);
            v.header
                .prime_frames
                .store(target.saturating_sub(size) as u32, Relaxed);
            if v.queued() + size <= target {
                if let Some(half) = filled.take() {
                    self.push(half);
                }
                self.switch(&mut time, index, position, &mut clock);
                filled = Some(index as usize);
                index ^= 1;
                position += size as u64;
                continue;
            }
            // SAFETY: live handles.
            let woke = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, 20) };
            if woke == WAIT_OBJECT_0 + 2 && !self.hold(&mut holding) {
                self.request_reset();
            }
        }
        sh.advancing.store(false, Release);
        // A stream begun after the stop ended it (a stop between the check
        // in `begin_after_drain` and `begin`) ends before the stop returns.
        sh.end();
        let _ = sh.callback_thread.compare_exchange(me, 0, AcqRel, Relaxed);
        if !task.is_null() {
            // SAFETY: the handle from AvSetMmThreadCharacteristicsW.
            unsafe { AvRevertMmThreadCharacteristics(task) };
        }
        let run = Arc::clone(&self.run);
        drop(self);
        drop(sh);
        run.finished.store(true, Release);
        OBJECTS.fetch_sub(1, AcqRel);
    }
}

// ------------------------------------------------------------------ driver

/// Where an instance's run is.
#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Running(Arc<Live>),
    /// A `stop` waits for this run (outside the lock).
    Stopping(Arc<Live>),
    /// A `stop` timed out while a thread of this run was in host code.
    Retiring(Arc<Live>),
}

impl Phase {
    fn live(&self) -> Option<&Arc<Live>> {
        match self {
            Phase::Idle => None,
            Phase::Running(l) | Phase::Stopping(l) | Phase::Retiring(l) => Some(l),
        }
    }

    fn is(&self, live: &Arc<Live>) -> bool {
        self.live().is_some_and(|l| Arc::ptr_eq(l, live))
    }
}

#[derive(Default)]
struct State {
    error: &'static str,
    buffers: Option<Arc<Buffers>>,
    callbacks: Option<AsioCallbacks>,
    time_info: bool,
    reset_ok: bool,
    phase: Phase,
}

#[repr(C)]
struct Driver {
    vtbl: &'static IAsioVtbl<Driver>,
    refs: AtomicU32,
    ep: usize,
    /// The current connection. Replaced only while no run is active.
    shared: RwLock<Option<Arc<Shared>>>,
    state: Mutex<State>,
    deliveries: Arc<Deliveries>,
}

impl Driver {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn shared(&self) -> Option<Arc<Shared>> {
        self.shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn clsid(&self) -> Guid {
        Guid::from_u128(DRIVERS[self.ep].1)
    }

    /// The state lock once no run is stopping or retiring and no reset
    /// handler runs on another thread: waits for them (bounded, without
    /// the lock), else refuses.
    fn settle(&self) -> Result<MutexGuard<'_, State>, &'static str> {
        let until = Instant::now() + STOP_WAIT;
        loop {
            let mut st = self.state();
            let live = match &st.phase {
                Phase::Stopping(l) | Phase::Retiring(l) => Some(Arc::clone(l)),
                Phase::Idle | Phase::Running(_) => None,
            };
            let done = || live.as_ref().is_none_or(|l| l.run.quiescent()) && self.deliveries.calm();
            if done() {
                if live.is_some() {
                    st.phase = Phase::Idle;
                }
                return Ok(st);
            }
            if Instant::now() >= until {
                st.error = STILL_STOPPING;
                return Err(STILL_STOPPING);
            }
            drop(st);
            wait_until(until, done);
        }
    }

    /// A usable connection: the current one, or a new one to the engine
    /// run now up. Call with the state lock held and no run active.
    fn connect(&self) -> Result<Arc<Shared>, &'static str> {
        let prev = self.shared();
        if let Some(sh) = &prev
            && sh.usable()
        {
            return Ok(Arc::clone(sh));
        }
        if let Some(sh) = &prev {
            sh.release();
        }
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = None;
        let sh = Arc::new(Shared::connect(self.ep, prev.as_deref())?);
        *self.shared.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&sh));
        Ok(sh)
    }

    fn init(&self) -> Result<(), &'static str> {
        let st = self.settle()?;
        if matches!(st.phase, Phase::Running(_)) {
            return Ok(());
        }
        self.connect().map(drop)
    }

    fn start(&self) -> AsioError {
        let Ok(mut st) = self.settle() else {
            return ASE_HW_MALFUNCTION;
        };
        if matches!(st.phase, Phase::Running(_)) {
            return ASE_OK;
        }
        let (Some(buffers), Some(callbacks)) = (st.buffers.clone(), st.callbacks) else {
            return ASE_INVALID_MODE;
        };
        let sh = match self.connect() {
            Ok(sh) => sh,
            Err(e) => {
                st.error = e;
                return ASE_HW_MALFUNCTION;
            }
        };
        // The DAC may have changed since the host chose the rate.
        if !sh.accepts(sh.rate.load(Relaxed)) {
            st.error = RATE_GONE;
            return ASE_NO_CLOCK;
        }
        let Some(run) = Run::new() else {
            return ASE_HW_MALFUNCTION;
        };
        sh.view().header.prime_frames.store(
            sh.target(buffers.size).saturating_sub(buffers.size) as u32,
            Relaxed,
        );
        sh.pending.store(0, Relaxed);
        sh.running.store(true, Release);
        let message = st.reset_ok.then_some(callbacks.asio_message).flatten();
        let r = Arc::clone(&run);
        let deliveries = Arc::clone(&self.deliveries);
        OBJECTS.fetch_add(1, AcqRel);
        let dispatcher = spawn_pinned(move || {
            r.dispatch(message, &deliveries);
            drop(r);
            drop(deliveries);
            OBJECTS.fetch_sub(1, AcqRel);
        });
        if !dispatcher {
            OBJECTS.fetch_sub(1, AcqRel);
            sh.running.store(false, Release);
            return ASE_HW_MALFUNCTION;
        }
        let stream = Stream {
            shared: Arc::clone(&sh),
            run: Arc::clone(&run),
            buffers,
            callbacks,
            time_info: st.time_info,
        };
        OBJECTS.fetch_add(1, AcqRel);
        if !spawn_pinned(move || stream.run()) {
            OBJECTS.fetch_sub(1, AcqRel);
            sh.running.store(false, Release);
            // The dispatcher sees the stop and ends on its own.
            run.cancel();
            return ASE_HW_MALFUNCTION;
        }
        st.phase = Phase::Running(Arc::new(Live { run, shared: sh }));
        ASE_OK
    }

    /// Stop the run: wait for its threads to leave host code, and for a
    /// reset handler on another thread to return (bounded, without the
    /// lock). A run that handler started meanwhile (a host that rebuilds
    /// inside its handler) is stopped too, within the same bound. A run
    /// that does not stop stays retiring, and `stop` fails.
    fn stop(&self) -> AsioError {
        let until = Instant::now() + STOP_WAIT;
        loop {
            let mut st = self.state();
            let live = match &st.phase {
                Phase::Idle => None,
                Phase::Running(l) => {
                    let l = Arc::clone(l);
                    l.signal_stop();
                    st.phase = Phase::Stopping(Arc::clone(&l));
                    Some(l)
                }
                Phase::Stopping(l) | Phase::Retiring(l) => Some(Arc::clone(l)),
            };
            drop(st);
            // From the host thread itself (inside a callback) it cannot be
            // waited for; it ends when the callback returns, and the next
            // call that needs the instance settles it.
            if live
                .as_ref()
                .is_some_and(|l| l.run.thread_id.load(Acquire) == current_thread())
            {
                return ASE_OK;
            }
            let quiet = || live.as_ref().is_none_or(|l| l.run.quiescent());
            wait_until(until, || quiet() && self.deliveries.calm());
            let mut st = self.state();
            if let Some(live) = live
                && st.phase.is(&live)
            {
                if !live.run.quiescent() {
                    st.phase = Phase::Retiring(live);
                    st.error = STILL_STOPPING;
                    return ASE_HW_MALFUNCTION;
                }
                st.phase = Phase::Idle;
            }
            if !self.deliveries.calm() {
                st.error = STILL_STOPPING;
                return ASE_HW_MALFUNCTION;
            }
            if matches!(st.phase, Phase::Idle) {
                return ASE_OK;
            }
            // A reset handler started another run while this waited: stop
            // that one too (past the bound, it is signalled and `stop`
            // fails unless it is already quiet).
        }
    }

    fn create_buffers(
        &self,
        infos: *mut AsioBufferInfo,
        channels: i32,
        size: i32,
        callbacks: *const AsioCallbacks,
    ) -> AsioError {
        let Some(sh) = self.shared() else {
            return ASE_NOT_PRESENT;
        };
        if infos.is_null() || callbacks.is_null() || channels <= 0 {
            return ASE_INVALID_PARAMETER;
        }
        if !plan::valid_buffer(size) {
            return ASE_INVALID_MODE;
        }
        // SAFETY: the host passes `channels` infos and its callbacks.
        let (infos, callbacks) = unsafe {
            (
                std::slice::from_raw_parts_mut(infos, channels as usize),
                *callbacks,
            )
        };
        if callbacks.buffer_switch.is_none() && callbacks.buffer_switch_time_info.is_none() {
            return ASE_INVALID_PARAMETER;
        }
        let mut active = [false; 2];
        for info in infos.iter() {
            if info.is_input != ASIO_FALSE {
                return ASE_INVALID_MODE;
            }
            match usize::try_from(info.channel_num) {
                Ok(ch) if ch < 2 => active[ch] = true,
                _ => return ASE_INVALID_PARAMETER,
            }
        }
        // No second callback session while an old run may still call the
        // old callbacks.
        if self.stop() != ASE_OK {
            return ASE_HW_MALFUNCTION;
        }
        // Asked before taking the lock: the host's code.
        let ask = |selector: i32, value: i32| {
            // SAFETY: the host's callback.
            callbacks
                .asio_message
                .is_some_and(|m| unsafe { m(selector, value, null_mut(), null_mut()) } == 1)
        };
        let time_info = callbacks.buffer_switch_time_info.is_some()
            && ask(MSG_SELECTOR_SUPPORTED, MSG_SUPPORTS_TIME_INFO)
            && ask(MSG_SUPPORTS_TIME_INFO, 0);
        let reset_ok = ask(MSG_SELECTOR_SUPPORTED, MSG_RESET_REQUEST);
        let Ok(mut st) = self.settle() else {
            return ASE_HW_MALFUNCTION;
        };
        if matches!(st.phase, Phase::Running(_)) {
            return ASE_INVALID_MODE;
        }
        let mut buffers = Buffers::new(size as usize, sample_type(self.ep));
        buffers.active = active;
        for info in infos.iter_mut() {
            let ch = info.channel_num as usize;
            info.buffers = [buffers.half(ch, 0).cast(), buffers.half(ch, 1).cast()];
        }
        st.time_info = time_info;
        st.reset_ok = reset_ok;
        st.buffers = Some(Arc::new(buffers));
        st.callbacks = Some(callbacks);
        sh.buffer.store(size as u32, Relaxed);
        ASE_OK
    }

    fn dispose_buffers(&self) -> AsioError {
        if self.state().buffers.is_none() {
            return ASE_INVALID_MODE;
        }
        if self.stop() != ASE_OK {
            return ASE_HW_MALFUNCTION;
        }
        let Ok(mut st) = self.settle() else {
            return ASE_HW_MALFUNCTION;
        };
        if matches!(st.phase, Phase::Running(_)) {
            return ASE_INVALID_MODE;
        }
        st.buffers = None;
        st.callbacks = None;
        ASE_OK
    }

    fn set_sample_rate(&self, rate: AsioSampleRate) -> AsioError {
        let Some(sh) = self.shared() else {
            return ASE_NOT_PRESENT;
        };
        let Some(rate) = plan::exact_rate(rate).filter(|r| sh.accepts(*r)) else {
            return ASE_NO_CLOCK;
        };
        if !sh.running.load(Acquire) {
            sh.rate.store(rate, Relaxed);
            return ASE_OK;
        }
        let on_callback = sh.callback_thread.load(Acquire) == current_thread();
        let until = Instant::now() + DRAIN_WAIT + ACK_WAIT + Duration::from_millis(500);
        // A change to this rate under way (pending until the host thread
        // applied it): wait for its verdict instead of starting another.
        let pending = sh.pending.load(Acquire);
        let (req, want) = if pending != 0 && unpack(pending).1 == rate {
            (unpack(pending).0 as u32, pending)
        } else if pending == 0 && rate == sh.rate.load(Relaxed) {
            // The current stream's rate: settled, unless it came from a
            // change still waiting for the DAC.
            let (_, applied) = unpack(sh.applied.load(Acquire));
            let (current, _) = unpack(sh.stream.load(Acquire));
            if on_callback || applied == 0 || u64::from(applied) != current {
                return ASE_OK;
            }
            return Self::verdict(&sh, None, Some(current), until);
        } else {
            let req = sh.requests.fetch_add(1, AcqRel).wrapping_add(1);
            let want = pack(u64::from(req), rate);
            sh.pending.store(want, Release);
            // SAFETY: a live event (it only wakes the host thread).
            unsafe { SetEvent(sh.section.space) };
            (req, want)
        };
        if on_callback {
            // From inside the buffer switch: applied after it; a refusal or
            // a timeout comes back as a reset request.
            return ASE_OK;
        }
        Self::verdict(&sh, Some((req, want)), None, until)
    }

    /// Wait for the verdict on exactly request `req` (pending as `want`)
    /// or on the stream `seq` it began. The host thread begins the stream
    /// at the new rate after the old one played out, then the engine opens
    /// the DAC and plays it (or refuses); the host thread decides.
    fn verdict(
        sh: &Shared,
        request: Option<(u32, u64)>,
        mut seq: Option<u64>,
        until: Instant,
    ) -> AsioError {
        loop {
            let (applied, s) = unpack(sh.applied.load(Acquire));
            let applied = applied as u32;
            if seq.is_none()
                && let Some((req, _)) = request
                && applied == req
            {
                seq = Some(u64::from(s));
            }
            match (seq, request) {
                (Some(seq), _) => {
                    let (s, code) = unpack(sh.outcome.load(Acquire));
                    if s == seq {
                        return match code {
                            ACCEPTED => ASE_OK,
                            REFUSED => ASE_NO_CLOCK,
                            _ => ASE_HW_MALFUNCTION,
                        };
                    }
                }
                (None, Some((req, want))) => {
                    let pending = sh.pending.load(Acquire);
                    let newer = applied.wrapping_sub(req) as i32 > 0;
                    if (pending != 0 && pending != want) || newer {
                        // Superseded by a later request: this rate is not
                        // the one that plays.
                        return ASE_HW_MALFUNCTION;
                    }
                }
                (None, None) => return ASE_HW_MALFUNCTION,
            }
            if sh.dead.load(Acquire) || !sh.running.load(Acquire) || Instant::now() >= until {
                // Not applied yet, it never will be now; applied, the run
                // asks for a reset on its own timeout.
                if let Some((_, want)) = request {
                    let _ = sh.pending.compare_exchange(want, 0, AcqRel, Relaxed);
                }
                return ASE_HW_MALFUNCTION;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn latencies(&self) -> (i32, i32) {
        let Some(sh) = self.shared() else {
            return (0, 0);
        };
        let buffer = sh.buffer.load(Relaxed) as usize;
        let in_flight = sh.view().header.in_flight.load(Relaxed).max(0) as usize;
        let out = buffer + sh.target(buffer) + in_flight;
        (0, out.min(i32::MAX as usize) as i32)
    }
}

fn sample_type(ep: usize) -> AsioSampleType {
    // Direct takes integers (exact for 16- and 24-bit sources); DSP takes
    // the host's float output as is.
    if ep == EP_DSP {
        ST_FLOAT32_LSB
    } else {
        ST_INT32_LSB
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        // A run that does not stop in time keeps what it uses (its threads
        // hold their own references) and ends on its own; it is signalled
        // whatever started it.
        self.stop();
        let mut st = self.state();
        if let Some(live) = st.phase.live() {
            live.signal_stop();
        }
        st.buffers = None;
        st.phase = Phase::Idle;
    }
}

// ------------------------------------------------------------ vtable glue

unsafe fn this<'a>(p: *mut Driver) -> &'a Driver {
    // SAFETY: COM passes the object it got from us.
    unsafe { &*p }
}

unsafe extern "system" fn query_interface(
    p: *mut Driver,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: valid pointers from the caller.
    unsafe {
        let d = this(p);
        if *iid == IID_IUNKNOWN || *iid == d.clsid() {
            d.refs.fetch_add(1, AcqRel);
            *out = p.cast();
            S_OK
        } else {
            *out = null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(p: *mut Driver) -> u32 {
    // SAFETY: a live object.
    unsafe { this(p).refs.fetch_add(1, AcqRel) + 1 }
}

unsafe extern "system" fn release(p: *mut Driver) -> u32 {
    // SAFETY: a live object; the last reference frees it.
    unsafe {
        let n = this(p).refs.fetch_sub(1, AcqRel) - 1;
        if n == 0 {
            drop(Box::from_raw(p));
            OBJECTS.fetch_sub(1, AcqRel);
        }
        n
    }
}

unsafe extern "system" fn init(p: *mut Driver, _sys: *mut c_void) -> AsioBool {
    // SAFETY: a live object.
    let d = unsafe { this(p) };
    match d.init() {
        Ok(()) => ASIO_TRUE,
        Err(e) => {
            d.state().error = e;
            ASIO_FALSE
        }
    }
}

unsafe extern "system" fn get_driver_name(p: *mut Driver, name: *mut u8) {
    // SAFETY: the interface's name buffer holds 32 bytes.
    unsafe { put_text(name, 32, DRIVERS[this(p).ep].0) };
}

unsafe extern "system" fn get_driver_version(_p: *mut Driver) -> i32 {
    1
}

unsafe extern "system" fn get_error_message(p: *mut Driver, text: *mut u8) {
    // SAFETY: the interface's message buffer holds 124 bytes.
    unsafe { put_text(text, 124, this(p).state().error) };
}

unsafe extern "system" fn start(p: *mut Driver) -> AsioError {
    // SAFETY: a live object.
    unsafe { this(p).start() }
}

unsafe extern "system" fn stop(p: *mut Driver) -> AsioError {
    // SAFETY: a live object.
    let d = unsafe { this(p) };
    if d.shared().is_none() {
        return ASE_NOT_PRESENT;
    }
    d.stop()
}

unsafe extern "system" fn get_channels(
    p: *mut Driver,
    inputs: *mut i32,
    outputs: *mut i32,
) -> AsioError {
    // SAFETY: a live object; null pointers are skipped.
    unsafe {
        if this(p).shared().is_none() {
            return ASE_NOT_PRESENT;
        }
        if !inputs.is_null() {
            *inputs = 0;
        }
        if !outputs.is_null() {
            *outputs = 2;
        }
    }
    ASE_OK
}

unsafe extern "system" fn get_latencies(
    p: *mut Driver,
    input: *mut i32,
    output: *mut i32,
) -> AsioError {
    // SAFETY: a live object; null pointers are skipped.
    unsafe {
        let d = this(p);
        if d.shared().is_none() {
            return ASE_NOT_PRESENT;
        }
        let (i, o) = d.latencies();
        if !input.is_null() {
            *input = i;
        }
        if !output.is_null() {
            *output = o;
        }
    }
    ASE_OK
}

unsafe extern "system" fn get_buffer_size(
    p: *mut Driver,
    min: *mut i32,
    max: *mut i32,
    preferred: *mut i32,
    granularity: *mut i32,
) -> AsioError {
    // SAFETY: a live object; null pointers are skipped.
    unsafe {
        let Some(sh) = this(p).shared() else {
            return ASE_NOT_PRESENT;
        };
        let values = [
            (min, plan::MIN_BUFFER),
            (max, plan::MAX_BUFFER),
            (preferred, plan::preferred_buffer(sh.rate.load(Relaxed))),
            (granularity, -1),
        ];
        for (ptr, v) in values {
            if !ptr.is_null() {
                *ptr = v;
            }
        }
    }
    ASE_OK
}

unsafe extern "system" fn can_sample_rate(p: *mut Driver, rate: AsioSampleRate) -> AsioError {
    // SAFETY: a live object.
    let Some(sh) = (unsafe { this(p) }).shared() else {
        return ASE_NOT_PRESENT;
    };
    if plan::exact_rate(rate).is_some_and(|r| sh.accepts(r)) {
        ASE_OK
    } else {
        ASE_NO_CLOCK
    }
}

unsafe extern "system" fn get_sample_rate(p: *mut Driver, rate: *mut AsioSampleRate) -> AsioError {
    // SAFETY: a live object and the host's pointer.
    unsafe {
        let Some(sh) = this(p).shared() else {
            return ASE_NOT_PRESENT;
        };
        if rate.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        *rate = f64::from(sh.rate.load(Relaxed));
    }
    ASE_OK
}

unsafe extern "system" fn set_sample_rate(p: *mut Driver, rate: AsioSampleRate) -> AsioError {
    // SAFETY: a live object.
    unsafe { this(p).set_sample_rate(rate) }
}

unsafe extern "system" fn get_clock_sources(
    p: *mut Driver,
    clocks: *mut AsioClockSource,
    count: *mut i32,
) -> AsioError {
    // SAFETY: the host passes room for `*count` entries.
    unsafe {
        if this(p).shared().is_none() {
            return ASE_NOT_PRESENT;
        }
        if clocks.is_null() || count.is_null() || *count < 1 {
            return ASE_INVALID_PARAMETER;
        }
        let c = &mut *clocks;
        c.index = 0;
        c.associated_channel = -1;
        c.associated_group = -1;
        c.is_current_source = ASIO_TRUE;
        c.name = [0; 32];
        put_text(c.name.as_mut_ptr(), 32, "Follows the DAC");
        *count = 1;
    }
    ASE_OK
}

unsafe extern "system" fn set_clock_source(_p: *mut Driver, reference: i32) -> AsioError {
    if reference == 0 {
        ASE_OK
    } else {
        ASE_INVALID_PARAMETER
    }
}

unsafe extern "system" fn get_sample_position(
    p: *mut Driver,
    position: *mut AsioSamples,
    stamp: *mut AsioTimeStamp,
) -> AsioError {
    // SAFETY: a live object and the host's pointers.
    unsafe {
        let Some(sh) = this(p).shared() else {
            return ASE_NOT_PRESENT;
        };
        if !sh.advancing.load(Acquire) {
            return ASE_SP_NOT_ADVANCING;
        }
        let t = sh.stamp_ns.load(Acquire);
        if !position.is_null() {
            *position = AsioU64::from(sh.position.load(Relaxed));
        }
        if !stamp.is_null() {
            *stamp = AsioU64::from(t);
        }
    }
    ASE_OK
}

unsafe extern "system" fn get_channel_info(
    p: *mut Driver,
    info: *mut AsioChannelInfo,
) -> AsioError {
    // SAFETY: a live object and the host's pointer.
    unsafe {
        let d = this(p);
        if d.shared().is_none() {
            return ASE_NOT_PRESENT;
        }
        if info.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let i = &mut *info;
        let Ok(ch) = usize::try_from(i.channel) else {
            return ASE_INVALID_PARAMETER;
        };
        if i.is_input != ASIO_FALSE || ch >= 2 {
            return ASE_INVALID_PARAMETER;
        }
        let active = d.state().buffers.as_ref().is_some_and(|b| b.active[ch]);
        i.is_active = if active { ASIO_TRUE } else { ASIO_FALSE };
        i.channel_group = 0;
        i.sample_type = sample_type(d.ep);
        i.name = [0; 32];
        put_text(
            i.name.as_mut_ptr(),
            32,
            if ch == 0 { "Left" } else { "Right" },
        );
    }
    ASE_OK
}

unsafe extern "system" fn create_buffers(
    p: *mut Driver,
    infos: *mut AsioBufferInfo,
    channels: i32,
    size: i32,
    callbacks: *const AsioCallbacks,
) -> AsioError {
    // SAFETY: a live object.
    unsafe { this(p).create_buffers(infos, channels, size, callbacks) }
}

unsafe extern "system" fn dispose_buffers(p: *mut Driver) -> AsioError {
    // SAFETY: a live object.
    unsafe { this(p).dispose_buffers() }
}

unsafe extern "system" fn control_panel(_p: *mut Driver) -> AsioError {
    ASE_NOT_PRESENT
}

unsafe extern "system" fn future(_p: *mut Driver, selector: i32, opt: *mut c_void) -> AsioError {
    match selector {
        FUTURE_CAN_TIME_INFO => ASE_SUCCESS,
        FUTURE_GET_IO_FORMAT if !opt.is_null() => {
            // SAFETY: the host passes an ASIOIoFormat.
            unsafe { (*opt.cast::<AsioIoFormat>()).format_type = IO_FORMAT_PCM };
            ASE_SUCCESS
        }
        FUTURE_SET_IO_FORMAT | FUTURE_CAN_DO_IO_FORMAT if !opt.is_null() => {
            // SAFETY: the host passes an ASIOIoFormat.
            if unsafe { (*opt.cast::<AsioIoFormat>()).format_type } == IO_FORMAT_PCM {
                ASE_SUCCESS
            } else {
                ASE_NOT_PRESENT
            }
        }
        _ => ASE_INVALID_PARAMETER,
    }
}

unsafe extern "system" fn output_ready(_p: *mut Driver) -> AsioError {
    ASE_NOT_PRESENT
}

static DRIVER_VTBL: IAsioVtbl<Driver> = IAsioVtbl {
    query_interface,
    add_ref,
    release,
    init,
    get_driver_name,
    get_driver_version,
    get_error_message,
    start,
    stop,
    get_channels,
    get_latencies,
    get_buffer_size,
    can_sample_rate,
    get_sample_rate,
    set_sample_rate,
    get_clock_sources,
    set_clock_source,
    get_sample_position,
    get_channel_info,
    create_buffers,
    dispose_buffers,
    control_panel,
    future,
    output_ready,
};

// ----------------------------------------------------------- class factory

#[repr(C)]
struct FactoryVtbl {
    query_interface: unsafe extern "system" fn(*mut Factory, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut Factory) -> u32,
    release: unsafe extern "system" fn(*mut Factory) -> u32,
    create_instance:
        unsafe extern "system" fn(*mut Factory, *mut c_void, *const Guid, *mut *mut c_void) -> i32,
    lock_server: unsafe extern "system" fn(*mut Factory, i32) -> i32,
}

#[repr(C)]
struct Factory {
    vtbl: &'static FactoryVtbl,
    ep: usize,
}

unsafe extern "system" fn factory_qi(
    p: *mut Factory,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: valid pointers from the caller.
    unsafe {
        if *iid == IID_IUNKNOWN || *iid == IID_ICLASSFACTORY {
            *out = p.cast();
            S_OK
        } else {
            *out = null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn factory_add_ref(_p: *mut Factory) -> u32 {
    2
}

unsafe extern "system" fn factory_release(_p: *mut Factory) -> u32 {
    1
}

unsafe extern "system" fn factory_create(
    p: *mut Factory,
    outer: *mut c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: the host's pointers; the new object starts with one
    // reference, which the query adds to and the release below drops.
    unsafe {
        *out = null_mut();
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        let ep = (*p).ep;
        OBJECTS.fetch_add(1, AcqRel);
        let d = Box::into_raw(Box::new(Driver {
            vtbl: &DRIVER_VTBL,
            refs: AtomicU32::new(1),
            ep,
            shared: RwLock::new(None),
            state: Mutex::new(State::default()),
            deliveries: Arc::default(),
        }));
        let hr = query_interface(d, iid, out);
        release(d);
        hr
    }
}

unsafe extern "system" fn factory_lock(_p: *mut Factory, lock: i32) -> i32 {
    if lock != 0 {
        LOCKS.fetch_add(1, AcqRel);
    } else {
        let _ = LOCKS.try_update(AcqRel, Acquire, |n| n.checked_sub(1));
    }
    S_OK
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    query_interface: factory_qi,
    add_ref: factory_add_ref,
    release: factory_release,
    create_instance: factory_create,
    lock_server: factory_lock,
};

struct Factories([Factory; 2]);

// SAFETY: immutable statics.
unsafe impl Sync for Factories {}

static FACTORIES: Factories = Factories([
    Factory {
        vtbl: &FACTORY_VTBL,
        ep: EP_DSP,
    },
    Factory {
        vtbl: &FACTORY_VTBL,
        ep: EP_DIRECT,
    },
]);

/// COM entry point: the class factory of one of the two drivers.
///
/// # Safety
///
/// Called by COM with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const Guid,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> i32 {
    if clsid.is_null() || out.is_null() {
        return E_POINTER;
    }
    // SAFETY: valid pointers from COM.
    unsafe {
        *out = null_mut();
        for (ep, (_, id)) in DRIVERS.iter().enumerate() {
            if *clsid == Guid::from_u128(*id) {
                let f = (&FACTORIES.0[ep] as *const Factory).cast_mut();
                return factory_qi(f, iid, out);
            }
        }
    }
    CLASS_E_CLASSNOTAVAILABLE
}

/// COM entry point: unload only with no driver or host thread alive.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> i32 {
    if OBJECTS.load(Acquire) == 0 && LOCKS.load(Acquire) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

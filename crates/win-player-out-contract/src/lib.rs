//! The player output: the "Audivane DSP" and "Audivane Direct" playback
//! drivers that players load in process (the `audivane-player-out` DLL),
//! and the engine side that plays them (`audivane-io-win`).
//!
//! Every engine run creates fresh objects for its own user in the
//! session's `Local\` namespace: per endpoint a section with a [`Header`]
//! and a ring of interleaved stereo `f32` frames, and an auto-reset event
//! the engine sets when it frees ring space. Their names carry the run's
//! token; the small fixed [`INDEX_NAME`] section ([`Index`]) says which run
//! is current. A player connected to an earlier run therefore writes only
//! that run's ring, which nobody reads any more.
//!
//! A player's driver writes, the engine's audio thread consumes once per
//! DAC period, so the DAC is the only clock. Neither side waits on the
//! other in a real-time path: every shared field is an atomic, positions
//! are monotonic frame counts, and ring slots hold `f32` bits in
//! [`AtomicU32`]s.
//!
//! Streams follow the software endpoints' rule (`io-win` `soft.rs`): a
//! stream at a new rate moves the format `seq`, and an exchange planned
//! for another `seq` takes nothing. A new stream normally waits until the
//! previous one played out; when that does not happen in time,
//! [`Header::seq_start`] marks where the new stream starts and the engine
//! skips what is before it. The engine reads a stream's bounds through
//! [`View::snapshot`], which detects a new stream begun meanwhile.
//!
//! Within a run, every claim of an endpoint gets its own nonce
//! ([`Header::owner`]). A stream runs only while [`Header::running`] holds
//! the current owner's nonce, and a driver ends or releases only with
//! compare-exchanges on its own nonce, so a stale claim (a crashed player,
//! an old connection in the same process) can neither end nor keep alive
//! its successor's stream.

use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering::*};

/// `"AVPO"`, set last when the engine has initialised a section.
pub const MAGIC: u32 = u32::from_le_bytes(*b"AVPO");
/// `"AVPI"`, set last when the engine has published an [`Index`].
pub const INDEX_MAGIC: u32 = u32::from_le_bytes(*b"AVPI");
/// Layout version; a driver refuses sections of another version.
pub const VERSION: u32 = 3;
/// Stereo only.
pub const CHANNELS: usize = 2;
/// Ring capacity: one second at 384 kHz.
pub const RING_FRAMES: usize = 384_000;
pub const RING_SAMPLES: usize = RING_FRAMES * CHANNELS;
/// The rates an endpoint can accept (the engine's graph rates); the
/// engine publishes the ones it plays now as a mask over this list
/// ([`Header::rate_mask`]).
pub const RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];
/// [`Header::rate_mask`]: set when the engine knows the DAC's rates (the
/// other bits are then the list, possibly empty). Without it the rates
/// are unknown (no DAC probed yet) and every rate is offered; the engine
/// refuses at open what the DAC cannot play.
pub const KNOWN: u32 = 1 << 31;
/// [`Header::rate_mask`] bits 16 to 30: the engine's probe generation
/// (it moves when the probe is dropped), so a driver can tell a new probe
/// from the same rates published again.
pub const GENERATION_SHIFT: u32 = 16;
pub const GENERATION_MASK: u32 = 0x7fff;
const _: () = assert!(RATES.len() <= GENERATION_SHIFT as usize);

/// Index of the DSP endpoint (as `io-win`'s `EP_DSP`).
pub const EP_DSP: usize = 0;
/// Index of the Direct endpoint.
pub const EP_DIRECT: usize = 1;

/// The index section: which engine run is current.
pub const INDEX_NAME: &str = r"Local\AudivanePlayerOut";

fn ep_name(ep: usize) -> &'static str {
    if ep == EP_DIRECT { "direct" } else { "dsp" }
}

/// The section of endpoint `ep` in the engine run `token`.
pub fn section_name(token: u64, ep: usize) -> String {
    format!(r"Local\AudivanePlayerOut.{token:016x}.{}", ep_name(ep))
}

/// The event the engine of run `token` sets when it frees ring space on
/// endpoint `ep`.
pub fn space_event_name(token: u64, ep: usize) -> String {
    format!(
        r"Local\AudivanePlayerOut.{token:016x}.{}.space",
        ep_name(ep)
    )
}

/// An endpoint's format as one word, so a reader never sees a rate with
/// another stream's `seq`: the sequence in the high 32 bits, the rate in
/// the low 32.
pub fn pack(seq: u64, rate: u32) -> u64 {
    ((seq & 0xffff_ffff) << 32) | u64::from(rate)
}

pub fn unpack(f: u64) -> (u64, u32) {
    (f >> 32, f as u32)
}

/// An owner word: the claim's nonce and the player's process ID (0: free).
pub fn owner_word(nonce: u32, pid: u32) -> u64 {
    (u64::from(nonce) << 32) | u64::from(pid)
}

/// The nonce and process ID of an owner word.
pub fn owner_parts(w: u64) -> (u32, u32) {
    ((w >> 32) as u32, w as u32)
}

/// The mask of `rates` over [`RATES`] (others are left out), without
/// [`KNOWN`].
pub fn rate_mask(rates: impl IntoIterator<Item = u32>) -> u32 {
    rates
        .into_iter()
        .filter_map(|r| RATES.iter().position(|&x| x == r))
        .fold(0, |m, i| m | (1 << i))
}

/// The rates of a mask (without [`KNOWN`]).
pub fn mask_rates(mask: u32) -> impl Iterator<Item = u32> {
    RATES
        .iter()
        .enumerate()
        .filter(move |(i, _)| mask & (1 << i) != 0)
        .map(|(_, r)| *r)
}

/// A stream's bounds, read coherently ([`View::snapshot`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub seq: u64,
    pub rate: u32,
    /// Where the stream starts in the ring (frames before it belong to an
    /// earlier stream).
    pub start: u64,
    /// Frames written so far.
    pub written: u64,
}

/// The index section: the current engine run. Written by the engine only.
#[repr(C, align(64))]
pub struct Index {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub index_bytes: AtomicU32,
    /// The engine's process ID (a driver only checks whether it runs).
    pub engine_pid: AtomicU32,
    /// The current run's token: its objects' names ([`section_name`]).
    pub token: AtomicU64,
}

/// Bytes of the index section.
pub const INDEX_BYTES: usize = size_of::<Index>().next_multiple_of(64);

impl Index {
    /// # Safety
    ///
    /// `base` points to [`INDEX_BYTES`] bytes, 64-byte aligned, mapped for
    /// `'a` and only accessed through atomics.
    pub unsafe fn from_raw<'a>(base: *mut u8) -> &'a Self {
        // SAFETY: as the caller guarantees; every field is atomic.
        unsafe { &*base.cast::<Self>() }
    }

    /// The engine names its run (a fresh or reused index section).
    pub fn publish(&self, engine_pid: u32, token: u64) {
        self.version.store(VERSION, Relaxed);
        self.index_bytes.store(INDEX_BYTES as u32, Relaxed);
        self.engine_pid.store(engine_pid, Relaxed);
        self.token.store(token, Release);
        self.magic.store(INDEX_MAGIC, Release);
    }

    /// The current run's token and engine process ID, when an engine of
    /// this layout published one.
    pub fn current(&self) -> Option<(u64, u32)> {
        let ok = self.magic.load(Acquire) == INDEX_MAGIC
            && self.version.load(Relaxed) == VERSION
            && self.index_bytes.load(Relaxed) == INDEX_BYTES as u32;
        let token = self.token.load(Acquire);
        (ok && token != 0).then(|| (token, self.engine_pid.load(Relaxed)))
    }
}

/// The shared header of one endpoint in one engine run. Engine fields are
/// written by the engine only, driver fields by the owning driver only,
/// except where noted.
#[repr(C, align(64))]
pub struct Header {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub header_bytes: AtomicU32,
    pub ring_frames: AtomicU32,

    // ---- engine
    /// Moves on DAC loss and when the engine exits: a driver that sees it
    /// move asks its host to reset.
    pub reset_epoch: AtomicU32,
    /// The rates the endpoint plays now: [`KNOWN`] and a bit per
    /// [`RATES`] entry (no [`KNOWN`] while unknown), and the probe
    /// generation ([`GENERATION_SHIFT`]).
    pub rate_mask: AtomicU32,
    /// 1 once the engine of this run is shutting down.
    pub closing: AtomicU32,
    /// Claims made so far (drivers take nonces from it).
    pub claims: AtomicU32,
    /// The DAC period, ns (0: no DAC; the engine then consumes on its own
    /// 10 ms clock).
    pub period_ns: AtomicU64,
    /// Ring frames freed by the engine (consumed and taken, or skipped).
    pub read: AtomicU64,
    /// Frames consumed by the engine's exchanges (the position).
    pub consumed: AtomicU64,
    /// QPC time of the DAC reading of the last exchange, ns.
    pub last_qpc_ns: AtomicU64,
    /// Frames consumed and not heard yet at that time.
    pub in_flight: AtomicI64,
    pub exchanges: AtomicU64,
    /// Exchanges that took fewer frames than wanted while a stream ran.
    pub short: AtomicU64,
    /// The latest `seq` the DAC started playing at its rate.
    pub accepted_seq: AtomicU64,
    /// The latest `seq` the DAC cannot play (its rate).
    pub refused_seq: AtomicU64,

    // ---- driver
    /// Who holds the endpoint ([`owner_word`]; 0: free). The engine frees
    /// it when the process is gone.
    pub owner: AtomicU64,
    /// The nonce of the claim whose stream runs (0: none). A stream runs
    /// only while this is the current owner's nonce.
    pub running: AtomicU32,
    /// Frames the driver keeps queued; the engine starts a stream once
    /// this much is readable.
    pub prime_frames: AtomicU32,
    /// The current stream sends integer samples with bits below 24 set:
    /// the engine's `f32` path cannot keep them exact (reported).
    pub pcm32: AtomicU32,
    _reserved: AtomicU32,
    /// Sequence and rate ([`pack`]).
    pub format: AtomicU64,
    /// Ring position where the current `seq` starts.
    pub seq_start: AtomicU64,
    /// Ring frames written by the driver.
    pub written: AtomicU64,
}

/// Header bytes before the ring.
pub const HEADER_BYTES: usize = size_of::<Header>().next_multiple_of(64);
/// Bytes of a section.
pub const SECTION_BYTES: usize = HEADER_BYTES + RING_SAMPLES * size_of::<AtomicU32>();

/// The endpoint is held by a live player.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Busy;

/// A mapped section.
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub header: &'a Header,
    ring: &'a [AtomicU32],
}

impl<'a> View<'a> {
    /// # Safety
    ///
    /// `base` points to [`SECTION_BYTES`] bytes, 64-byte aligned, mapped
    /// for `'a` and only accessed through atomics.
    pub unsafe fn from_raw(base: *mut u8) -> Self {
        // SAFETY: as the caller guarantees; every type here is atomic.
        unsafe {
            Self {
                header: &*base.cast::<Header>(),
                ring: std::slice::from_raw_parts(base.add(HEADER_BYTES).cast(), RING_SAMPLES),
            }
        }
    }

    /// The engine sets a fresh (zeroed) section up for its run.
    pub fn init(&self) {
        let h = self.header;
        h.version.store(VERSION, Relaxed);
        h.header_bytes.store(HEADER_BYTES as u32, Relaxed);
        h.ring_frames.store(RING_FRAMES as u32, Relaxed);
        h.rate_mask.store(0, Relaxed);
        if unpack(h.format.load(Relaxed)).1 == 0 {
            h.format.store(pack(1, 48_000), Relaxed);
        }
        h.magic.store(MAGIC, Release);
    }

    /// Whether the engine initialised the section with this layout.
    pub fn valid(&self) -> bool {
        self.header.magic.load(Acquire) == MAGIC
            && self.header.version.load(Relaxed) == VERSION
            && self.header.header_bytes.load(Relaxed) == HEADER_BYTES as u32
            && self.header.ring_frames.load(Relaxed) == RING_FRAMES as u32
    }

    /// The engine of this run is shutting down.
    pub fn closing(&self) -> bool {
        self.header.closing.load(Acquire) != 0
    }

    /// The published rates, `None` while unknown.
    pub fn rates(&self) -> Option<Vec<u32>> {
        let mask = self.header.rate_mask.load(Acquire);
        (mask & KNOWN != 0).then(|| mask_rates(mask).collect())
    }

    /// Whether the endpoint takes `rate` now (any listed rate while the
    /// DAC's are unknown).
    pub fn accepts(&self, rate: u32) -> bool {
        let mask = self.header.rate_mask.load(Acquire);
        match RATES.iter().position(|&r| r == rate) {
            Some(i) => mask & KNOWN == 0 || mask & (1 << i) != 0,
            None => false,
        }
    }

    pub fn format(&self) -> (u64, u32) {
        unpack(self.header.format.load(Acquire))
    }

    fn slot(&self, frame: u64, ch: usize) -> &AtomicU32 {
        &self.ring[(frame % RING_FRAMES as u64) as usize * CHANNELS + ch]
    }

    // ------------------------------------------------------------ engine

    /// A stream runs: started by the endpoint's current owner.
    pub fn is_running(&self) -> bool {
        let h = self.header;
        let running = h.running.load(Acquire);
        running != 0 && owner_parts(h.owner.load(Acquire)).0 == running
    }

    /// The current stream's bounds, or `None` when a driver began a new
    /// stream while they were read (try again at the next period).
    ///
    /// A driver stores `seq_start`, then `format`, then writes; so with the
    /// same `format` before and after, every frame below `written` was
    /// written for that stream or an earlier one, and `start` is at least
    /// that stream's start.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let h = self.header;
        let before = h.format.load(Acquire);
        let written = h.written.load(Acquire);
        let start = h.seq_start.load(Acquire);
        let after = h.format.load(Acquire);
        if before != after {
            return None;
        }
        let (seq, rate) = unpack(before);
        Some(Snapshot {
            seq,
            rate,
            start: start.min(written),
            written,
        })
    }

    /// Where the current stream's readable frames start after `read`, and
    /// how many there are.
    pub fn readable(s: &Snapshot, read: u64) -> (u64, usize) {
        let start = read.max(s.start).min(s.written);
        let n = (s.written - start).min(RING_FRAMES as u64) as usize;
        (start, n)
    }

    /// Frame `frame` of the ring.
    pub fn frame(&self, frame: u64) -> [f32; 2] {
        [
            f32::from_bits(self.slot(frame, 0).load(Relaxed)),
            f32::from_bits(self.slot(frame, 1).load(Relaxed)),
        ]
    }

    /// Free the endpoint when its player's process is gone (`alive` says
    /// whether a process runs). Its stream ends with it; a player that
    /// claimed the endpoint meanwhile keeps its own. Returns the gone
    /// process.
    pub fn clear_gone_owner(&self, alive: impl Fn(u32) -> bool) -> Option<u32> {
        let h = self.header;
        let word = h.owner.load(Acquire);
        let (nonce, pid) = owner_parts(word);
        if pid == 0 || alive(pid) {
            return None;
        }
        h.owner.compare_exchange(word, 0, AcqRel, Acquire).ok()?;
        let _ = h.running.compare_exchange(nonce, 0, AcqRel, Relaxed);
        Some(pid)
    }

    // ------------------------------------------------------------ driver

    /// Claim the endpoint for process `pid`: when free, or when its
    /// holder's process is gone (`alive`), whose stream then ends.
    /// Returns the claim's owner word.
    pub fn claim(&self, pid: u32, alive: impl Fn(u32) -> bool) -> Result<u64, Busy> {
        let h = self.header;
        let nonce = loop {
            let n = h.claims.fetch_add(1, AcqRel).wrapping_add(1);
            if n != 0 {
                break n;
            }
        };
        let word = owner_word(nonce, pid);
        loop {
            let cur = h.owner.load(Acquire);
            let (old, holder) = owner_parts(cur);
            if cur != 0 && (holder == pid || alive(holder)) {
                return Err(Busy);
            }
            if h.owner.compare_exchange(cur, word, AcqRel, Acquire).is_ok() {
                if cur != 0 {
                    // A crashed player's stream: over before ours begins.
                    let _ = h.running.compare_exchange(old, 0, AcqRel, Relaxed);
                }
                return Ok(word);
            }
        }
    }

    /// Whether `word` still holds the endpoint.
    pub fn owns(&self, word: u64) -> bool {
        self.header.owner.load(Acquire) == word
    }

    /// End `word`'s stream (what is queued still plays out). A later
    /// claim's stream is untouched.
    pub fn end(&self, word: u64) {
        let nonce = owner_parts(word).0;
        let _ = self
            .header
            .running
            .compare_exchange(nonce, 0, AcqRel, Relaxed);
    }

    /// Give the endpoint up (once `word`'s; a later claim is untouched).
    pub fn release(&self, word: u64) {
        self.end(word);
        let _ = self.header.owner.compare_exchange(word, 0, AcqRel, Relaxed);
    }

    /// Frames written and not freed yet.
    pub fn queued(&self) -> usize {
        let h = self.header;
        h.written
            .load(Relaxed)
            .saturating_sub(h.read.load(Acquire))
            .min(RING_FRAMES as u64) as usize
    }

    /// Queue up to `frames` frames, each from `sample(i)`, without waiting.
    /// Returns the frames queued. Only the owner writes.
    pub fn write(&self, frames: usize, mut sample: impl FnMut(usize) -> [f32; 2]) -> usize {
        let h = self.header;
        let n = frames.min(RING_FRAMES - self.queued());
        let at = h.written.load(Relaxed);
        for i in 0..n {
            let [l, r] = sample(i);
            self.slot(at + i as u64, 0).store(l.to_bits(), Relaxed);
            self.slot(at + i as u64, 1).store(r.to_bits(), Relaxed);
        }
        h.written.store(at + n as u64, Release);
        n
    }

    /// Start `word`'s stream at `rate`: what is written from now on
    /// carries the next `seq`. Call after the previous stream played out,
    /// or accept that the engine skips what is left of it. Returns the
    /// stream's `seq`, or `None` when `word` no longer holds the endpoint
    /// (nothing then runs for it).
    pub fn begin(&self, word: u64, rate: u32) -> Option<u64> {
        let h = self.header;
        if !self.owns(word) {
            return None;
        }
        h.seq_start.store(h.written.load(Relaxed), Release);
        let (seq, _) = self.format();
        let seq = (seq + 1) & 0xffff_ffff;
        h.format.store(pack(seq, rate), Release);
        h.pcm32.store(0, Relaxed);
        h.running.store(owner_parts(word).0, Release);
        if !self.owns(word) {
            self.end(word);
            return None;
        }
        Some(seq)
    }
}

/// The two drivers' COM class IDs and names, as registered by setup
/// (`packaging/windows/driver-setup/PlayerOut.cs` lists the same).
pub const DRIVERS: [(&str, u128); 2] = [
    ("Audivane DSP", 0xc53b0c41_c2d5_4e36_b4fe_a63141be697c),
    ("Audivane Direct", 0xdcb532fe_5831_47de_94cd_b0a9855304cc),
];

/// Who may use a section or event. The engine checks objects that
/// already existed when it created them, a driver checks what it opens:
/// another account sharing the Windows session must not be able to feed
/// or read the stream.
#[cfg(windows)]
pub mod security {
    use std::io;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation,
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY,
        TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// `READ_CONTROL`: lets [`check`] read an object's security.
    pub const READ_CONTROL: u32 = 0x0002_0000;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;

    /// This process's user. The buffer is boxed: the `TOKEN_USER` in it
    /// points at its own SID, so it must not move.
    pub struct User(Box<[u64; 64]>);

    impl User {
        pub fn current() -> io::Result<Self> {
            let mut buf = Box::new([0u64; 64]);
            // SAFETY: plain Win32 calls on an owned handle and a sized buffer.
            unsafe {
                let mut token: HANDLE = null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut used = 0;
                let ok = GetTokenInformation(
                    token,
                    TokenUser,
                    buf.as_mut_ptr().cast(),
                    size_of_val(&*buf) as u32,
                    &mut used,
                );
                CloseHandle(token);
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(Self(buf))
        }

        /// The user's SID (valid while `self` lives).
        pub fn sid(&self) -> PSID {
            // SAFETY: the buffer holds a TOKEN_USER (see `current`).
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    /// `Ok` when `user` owns the kernel object `handle` and its access
    /// rules let only `user` and SYSTEM in.
    ///
    /// # Safety
    ///
    /// `handle` is a live kernel object handle opened with
    /// [`READ_CONTROL`].
    pub unsafe fn check(handle: HANDLE, user: &User) -> Result<(), &'static str> {
        let mut owner: PSID = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: out-pointers into `sd`, freed below; ACEs are read
        // within the DACL's count.
        unsafe {
            if GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            ) != 0
            {
                return Err("its security cannot be read");
            }
            let verdict = (|| {
                if owner.is_null() || EqualSid(owner, user.sid()) == 0 {
                    return Err("another account owns it");
                }
                if dacl.is_null() {
                    return Err("everyone may open it");
                }
                for i in 0..u32::from((*dacl).AceCount) {
                    let mut ace = null_mut();
                    if GetAce(dacl, i, &mut ace) == 0 {
                        return Err("its access rules cannot be read");
                    }
                    match (*ace.cast::<ACE_HEADER>()).AceType {
                        ACCESS_DENIED_ACE_TYPE => {}
                        ACCESS_ALLOWED_ACE_TYPE => {
                            // ACCESS_ALLOWED_ACE: header, mask, then the SID.
                            let sid: PSID = ace.cast::<u8>().add(8).cast();
                            if EqualSid(sid, user.sid()) == 0
                                && IsWellKnownSid(sid, WinLocalSystemSid) == 0
                            {
                                return Err("another account may open it");
                            }
                        }
                        _ => return Err("it has unexpected access rules"),
                    }
                }
                Ok(())
            })();
            LocalFree(sd);
            verdict
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{Layout, alloc_zeroed, dealloc};

    struct Mem(*mut u8);

    impl Mem {
        fn new() -> Self {
            let layout = Layout::from_size_align(SECTION_BYTES, 64).unwrap();
            Self(unsafe { alloc_zeroed(layout) })
        }
        fn view(&self) -> View<'_> {
            unsafe { View::from_raw(self.0) }
        }
    }

    impl Drop for Mem {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(SECTION_BYTES, 64).unwrap();
            unsafe { dealloc(self.0, layout) };
        }
    }

    fn readable(v: &View) -> (u64, usize) {
        View::readable(&v.snapshot().unwrap(), v.header.read.load(Relaxed))
    }

    fn fresh() -> Mem {
        let mem = Mem::new();
        mem.view().init();
        mem
    }

    #[test]
    fn layout_is_stable() {
        assert_eq!(size_of::<Header>(), 192);
        assert_eq!(HEADER_BYTES, 192);
        assert_eq!(INDEX_BYTES, 64);
        assert_eq!(std::mem::offset_of!(Header, rate_mask), 20);
        assert_eq!(std::mem::offset_of!(Header, period_ns), 32);
        assert_eq!(std::mem::offset_of!(Header, owner), 104);
        assert_eq!(std::mem::offset_of!(Header, written), 144);
        assert_eq!(std::mem::offset_of!(Index, token), 16);
    }

    #[test]
    fn init_validates_and_the_rates_start_unknown() {
        let mem = Mem::new();
        let v = mem.view();
        assert!(!v.valid());
        v.init();
        assert!(v.valid() && !v.closing());
        assert_eq!(v.rates(), None);
        assert!(RATES.iter().all(|&r| v.accepts(r)));
        assert!(!v.accepts(32_000));
        v.header.rate_mask.store(KNOWN, Relaxed);
        assert_eq!(v.rates(), Some(vec![]));
        assert!(!v.accepts(48_000));
        v.header
            .rate_mask
            .store(KNOWN | rate_mask([48_000, 32_000, 768_000]), Relaxed);
        assert_eq!(v.rates(), Some(vec![48_000, 768_000]));
        assert!(v.accepts(768_000) && !v.accepts(44_100));
    }

    #[test]
    fn writes_wrap_and_stop_at_capacity() {
        let mem = fresh();
        let v = mem.view();
        v.header.read.store(RING_FRAMES as u64 - 3, Relaxed);
        v.header.written.store(RING_FRAMES as u64 - 3, Relaxed);
        assert_eq!(v.write(6, |i| [i as f32, -(i as f32)]), 6);
        let read = v.header.read.load(Relaxed);
        let (start, n) = readable(&v);
        assert_eq!((start, n), (read, 6));
        assert_eq!(v.frame(start + 4), [4.0, -4.0]);
        assert_eq!(v.write(RING_FRAMES, |_| [0.0; 2]), RING_FRAMES - 6);
        assert_eq!(v.write(1, |_| [0.0; 2]), 0);
    }

    #[test]
    fn a_new_stream_skips_what_the_old_one_left() {
        let mem = fresh();
        let v = mem.view();
        let me = v.claim(5, |_| true).unwrap();
        let first = v.begin(me, 44_100).unwrap();
        v.write(10, |_| [1.0, 1.0]);
        let second = v.begin(me, 96_000).unwrap();
        assert_eq!(second, first + 1);
        assert_eq!(v.format(), (second, 96_000));
        v.write(4, |_| [2.0, 2.0]);
        let s = v.snapshot().unwrap();
        assert_eq!(
            (s.seq, s.rate, s.start, s.written),
            (second, 96_000, 10, 14)
        );
        let (start, n) = View::readable(&s, 0);
        assert_eq!((start, n), (10, 4));
        assert_eq!(v.frame(start), [2.0, 2.0]);
    }

    #[test]
    fn a_live_holder_keeps_the_endpoint_and_each_claim_is_new() {
        let mem = fresh();
        let v = mem.view();
        let a = v.claim(5, |_| true).unwrap();
        assert_eq!(v.claim(6, |_| true), Err(Busy));
        // The same process again (a second instance) is busy too.
        assert_eq!(v.claim(5, |_| true), Err(Busy));
        v.release(a);
        let b = v.claim(5, |_| true).unwrap();
        assert_ne!(a, b);
        assert_eq!(owner_parts(b).1, 5);
    }

    #[test]
    fn a_stale_claim_cannot_end_release_or_begin_for_its_successor() {
        let mem = fresh();
        let v = mem.view();
        let old = v.claim(5, |_| true).unwrap();
        v.begin(old, 48_000).unwrap();
        v.release(old);
        let new = v.claim(5, |_| true).unwrap();
        let seq = v.begin(new, 96_000).unwrap();
        assert!(v.is_running());
        // The old connection's late stop, release and rate change.
        v.end(old);
        v.release(old);
        assert_eq!(v.begin(old, 44_100), None);
        assert!(v.is_running() && v.owns(new));
        assert_eq!(v.format(), (seq, 96_000));
    }

    #[test]
    fn a_begin_that_lands_after_the_stop_is_ended_on_the_workers_exit() {
        // The driver's order when a stop comes right after a start: the
        // stop ends the claim's stream before the worker began it, the
        // worker passed its stop check and begins, then exits and ends its
        // claim's stream before the stop returns.
        let mem = fresh();
        let v = mem.view();
        let me = v.claim(5, |_| true).unwrap();
        v.end(me);
        assert!(!v.is_running());
        v.begin(me, 48_000).unwrap();
        assert!(v.is_running());
        v.end(me);
        assert!(!v.is_running() && v.owns(me));
        assert_eq!(v.header.running.load(Relaxed), 0);
    }

    #[test]
    fn the_probe_generation_leaves_the_rates_alone() {
        let mem = fresh();
        let v = mem.view();
        let generation = 0x1234 << GENERATION_SHIFT;
        v.header.rate_mask.store(generation, Relaxed);
        assert_eq!(v.rates(), None);
        assert!(v.accepts(768_000));
        v.header
            .rate_mask
            .store(generation | KNOWN | rate_mask([48_000]), Relaxed);
        assert_eq!(v.rates(), Some(vec![48_000]));
        assert!(!v.accepts(44_100));
    }

    #[test]
    fn taking_over_a_crashed_player_ends_its_stream_first() {
        let mem = fresh();
        let v = mem.view();
        let dead = v.claim(5, |_| true).unwrap();
        v.begin(dead, 48_000).unwrap();
        assert!(v.is_running());
        // Process 5 is gone; the replacement claims before the engine's
        // cleanup and stays stopped.
        let next = v.claim(6, |p| p != 5).unwrap();
        assert!(!v.is_running());
        assert_eq!(v.header.running.load(Relaxed), 0);
        // The engine's cleanup comes late and leaves the new claim alone.
        assert_eq!(v.clear_gone_owner(|p| p != 5), None);
        assert!(v.owns(next));
        v.begin(next, 44_100).unwrap();
        assert!(v.is_running());
    }

    #[test]
    fn cleanup_of_a_gone_player_never_touches_a_successor() {
        let mem = fresh();
        let v = mem.view();
        let dead = v.claim(5, |_| true).unwrap();
        v.begin(dead, 48_000).unwrap();
        assert_eq!(v.clear_gone_owner(|p| p != 5), Some(5));
        assert!(!v.is_running());
        assert_eq!(v.header.owner.load(Relaxed), 0);
        let next = v.claim(6, |p| p != 5).unwrap();
        v.begin(next, 48_000).unwrap();
        // A stale cleanup decision for the gone owner: its exchange fails.
        let h = v.header;
        assert!(h.owner.compare_exchange(dead, 0, AcqRel, Acquire).is_err());
        assert_eq!(v.clear_gone_owner(|p| p != 5), None);
        assert!(v.is_running());
    }

    #[test]
    fn the_index_names_a_run_once_published() {
        let layout = Layout::from_size_align(INDEX_BYTES, 64).unwrap();
        let base = unsafe { alloc_zeroed(layout) };
        let index = unsafe { Index::from_raw(base) };
        assert_eq!(index.current(), None);
        index.publish(7, 0xabc);
        assert_eq!(index.current(), Some((0xabc, 7)));
        assert_eq!(
            section_name(0xabc, EP_DIRECT),
            r"Local\AudivanePlayerOut.0000000000000abc.direct"
        );
        unsafe { dealloc(base, layout) };
    }
}

//! The player output endpoints: the player output drivers ("Audivane
//! DSP", "Audivane Direct") that players load in process, fed through one
//! shared-memory section per endpoint
//! ([`audivane_win_player_out_contract`]).
//!
//! The engine creates the sections and owns the consumer side. The audio
//! thread's calls ([`EndpointBackend::state`], `exchange`, `take`) only
//! read and write atomics in the mapped sections and set the endpoint's
//! space event (one non-blocking `SetEvent`): no waits, no allocation.
//! Stream rules are the software endpoints' (`soft.rs`): the format `seq`
//! moves with every stream, an exchange planned for an older `seq` takes
//! nothing, and kept frames stay in the ring until taken.
//!
//! A stream's bounds are read as one [`Snapshot`]; when a driver begins
//! a new stream meanwhile, the exchange takes nothing from that endpoint
//! this period. Frames an earlier stream left are freed as soon as a new
//! one begins, before the startup gate, so a new stream can always prime.
//!
//! Every engine run creates fresh sections (named by the run's token and
//! published in the index section), so a player still connected to an
//! earlier run never writes into this run's rings.
//!
//! On Windows a worker clears an endpoint whose owning process is gone
//! (a player that crashed mid-stream), so the engine does not wait on a
//! stream nobody writes, and publishes the rates each endpoint plays
//! (unknown until the DAC is probed).

use crate::endpoint::{EndpointBackend, EpFormat, EpState, Exchange, RateSource};
use crate::system::DacParams;
use audivane_win_player_out_contract::{CHANNELS, RING_FRAMES, Snapshot, View};
use std::sync::atomic::Ordering::*;

/// One endpoint's mapped section and its space event.
pub(crate) trait Mapping: Send + 'static {
    fn view(&self) -> View<'_>;
    /// Wake the driver: ring space was freed.
    fn signal(&self);
    /// Another handle on the same section and event (the worker's).
    fn share(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }
}

/// The two endpoints (DSP, Direct) as the audio thread sees them.
pub struct SharedEndpoints<M: Mapping> {
    maps: [M; 2],
    /// Frames the last exchange kept per endpoint and not taken yet, and
    /// where they start in the ring.
    kept: [usize; 2],
    kept_at: [u64; 2],
    rates: Option<RateSource>,
    #[cfg(windows)]
    worker: Option<win::Worker>,
    /// The index section naming this run (kept mapped while it runs).
    #[cfg(windows)]
    index: Option<win::IndexMap>,
}

impl<M: Mapping> SharedEndpoints<M> {
    pub(crate) fn with_maps(maps: [M; 2]) -> Self {
        for m in &maps {
            m.view().init();
        }
        Self {
            maps,
            kept: [0; 2],
            kept_at: [0; 2],
            rates: None,
            #[cfg(windows)]
            worker: None,
            #[cfg(windows)]
            index: None,
        }
    }

    fn read(&self, ep: usize) -> u64 {
        self.maps[ep].view().header.read.load(Relaxed)
    }

    /// Readable frames of the stream in `s`, without what is kept.
    fn readable(&self, ep: usize, s: &Snapshot) -> usize {
        View::readable(s, self.read(ep))
            .1
            .saturating_sub(self.kept[ep])
    }

    /// Free what an earlier stream left before the current one starts
    /// (never frames kept for `take`).
    fn reclaim(&self, ep: usize, s: &Snapshot) {
        let mut to = s.start;
        if self.kept[ep] > 0 {
            to = to.min(self.kept_at[ep]);
        }
        self.free(ep, to);
    }

    /// The current stream's bounds, with an earlier stream's rest freed.
    fn snapshot(&self, ep: usize) -> Option<Snapshot> {
        let s = self.maps[ep].view().snapshot()?;
        self.reclaim(ep, &s);
        Some(s)
    }

    /// Free ring frames up to `to` and wake the driver.
    fn free(&self, ep: usize, to: u64) {
        let h = self.maps[ep].view().header;
        if to > h.read.load(Relaxed) {
            h.read.store(to, Release);
            self.maps[ep].signal();
        }
    }
}

impl<M: Mapping> Drop for SharedEndpoints<M> {
    fn drop(&mut self) {
        for m in &self.maps {
            let h = m.view().header;
            h.period_ns.store(0, Relaxed);
            // A driver sees the engine go, waits for its next run and then
            // resets its host.
            h.closing.store(1, Release);
            h.reset_epoch.fetch_add(1, AcqRel);
            m.signal();
        }
    }
}

impl<M: Mapping> EndpointBackend for SharedEndpoints<M> {
    fn state(&self) -> [EpState; 2] {
        std::array::from_fn(|ep| {
            let v = self.maps[ep].view();
            // A stream begun while reading shows next period.
            let (seq, rate, readable) = match self.snapshot(ep) {
                Some(s) => (s.seq, s.rate, self.readable(ep, &s)),
                None => {
                    let (seq, rate) = v.format();
                    (seq, rate, 0)
                }
            };
            EpState {
                format: EpFormat {
                    rate,
                    channels: CHANNELS as u32,
                    seq,
                },
                running: v.is_running(),
                readable,
            }
        })
    }

    fn clock(&mut self, period: Option<DacParams>) {
        let ns = period.map_or(0, |p| {
            (u64::from(p.period_frames) * 1_000_000_000).div_ceil(u64::from(p.rate.max(1)))
        });
        for m in &self.maps {
            m.view().header.period_ns.store(ns, Relaxed);
        }
    }

    fn dac_lost(&mut self) {
        for m in &self.maps {
            m.view().header.reset_epoch.fetch_add(1, AcqRel);
            m.signal();
        }
    }

    fn ready(&self, ep: usize) -> bool {
        let v = self.maps[ep].view();
        let h = v.header;
        if !v.is_running() {
            return true;
        }
        let prime = (h.prime_frames.load(Relaxed) as usize).min(RING_FRAMES / 2);
        self.snapshot(ep)
            .is_some_and(|s| self.readable(ep, &s) >= prime)
    }

    fn stream_started(&mut self, ep: usize, seq: u64) {
        let v = self.maps[ep].view();
        if v.header.accepted_seq.load(Relaxed) != seq {
            v.header.accepted_seq.store(seq, Release);
            self.maps[ep].signal();
        }
    }

    fn direct_native_only(&self) -> bool {
        true
    }

    fn stream_refused(&mut self, ep: usize, seq: u64) {
        self.maps[ep].view().header.refused_seq.store(seq, Release);
        self.maps[ep].signal();
    }

    fn set_rate_source(&mut self, rates: RateSource) {
        self.rates = Some(rates);
    }

    fn direct_pcm32(&self) -> bool {
        let h = self.maps[crate::endpoint::EP_DIRECT].view().header;
        h.pcm32.load(Relaxed) != 0
    }

    /// Starts the worker only (the status belongs to the composite).
    #[cfg(windows)]
    fn set_volume_port(&mut self, _port: crate::driver::SinkVolumePort) {
        if self.worker.is_none() {
            self.worker = win::Worker::start(&self.maps, self.rates.clone());
        }
    }

    fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
        let mut got = [0usize; 2];
        for (ep, slot) in got.iter_mut().enumerate() {
            let v = self.maps[ep].view();
            let h = v.header;
            h.last_qpc_ns.store(x.qpc_ns, Relaxed);
            h.exchanges.fetch_add(1, Relaxed);
            // Frames kept last time and never taken are dropped now.
            if self.kept[ep] > 0 {
                self.free(ep, self.kept_at[ep] + self.kept[ep] as u64);
                self.kept[ep] = 0;
            }
            // Planned for this stream, and no other begun while reading:
            // otherwise nothing is taken, freed or kept this period.
            let snap = (x.want[ep] > 0)
                .then(|| self.snapshot(ep))
                .flatten()
                .filter(|s| s.seq == x.seq[ep]);
            let Some(snap) = snap else {
                h.in_flight.store(x.in_flight[ep], Relaxed);
                continue;
            };
            let (start, readable) = View::readable(&snap, self.read(ep));
            // Frames of an earlier stream that did not play out.
            self.free(ep, start);
            let n = x.want[ep].min(readable);
            if n < x.want[ep] && v.is_running() {
                h.short.fetch_add(1, Relaxed);
            }
            if x.keep[ep] {
                self.kept[ep] = n;
                self.kept_at[ep] = start;
            } else {
                self.free(ep, start + n as u64);
            }
            // Kept frames are consumed and not heard yet either.
            let kept = if x.keep[ep] { n as i64 } else { 0 };
            h.in_flight.store(x.in_flight[ep] + kept, Relaxed);
            h.consumed.fetch_add(n as u64, Relaxed);
            *slot = n;
        }
        got
    }

    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
        let frames = self.kept[ep].min(dst.len() / CHANNELS);
        if frames == 0 {
            return 0;
        }
        let v = self.maps[ep].view();
        let at = self.kept_at[ep];
        for (i, out) in dst.as_chunks_mut::<2>().0[..frames].iter_mut().enumerate() {
            let [l, r] = v.frame(at + i as u64);
            *out = [
                if l.is_finite() { l } else { 0.0 },
                if r.is_finite() { r } else { 0.0 },
            ];
        }
        self.kept[ep] -= frames;
        self.kept_at[ep] += frames as u64;
        self.free(ep, self.kept_at[ep]);
        frames
    }
}

/// The Windows sections, events and the owner check.
#[cfg(windows)]
pub(crate) mod win {
    use super::{Mapping, SharedEndpoints};
    use crate::endpoint::RateSource;
    use audivane_win_player_out_contract::security::{self, User};
    use audivane_win_player_out_contract::{
        GENERATION_MASK, GENERATION_SHIFT, INDEX_BYTES, INDEX_NAME, Index, KNOWN, SECTION_BYTES,
        View, rate_mask, section_name, space_event_name,
    };
    use std::io;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering::*};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree, STILL_ACTIVE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcessId, GetExitCodeProcess, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, SetEvent,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Full access for this user and SYSTEM only, owned by this user.
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn for_user(user: &User) -> io::Result<Self> {
            // SAFETY: plain Win32 calls; the strings are freed below.
            unsafe {
                let mut sid = null_mut();
                if ConvertSidToStringSidW(user.sid(), &mut sid) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let len = (0..).take_while(|&i| *sid.add(i) != 0).count();
                let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, len));
                LocalFree(sid.cast());
                let sddl = wide(&format!("O:{sid_text}D:P(A;;GA;;;{sid_text})(A;;GA;;;SY)"));
                let mut sd = null_mut();
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self(sd))
            }
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptor...W.
            unsafe { LocalFree(self.0) };
        }
    }

    /// A section and its view, maybe an event.
    struct Objects {
        mapping: HANDLE,
        base: MEMORY_MAPPED_VIEW_ADDRESS,
        event: HANDLE,
    }

    impl Drop for Objects {
        fn drop(&mut self) {
            // SAFETY: owned handles and view (null ones are skipped).
            unsafe {
                if !self.base.Value.is_null() {
                    UnmapViewOfFile(self.base);
                }
                for h in [self.event, self.mapping] {
                    if !h.is_null() {
                        CloseHandle(h);
                    }
                }
            }
        }
    }

    // SAFETY: the handles are process-wide and the view is only accessed
    // through atomics.
    unsafe impl Send for Objects {}
    unsafe impl Sync for Objects {}

    /// A named object that already existed: accept it only when it is
    /// ours (a player kept an earlier engine run's index open).
    ///
    /// # Safety
    ///
    /// `handle` is a live handle with `READ_CONTROL`.
    unsafe fn check_existing(handle: HANDLE, what: &str, user: &User) -> io::Result<()> {
        // SAFETY: as the caller guarantees.
        unsafe { security::check(handle, user) }.map_err(|why| {
            log::error!("player output: refusing the existing {what}: {why}");
            io::Error::other(format!("the existing {what} is not this account's: {why}"))
        })
    }

    /// Create a named section of `bytes` (and an event when `event` is
    /// given). `fresh`: an object that already exists is an error
    /// ([`io::ErrorKind::AlreadyExists`]); otherwise it must be ours.
    fn create(
        name: &str,
        bytes: usize,
        event: Option<&str>,
        fresh: bool,
        user: &User,
        sd: &Descriptor,
    ) -> io::Result<Objects> {
        let sa = sd.attributes();
        let mut o = Objects {
            mapping: null_mut(),
            base: MEMORY_MAPPED_VIEW_ADDRESS { Value: null_mut() },
            event: null_mut(),
        };
        let existed = |what: &str, handle: HANDLE| -> io::Result<()> {
            // SAFETY: plain call right after the create.
            if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
                return Ok(());
            }
            if fresh {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{what} already exists"),
                ));
            }
            // SAFETY: a live handle, created with full access.
            unsafe { check_existing(handle, what, user) }
        };
        // SAFETY: named objects with this user's descriptor; `o` owns every
        // handle and the view (dropped on the error paths).
        unsafe {
            let wname = wide(name);
            o.mapping = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &sa,
                PAGE_READWRITE,
                0,
                bytes as u32,
                wname.as_ptr(),
            );
            if o.mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            existed(name, o.mapping)?;
            o.base = MapViewOfFile(o.mapping, FILE_MAP_ALL_ACCESS, 0, 0, bytes);
            if o.base.Value.is_null() {
                return Err(io::Error::last_os_error());
            }
            if let Some(event) = event {
                let wevent = wide(event);
                o.event = CreateEventW(&sa, 0, 0, wevent.as_ptr());
                if o.event.is_null() {
                    return Err(io::Error::last_os_error());
                }
                existed(event, o.event)?;
            }
        }
        Ok(o)
    }

    /// One endpoint's section and event for this engine run. The audio
    /// thread and the worker share them.
    pub(crate) struct WinMapping(Arc<Objects>);

    // SAFETY: as `Objects`.
    unsafe impl Send for WinMapping {}

    impl Mapping for WinMapping {
        fn view(&self) -> View<'_> {
            // SAFETY: the view maps SECTION_BYTES, page aligned, until the
            // last share drops.
            unsafe { View::from_raw(self.0.base.Value.cast()) }
        }

        fn signal(&self) {
            // SAFETY: a live event handle; never blocks.
            unsafe { SetEvent(self.0.event) };
        }

        fn share(&self) -> Option<Self> {
            Some(Self(Arc::clone(&self.0)))
        }
    }

    /// The index section, mapped while the engine runs.
    pub(crate) struct IndexMap(Objects);

    // SAFETY: as `Objects`.
    unsafe impl Send for IndexMap {}

    /// A token for this engine run: the process ID and the time.
    fn token(attempt: u64) -> u64 {
        let mut qpc = 0i64;
        // SAFETY: an out-pointer to a local.
        unsafe {
            QueryPerformanceCounter(&mut qpc);
            (u64::from(GetCurrentProcessId()) << 32) ^ (qpc as u64 & 0xffff_ffff) ^ attempt
        }
    }

    /// Both endpoints' sections for a new engine run, ready for the audio
    /// thread, and the index naming them.
    pub fn endpoints() -> io::Result<SharedEndpoints<WinMapping>> {
        let user = User::current()?;
        let sd = Descriptor::for_user(&user)?;
        let index = IndexMap(create(INDEX_NAME, INDEX_BYTES, None, false, &user, &sd)?);
        let mut attempt = 0;
        let (token, maps) = loop {
            let token = token(attempt);
            let ring = |ep| -> io::Result<WinMapping> {
                let o = create(
                    &section_name(token, ep),
                    SECTION_BYTES,
                    Some(&space_event_name(token, ep)),
                    true,
                    &user,
                    &sd,
                )?;
                Ok(WinMapping(Arc::new(o)))
            };
            match (ring(0), ring(1)) {
                (Ok(a), Ok(b)) => break (token, [a, b]),
                (Err(e), _) | (_, Err(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
                    attempt += 1;
                    if attempt == 8 {
                        return Err(e);
                    }
                }
                (Err(e), _) | (_, Err(e)) => return Err(e),
            }
        };
        let mut eps = SharedEndpoints::with_maps(maps);
        // SAFETY: the index view maps INDEX_BYTES, page aligned, while
        // `index` lives (it moves into `eps`).
        let published = unsafe { Index::from_raw(index.0.base.Value.cast()) };
        // SAFETY: no arguments.
        published.publish(unsafe { GetCurrentProcessId() }, token);
        eps.index = Some(index);
        log::info!("player output endpoints ready (Audivane DSP, Audivane Direct)");
        Ok(eps)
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

    /// The published rate word for an endpoint: the probe generation, and
    /// [`KNOWN`] and the list (neither while unknown).
    pub(crate) fn mask_word(generation: u32, list: Option<&[u32]>) -> u32 {
        let generation = (generation & GENERATION_MASK) << GENERATION_SHIFT;
        generation | list.map_or(0, |l| KNOWN | rate_mask(l.iter().copied()))
    }

    /// Clears gone players and publishes the rates, on the engine's own
    /// handles (shared with the audio thread).
    pub(crate) struct Worker {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Worker {
        pub(crate) fn start<M: Mapping>(maps: &[M; 2], rates: Option<RateSource>) -> Option<Self> {
            let maps = [maps[0].share()?, maps[1].share()?];
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let thread = std::thread::Builder::new()
                .name("audivane-player-out".into())
                .spawn(move || {
                    while !flag.load(Acquire) {
                        let published = rates.as_ref().map(|r| r()).unwrap_or_default();
                        for (ep, m) in maps.iter().enumerate() {
                            let v = m.view();
                            if let Some(pid) = v.clear_gone_owner(alive) {
                                log::info!(
                                    "player output {ep}: the player (process {pid}) is gone"
                                );
                            }
                            let word = mask_word(
                                published.generation,
                                published.lists.as_ref().map(|l| l[ep].as_slice()),
                            );
                            if v.header.rate_mask.swap(word, AcqRel) != word {
                                m.signal();
                                match v.rates() {
                                    Some(r) => log::info!("player output {ep}: rates {r:?}"),
                                    None => log::info!("player output {ep}: rates unknown"),
                                }
                            }
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                })
                .ok()?;
            Some(Self {
                stop,
                thread: Some(thread),
            })
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.stop.store(true, Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

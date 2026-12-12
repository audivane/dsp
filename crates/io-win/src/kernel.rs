//! The virtual driver's v4 control device. The worker owns the file and
//! publishes metadata. Render leases the file for EXCHANGE and lends the
//! request slot to the worker during a planned DAC open.

use crate::driver::SinkVolumePort;
use crate::driver_state::{DriverFacts, classify};
use crate::endpoint::{EndpointBackend, EpFormat, EpState, Exchange, IDLE_RATE};
use crate::system::DacParams;
use audivane_io_core::varispeed::sched::pull_bound;
use audivane_protocol::ipc::WindowsDriverState;
use audivane_win_driver_contract::*;
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::UnsafeCell;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BAD_COMMAND, ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED,
    ERROR_DEVICE_REMOVED, ERROR_INVALID_HANDLE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

const HEADER_BYTES: usize = size_of::<ExchangeOut>();
const INVALID_EXCHANGE_REPLY: i32 = -1;
// One deadline from hand-back, including fallback open attempts.
const REOPEN_HOLD: Duration = Duration::from_secs(10);
const WORKER_TICK: Duration = Duration::from_millis(5);
const HANDOFF_WAIT: Duration = Duration::from_millis(20);
const MAX_EXCHANGE_WAIT: Duration = Duration::from_millis(2);
const MAX_FRAME_BYTES: usize = 8;
const OUTPUT_BYTES: usize = HEADER_BYTES + 32 + crate::vs::CARRY_FRAMES * MAX_FRAME_BYTES * 2;

struct Handle(HANDLE);

impl Handle {
    fn event(manual: bool) -> io::Result<Self> {
        let handle = unsafe { CreateEventW(null(), manual.into(), 0, null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn open() -> io::Result<Self> {
        let path: Vec<u16> = CONTROL_USER_PATH.encode_utf16().chain([0]).collect();
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn valid_header<T>(size: usize, version: u32) -> bool {
    size == size_of::<T>() && version == CONTRACT_VERSION
}

// Each call here owns its event, request and buffers until completion.
fn control<I, O>(file: HANDLE, code: u32, input: &I, output: &mut O) -> io::Result<u32> {
    let event = Handle::event(true)?;
    let mut operation = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    let mut used = 0;
    let ok = unsafe {
        DeviceIoControl(
            file,
            code,
            (input as *const I).cast(),
            size_of::<I>() as u32,
            (output as *mut O).cast(),
            size_of::<O>() as u32,
            &mut used,
            &mut operation,
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(err);
        }
        if unsafe { GetOverlappedResult(file, &operation, &mut used, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(used)
}

#[derive(Clone, Copy, Default)]
struct Snapshot {
    epoch: u32,
    state: State,
    paced_period_ns: u64,
}

#[derive(Default)]
struct Shared {
    file: AtomicUsize,
    epoch: AtomicU32,
    leased: AtomicBool,
    stop: AtomicBool,
    refresh: AtomicBool,
    reopen_error: AtomicI32,
    period_ns: AtomicU64,
    // Reopen ID while render lends the slot, zero when it revokes the loan.
    heartbeat: AtomicU64,
}

impl Shared {
    fn request_reopen(&self, code: i32) {
        self.reopen_error.store(code, Release);
    }

    fn take_reopen_error(&self) -> io::Result<()> {
        match self.reopen_error.swap(0, AcqRel) {
            0 => Ok(()),
            INVALID_EXCHANGE_REPLY => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid virtual endpoint EXCHANGE reply",
            )),
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }

    fn connection_error(&self, error: &io::Error) {
        if let Some(code) = error.raw_os_error()
            && (code == ERROR_INVALID_HANDLE as i32
                || code == ERROR_DEVICE_NOT_CONNECTED as i32
                || code == ERROR_DEV_NOT_EXIST as i32
                || code == ERROR_DEVICE_REMOVED as i32
                || code == ERROR_BAD_COMMAND as i32)
        {
            self.request_reopen(code);
        }
        self.refresh.store(true, Release);
    }
}

#[derive(Clone)]
struct ReopenHold {
    id: u64,
    epoch: u32,
    generations: [u32; MAX_ENDPOINTS],
    deadline: Instant,
    inhibit: Arc<AtomicUsize>,
}

impl ReopenHold {
    fn input(&self) -> ExchangeIn {
        ExchangeIn {
            size: size_of::<ExchangeIn>() as u32,
            version: CONTRACT_VERSION,
            qpc: 0,
            endpoints: self.generations.map(|generation| ExchangeEndpointIn {
                generation,
                in_flight_frames: i64::MAX,
                ..Default::default()
            }),
        }
    }

    fn active(&self, shared: &Shared, file: usize, now: Instant) -> bool {
        now < self.deadline
            && self.inhibit.load(Acquire) == 0
            && shared.heartbeat.load(Acquire) == self.id
            && shared.file.load(SeqCst) == file
            && shared.epoch.load(SeqCst) == self.epoch
            && !shared.stop.load(Acquire)
    }
}

struct Pending {
    file: usize,
    request: Box<Request>,
    in_flight: bool,
    hold: Option<ReopenHold>,
}

impl Pending {
    fn cancel(&mut self) {
        unsafe { CancelIoEx(self.file as HANDLE, self.request.operation.get()) };
    }

    /// Return a retired slot, or keep it while a heartbeat is active or
    /// cancellation is still pending. Only the worker polls this request.
    fn poll(&mut self, shared: &Shared) -> Option<[bool; MAX_ENDPOINTS]> {
        if self.in_flight {
            match self.request.complete(self.file as HANDLE) {
                Ok(None) => return None,
                Ok(Some(used)) if self.hold.is_none() => {
                    return Some(self.request.lost_frames(used));
                }
                Ok(Some(used)) => {
                    let lost = self.heartbeat_loss(shared, used);
                    if lost.into_iter().any(|ep| ep) {
                        return Some(lost);
                    }
                }
                Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {}
                Err(error) => {
                    shared.connection_error(&error);
                    return Some([true; MAX_ENDPOINTS]);
                }
            }
            self.in_flight = false;
        }

        let now = Instant::now();
        let Some(hold) = self
            .hold
            .as_ref()
            .filter(|hold| hold.active(shared, self.file, now))
        else {
            return Some([false; MAX_ENDPOINTS]);
        };
        let deadline = hold.deadline.min(now + MAX_EXCHANGE_WAIT);
        match self
            .request
            .exchange(self.file as HANDLE, HEADER_BYTES, deadline)
        {
            Ok(Some(used)) => {
                let lost = self.heartbeat_loss(shared, used);
                lost.into_iter().any(|ep| ep).then_some(lost)
            }
            Ok(None) => {
                self.in_flight = true;
                self.cancel();
                None
            }
            Err(error) => {
                shared.connection_error(&error);
                Some([true; MAX_ENDPOINTS])
            }
        }
    }

    fn heartbeat_loss(&self, shared: &Shared, used: u32) -> [bool; MAX_ENDPOINTS] {
        let Some(reply) = self.request.reply(used) else {
            shared.request_reopen(INVALID_EXCHANGE_REPLY);
            return [true; MAX_ENDPOINTS];
        };
        if used as usize != HEADER_BYTES || reply.endpoints.iter().any(|ep| ep.frames != 0) {
            shared.request_reopen(INVALID_EXCHANGE_REPLY);
            return [true; MAX_ENDPOINTS];
        }
        std::array::from_fn(|ep| {
            let result = reply.endpoints[ep];
            result.generation != self.request.input.endpoints[ep].generation
                || result.flags & (EP_STALE | EP_WATCHDOG) != 0
        })
    }
}

struct Retired {
    request: Box<Request>,
    dropped: [bool; MAX_ENDPOINTS],
}

struct Retirement {
    pending: Consumer<Pending>,
    returned: Producer<Retired>,
    current: Option<Pending>,
}

impl Retirement {
    /// True while the worker has the reopen loan. Keep metadata and
    /// volume work out of this interval so it cannot delay heartbeats.
    fn poll(&mut self, shared: &Shared) -> bool {
        if self.current.is_none() {
            let Ok(mut pending) = self.pending.pop() else {
                return false;
            };
            // The lease keeps the file alive until a terminal completion.
            if pending.in_flight {
                pending.cancel();
            }
            self.current = Some(pending);
        }
        let pending = self.current.as_mut().expect("pending request");
        let Some(dropped) = pending.poll(shared) else {
            return pending.hold.is_some();
        };
        let pending = self.current.take().expect("pending request");
        shared.leased.store(false, SeqCst);
        shared.refresh.store(true, Release);
        // Its next owner must take this return before sending the slot back.
        let _ = self.returned.push(Retired {
            request: pending.request,
            dropped,
        });
        false
    }

    fn retire_file(&mut self, shared: &Shared) {
        shared.file.store(0, SeqCst);
        while shared.leased.load(SeqCst) {
            self.poll(shared);
            if shared.leased.load(SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// A string value of setup's machine record
/// (`HKLM\SOFTWARE\Audivane\DriverSetup`), if present.
fn driver_setup_value(name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};

    let key: Vec<u16> = r"SOFTWARE\Audivane\DriverSetup"
        .encode_utf16()
        .chain([0])
        .collect();
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut data = [0u16; 192];
    let mut bytes = size_of_val(&data) as u32;
    // SAFETY: the names are NUL-terminated and the buffer holds `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let len = (bytes as usize / 2).min(data.len());
    let text = &data[..len];
    let end = text.iter().position(|&c| c == 0).unwrap_or(len);
    Some(String::from_utf16_lossy(&text[..end]))
}

fn driver_setup_pending() -> bool {
    driver_setup_value("State").as_deref() == Some("pending")
}

/// Windows Test Mode (`CODEINTEGRITY_OPTION_TESTSIGN`), if it can be read.
fn test_mode() -> Option<bool> {
    #[repr(C)]
    struct CodeIntegrity {
        length: u32,
        options: u32,
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            info: *mut CodeIntegrity,
            len: u32,
            out: *mut u32,
        ) -> i32;
    }
    const SYSTEM_CODE_INTEGRITY_INFORMATION: u32 = 103;
    const TESTSIGN: u32 = 0x2;
    let mut info = CodeIntegrity {
        length: size_of::<CodeIntegrity>() as u32,
        options: 0,
    };
    // SAFETY: `info` is a valid, sized SYSTEM_CODEINTEGRITY_INFORMATION.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_CODE_INTEGRITY_INFORMATION,
            &mut info,
            info.length,
            null_mut(),
        )
    };
    (status == 0).then_some(info.options & TESTSIGN != 0)
}

/// The driver state for the status, after one connection attempt. Reads
/// the registry and the code integrity policy: endpoint worker only.
fn driver_state(attached: bool, error: Option<&io::Error>) -> WindowsDriverState {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    let device_absent = error.is_some_and(|e| {
        matches!(
            e.raw_os_error(),
            Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
        )
    });
    let recorded = device_absent && driver_setup_value("Owner").is_some();
    let test_signed = recorded && driver_setup_value("SigningMode").as_deref() != Some("release");
    classify(DriverFacts {
        attached,
        device_absent,
        pending: driver_setup_pending(),
        recorded,
        test_signed,
        test_mode: if test_signed { test_mode() } else { None },
    })
}

/// Setup installed no driver (the limited version): the control device
/// is absent and setup recorded no driver install.
pub(crate) fn driver_not_installed() -> bool {
    match Handle::open() {
        Ok(_) => false,
        Err(error) => driver_state(false, Some(&error)) == WindowsDriverState::NotInstalled,
    }
}

fn target_us(rate: u32, period_ns: u64, ep: usize) -> u32 {
    let frames = (u64::from(rate) * period_ns).div_ceil(1_000_000_000) as u32;
    let frames = if ep == 0 {
        let cap = crate::vs::timing(rate, frames).speed_cap().max_speed;
        // Allow the per-call rounding overhead in VsFeed, with room
        // for a split at a playback boundary.
        pull_bound(cap, frames).saturating_add(24)
    } else {
        frames as usize
    };
    ((frames as u64 * 1_000_000).div_ceil(u64::from(rate)) + 5_000)
        .clamp(u64::from(DEFAULT_TARGET_US), u64::from(MAX_TARGET_US)) as u32
}

fn run_connection(
    shared: &Shared,
    snapshots: &mut Producer<Snapshot>,
    epoch: u32,
    volume: &SinkVolumePort,
    retirement: &mut Retirement,
) -> io::Result<()> {
    let file = Handle::open()?;
    let state_event = Handle::event(false)?;
    let ready = Handle::event(false)?;
    let request = AttachIn {
        size: size_of::<AttachIn>() as u32,
        version: CONTRACT_VERSION,
        state_event: state_event.0 as u64,
        ready_event: ready.0 as u64,
    };
    let mut reply = AttachOut::default();
    let n = control(file.0, IOCTL_ATTACH, &request, &mut reply)?;
    if n as usize != size_of::<AttachOut>()
        || !valid_header::<AttachOut>(reply.size as usize, reply.version)
        || reply.endpoint_count != 2
    {
        return Err(io::ErrorKind::InvalidData.into());
    }

    // Retire the published file before closing it, including on IOCTL errors.
    let result = monitor(
        file.0,
        [&state_event, &ready],
        shared,
        snapshots,
        epoch,
        volume,
        retirement,
    );
    volume.endpoint_connection(
        false,
        result.as_ref().err().map(ToString::to_string),
        driver_state(false, None),
    );
    retirement.retire_file(shared);
    // A request can fail during retirement. Its cause belongs to this file.
    result.and(shared.take_reopen_error())
}

fn monitor(
    file: HANDLE,
    events: [&Handle; 2],
    shared: &Shared,
    snapshots: &mut Producer<Snapshot>,
    epoch: u32,
    volume: &SinkVolumePort,
    retirement: &mut Retirement,
) -> io::Result<()> {
    let [changed, ready] = events;
    let header = Header {
        size: size_of::<Header>() as u32,
        version: CONTRACT_VERSION,
    };
    let mut state = State::default();
    let mut clocks = [(u32::MAX, u32::MAX); MAX_ENDPOINTS];
    let mut clock_period_ns = u64::MAX;
    let mut first = true;
    let mut publish = false;
    let mut endpoint_volume = crate::endpoint_volume::EndpointVolume::new(volume.clone());
    let mut last_state = Instant::now();
    while !shared.stop.load(Acquire) {
        let holding = retirement.poll(shared);
        shared.take_reopen_error()?;
        if holding {
            thread::sleep(WORKER_TICK);
            continue;
        }
        let period_ns = shared.period_ns.load(Acquire);
        let signalled = unsafe {
            WaitForSingleObject(changed.0, 0) == WAIT_OBJECT_0
                || WaitForSingleObject(ready.0, 0) == WAIT_OBJECT_0
        };
        if first
            || signalled
            || shared.refresh.swap(false, AcqRel)
            || last_state.elapsed() >= Duration::from_millis(200)
        {
            let n = control(file, IOCTL_GET_STATE, &header, &mut state)?;
            if n as usize != size_of::<State>()
                || !valid_header::<State>(state.size as usize, state.version)
                || state.endpoint_count != 2
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if state.flags & STATE_ATTACHED == 0 {
                return Err(io::ErrorKind::NotConnected.into());
            }
            last_state = Instant::now();
            publish = true;
        }
        let mode = if period_ns == 0 {
            CLOCK_FREE_RUN
        } else {
            CLOCK_DAEMON_PACED
        };
        let next = std::array::from_fn(|ep| {
            let rate = state.endpoints[ep].format.sample_rate.max(8_000);
            (mode, target_us(rate, period_ns, ep))
        });
        if next != clocks || clock_period_ns != period_ns {
            let request = SetClockIn {
                size: size_of::<SetClockIn>() as u32,
                version: CONTRACT_VERSION,
                period_us: period_ns.div_ceil(1_000).min(u64::from(MAX_PERIOD_US)) as u32,
                reserved: 0,
                endpoints: next.map(|(mode, target_us)| Clock { mode, target_us }),
            };
            control(file, IOCTL_SET_CLOCK, &request, &mut ())?;
            clocks = next;
            clock_period_ns = period_ns;
            publish = true;
        }
        if first {
            shared.epoch.store(epoch, SeqCst);
            shared.file.store(file as usize, SeqCst);
            volume.endpoint_connection(true, None, driver_state(true, None));
            first = false;
        }
        if publish {
            publish = snapshots
                .push(Snapshot {
                    epoch,
                    state,
                    paced_period_ns: period_ns,
                })
                .is_err();
        }
        endpoint_volume.poll();
        if unsafe { WaitForSingleObject(changed.0, WORKER_TICK.as_millis() as u32) }
            == WAIT_OBJECT_0
        {
            shared.refresh.store(true, Release);
        }
    }
    Ok(())
}

struct Request {
    operation: UnsafeCell<OVERLAPPED>,
    event: Handle,
    input: ExchangeIn,
    output: Box<[u8]>,
}

// The request moves between render and the endpoint worker. Its event can
// be signalled by the I/O manager, which accesses the stable boxed storage.
unsafe impl Send for Request {}

impl Request {
    fn new() -> io::Result<Self> {
        let event = Handle::event(true)?;
        Ok(Self {
            operation: UnsafeCell::new(OVERLAPPED::default()),
            event,
            input: ExchangeIn::default(),
            output: vec![0; OUTPUT_BYTES].into_boxed_slice(),
        })
    }

    fn submit(&mut self, file: HANDLE, out_bytes: usize) -> io::Result<Option<u32>> {
        unsafe { ResetEvent(self.event.0) };
        *self.operation.get_mut() = OVERLAPPED {
            hEvent: self.event.0,
            ..Default::default()
        };
        let mut used = 0;
        let ok = unsafe {
            DeviceIoControl(
                file,
                IOCTL_EXCHANGE,
                (&self.input as *const ExchangeIn).cast(),
                size_of::<ExchangeIn>() as u32,
                self.output.as_mut_ptr().cast(),
                out_bytes as u32,
                &mut used,
                self.operation.get(),
            )
        };
        if ok != 0 {
            return Ok(Some(used));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    fn exchange(
        &mut self,
        file: HANDLE,
        size: usize,
        deadline: Instant,
    ) -> io::Result<Option<u32>> {
        let result = self.submit(file, size)?;
        if result.is_some() {
            return Ok(result);
        }
        let budget_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if budget_ms != 0 {
            unsafe { WaitForSingleObject(self.event.0, budget_ms) };
        }
        self.complete(file)
    }

    fn reply(&self, used: u32) -> Option<ExchangeOut> {
        if (used as usize) < HEADER_BYTES || used as usize > self.output.len() {
            return None;
        }
        // Only the integer header is inspected, after terminal completion.
        let reply = unsafe { self.output.as_ptr().cast::<ExchangeOut>().read_unaligned() };
        valid_header::<ExchangeOut>(reply.size as usize, reply.version).then_some(reply)
    }

    fn lost_frames(&self, used: u32) -> [bool; MAX_ENDPOINTS] {
        let Some(reply) = self.reply(used) else {
            return [true; MAX_ENDPOINTS];
        };
        std::array::from_fn(|ep| {
            let result = reply.endpoints[ep];
            result.flags & EP_WATCHDOG != 0
                || (self.input.endpoints[ep].flags & EXCHANGE_KEEP != 0 && result.frames != 0)
        })
    }

    fn complete(&mut self, file: HANDLE) -> io::Result<Option<u32>> {
        let mut used = 0;
        if unsafe { GetOverlappedResult(file, self.operation.get(), &mut used, 0) } != 0 {
            return Ok(Some(used));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32) {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

pub struct KernelEndpoints {
    shared: Arc<Shared>,
    retirement: Option<Retirement>,
    pending: Producer<Pending>,
    returned: Consumer<Retired>,
    snapshots: Consumer<Snapshot>,
    producer: Option<Producer<Snapshot>>,
    snapshot: Snapshot,
    request: Option<Box<Request>>,
    reopen_hold: Option<ReopenHold>,
    // Give startup first use of the slot when the loan comes back.
    startup_wait_until: Option<Instant>,
    flags: [u32; MAX_ENDPOINTS],
    stream_seq: [u64; MAX_ENDPOINTS],
    transport_epoch: [u64; MAX_ENDPOINTS],
    readable: [u32; MAX_ENDPOINTS],
    target: [u32; MAX_ENDPOINTS],
    kept: [std::ops::Range<usize>; MAX_ENDPOINTS],
    deferred: bool,
    qpc_frequency: u64,
    period_ns: u64,
}

impl KernelEndpoints {
    pub fn new() -> io::Result<Self> {
        let (producer, snapshots) = RingBuffer::new(4);
        let (pending, pending_rx) = RingBuffer::new(1);
        let (returned_tx, returned) = RingBuffer::new(1);
        let mut frequency = 0;
        unsafe { QueryPerformanceFrequency(&mut frequency) };
        Ok(Self {
            shared: Arc::new(Shared::default()),
            retirement: Some(Retirement {
                pending: pending_rx,
                returned: returned_tx,
                current: None,
            }),
            pending,
            returned,
            snapshots,
            producer: Some(producer),
            snapshot: Snapshot::default(),
            request: Some(Box::new(Request::new()?)),
            reopen_hold: None,
            startup_wait_until: None,
            flags: [0; MAX_ENDPOINTS],
            stream_seq: [0; MAX_ENDPOINTS],
            transport_epoch: [0; MAX_ENDPOINTS],
            readable: [0; MAX_ENDPOINTS],
            target: [0; MAX_ENDPOINTS],
            kept: Default::default(),
            deferred: false,
            qpc_frequency: frequency.max(1) as u64,
            period_ns: 0,
        })
    }

    fn retire_pending(&mut self) -> bool {
        if let Ok(retired) = self.returned.pop() {
            self.request = Some(retired.request);
            for (ep, dropped) in retired.dropped.into_iter().enumerate() {
                if dropped {
                    self.transport_lost(ep);
                }
            }
        }
        self.request.is_some()
    }

    fn startup_wait_active(&self) -> bool {
        self.startup_wait_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn refresh(&mut self) {
        self.retire_pending();
        while let Ok(snapshot) = self.snapshots.pop() {
            for ep in 0..MAX_ENDPOINTS {
                let state = &snapshot.state.endpoints[ep];
                // The first snapshot establishes the baseline. A missing file
                // already marked a loss if this is an attach after detach.
                if self.snapshot.epoch != 0 && snapshot.epoch != self.snapshot.epoch {
                    self.transport_lost(ep);
                } else if state.generation != self.snapshot.state.endpoints[ep].generation {
                    self.discontinuity(ep);
                }
                self.flags[ep] = state.flags;
                self.readable[ep] = state.fifo_frames;
                self.target[ep] = state.target_frames;
            }
            self.snapshot = snapshot;
        }
        if self.shared.file.load(Acquire) == 0 {
            if self.snapshot.epoch != 0 {
                for ep in 0..MAX_ENDPOINTS {
                    self.transport_lost(ep);
                }
                self.snapshot = Snapshot::default();
            }
            self.flags = [0; MAX_ENDPOINTS];
            self.readable = [0; MAX_ENDPOINTS];
        }
    }

    fn generations(&self) -> [u32; MAX_ENDPOINTS] {
        self.snapshot.state.endpoints.map(|ep| ep.generation)
    }

    fn discontinuity(&mut self, ep: usize) {
        self.reopen_hold = None;
        self.stream_seq[ep] = self.stream_seq[ep].wrapping_add(1);
    }

    fn transport_lost(&mut self, ep: usize) {
        self.discontinuity(ep);
        self.transport_epoch[ep] = self.transport_epoch[ep].wrapping_add(1);
    }

    fn exchange_done(&mut self, used: u32) -> [usize; MAX_ENDPOINTS] {
        let request = self.request.as_ref().expect("completed request");
        let Some(reply) = request.reply(used) else {
            self.shared.request_reopen(INVALID_EXCHANGE_REPLY);
            return [0; MAX_ENDPOINTS];
        };
        if reply.sequence != self.snapshot.state.sequence {
            self.shared.refresh.store(true, Release);
        }
        let sent = request.input.endpoints;
        std::array::from_fn(|ep| {
            let result = reply.endpoints[ep];
            let sent = sent[ep];
            self.flags[ep] = result.flags;
            self.readable[ep] = result.fifo_frames;
            self.target[ep] = result.target_frames;
            if result.generation != self.snapshot.state.endpoints[ep].generation
                || result.flags & EP_STALE != 0
            {
                self.shared.refresh.store(true, Release);
                self.readable[ep] = 0;
                return 0;
            }
            if result.flags & EP_WATCHDOG != 0 {
                self.transport_lost(ep);
                return 0;
            }
            if result.frames > sent.max_frames {
                self.shared.request_reopen(INVALID_EXCHANGE_REPLY);
                return 0;
            }
            if result.frames != 0 && sent.flags & EXCHANGE_KEEP != 0 {
                let offset = result.data_offset as usize;
                let block = result.block_align as usize;
                let end = offset + block * result.frames as usize;
                if block != self.snapshot.state.endpoints[ep].format.block_align as usize
                    || block == 0
                    || offset < HEADER_BYTES
                    || !offset.is_multiple_of(16)
                    || end > used as usize
                {
                    self.shared.request_reopen(INVALID_EXCHANGE_REPLY);
                    return 0;
                }
                self.kept[ep] = offset..end;
            }
            result.frames as usize
        })
    }
}

impl Drop for KernelEndpoints {
    fn drop(&mut self) {
        self.shared.stop.store(true, Release);
    }
}

impl EndpointBackend for KernelEndpoints {
    fn state(&self) -> [EpState; MAX_ENDPOINTS] {
        std::array::from_fn(|ep| {
            let source = &self.snapshot.state.endpoints[ep];
            let format = source.format;
            let supported = frame_format(format).is_some();
            let running = supported
                && self.flags[ep] & EP_RUNNING != 0
                && !(self.flags[ep] & EP_DRAINING != 0 && self.readable[ep] == 0);
            let readable = if supported {
                self.readable[ep] as usize
            } else {
                0
            };
            EpState {
                format: EpFormat {
                    rate: if supported && (running || readable > 0) {
                        format.sample_rate
                    } else {
                        IDLE_RATE.load(Relaxed)
                    },
                    channels: 2,
                    seq: self.stream_seq[ep],
                },
                running,
                readable,
            }
        })
    }

    fn set_volume_port(&mut self, port: SinkVolumePort) {
        let Some(mut producer) = self.producer.take() else {
            return;
        };
        port.endpoint_connection(false, None, driver_state(false, None));
        let shared = Arc::clone(&self.shared);
        let mut retirement = self.retirement.take().expect("worker starts once");
        let startup_status = port.clone();
        if let Err(err) = thread::Builder::new()
            .name("audivane-win-endpoints".into())
            .spawn(move || {
                let mut epoch = 0u32;
                let mut last_error = String::new();
                while !shared.stop.load(Acquire) {
                    epoch = epoch.wrapping_add(1);
                    if let Err(error) =
                        run_connection(&shared, &mut producer, epoch, &port, &mut retirement)
                    {
                        let driver = driver_state(false, Some(&error));
                        let message = match &driver {
                            WindowsDriverState::Pending => {
                                "Restart Windows to finish Audivane driver setup.".to_string()
                            }
                            WindowsDriverState::NotLoaded { reason } => reason.clone(),
                            _ => error.to_string(),
                        };
                        // A limited install has no driver: not an error.
                        let not_installed = driver == WindowsDriverState::NotInstalled;
                        port.endpoint_connection(
                            false,
                            (!not_installed).then(|| message.clone()),
                            driver,
                        );
                        if message != last_error {
                            if not_installed {
                                log::info!(
                                    "Audivane driver not installed: Windows endpoints are off"
                                );
                            } else {
                                log::warn!("Audivane virtual endpoints: {message}");
                            }
                            last_error = message;
                        }
                    }
                    if !shared.stop.load(Acquire) {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
        {
            startup_status.endpoint_connection(
                false,
                Some(err.to_string()),
                driver_state(false, None),
            );
            log::error!("cannot start virtual endpoint worker: {err}");
        }
    }

    fn clock(&mut self, period: Option<DacParams>) {
        if period.is_none() {
            self.reopen_hold = None;
            self.startup_wait_until = None;
        }
        self.period_ns = period.map_or(0, |p| {
            (u64::from(p.period_frames) * 1_000_000_000).div_ceil(u64::from(p.rate.max(1)))
        });
        self.shared.period_ns.store(self.period_ns, Release);
    }

    fn refresh_state(&mut self) {
        self.refresh();
    }

    fn prepare_reopen(&mut self, reopen: u64, inhibit: &Arc<AtomicUsize>) {
        let paced = inhibit.load(Acquire) == 0
            && self.period_ns != 0
            && self.snapshot.paced_period_ns == self.period_ns
            && self.flags.into_iter().any(|flags| flags & EP_PACED != 0)
            && self.flags.into_iter().all(|flags| flags & EP_STALE == 0);
        self.reopen_hold = paced.then(|| ReopenHold {
            id: reopen,
            epoch: self.snapshot.epoch,
            generations: self.generations(),
            deadline: Instant::now() + REOPEN_HOLD,
            inhibit: Arc::clone(inhibit),
        });
    }

    fn begin_open(&mut self, reopen: u64) {
        if self
            .reopen_hold
            .as_ref()
            .is_none_or(|hold| hold.id != reopen || hold.inhibit.load(Acquire) != 0)
        {
            return;
        }
        let until = Instant::now() + HANDOFF_WAIT;
        // Render has drained the DAC. A previous EXCHANGE can still be
        // retiring on the worker, so let it finish before passing the slot.
        while !self.retire_pending() && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        self.refresh();
        let Some(hold) = self.reopen_hold.as_ref() else {
            return;
        };
        if hold.deadline <= Instant::now()
            || hold.inhibit.load(Acquire) != 0
            || hold.epoch != self.snapshot.epoch
            || hold.generations != self.generations()
        {
            self.reopen_hold = None;
            return;
        }
        let Some(mut request) = self.request.take() else {
            self.reopen_hold = None;
            return;
        };
        self.shared.leased.store(true, SeqCst);
        let file = self.shared.file.load(SeqCst);
        if file == 0 || self.shared.epoch.load(SeqCst) != hold.epoch {
            self.shared.leased.store(false, SeqCst);
            self.request = Some(request);
            self.reopen_hold = None;
            return;
        }
        self.kept = Default::default();
        request.input = hold.input();
        self.shared.heartbeat.store(hold.id, Release);
        self.startup_wait_until = Some(hold.deadline);
        if self
            .pending
            .push(Pending {
                file,
                request,
                in_flight: false,
                hold: Some(hold.clone()),
            })
            .is_err()
        {
            unreachable!("one request and one worker slot");
        }
    }

    fn end_open(&mut self) {
        self.shared.heartbeat.store(0, Release);
        if let Some(until) = &mut self.startup_wait_until {
            *until = (*until).min(Instant::now() + HANDOFF_WAIT);
        }
    }

    fn maintain(&mut self, heartbeat: bool) {
        self.refresh();
        // A pending maintenance exchange could take the slot back before
        // startup gets to prime its first period.
        if heartbeat
            && !self.startup_wait_active()
            && self.period_ns != 0
            && self.snapshot.paced_period_ns == self.period_ns
        {
            let state = self.state();
            let _ = self.exchange(&Exchange {
                seq: state.map(|e| e.format.seq),
                in_flight: [i64::MAX; MAX_ENDPOINTS],
                ..Default::default()
            });
        }
    }

    fn reopen_slot_pending(&self) -> bool {
        self.request.is_none() && self.startup_wait_active()
    }

    fn ready(&self, ep: usize) -> bool {
        self.snapshot.paced_period_ns == self.period_ns
            && (self.flags[ep] & EP_DRAINING != 0
                || self.flags[ep] & EP_RUNNING == 0
                || (self.flags[ep] & (EP_PACED | EP_PRIMING) == EP_PACED
                    && self.readable[ep] >= self.target[ep]))
    }

    fn input_pending(&self, ep: usize) -> bool {
        self.deferred
            || self.request.is_none()
            || self.flags[ep] & (EP_PRIMING | EP_STALE | EP_WATCHDOG) != 0
            || self.snapshot.paced_period_ns != self.period_ns
            || self.shared.reopen_error.load(Acquire) != 0
    }

    fn transport_epoch(&self, ep: usize) -> u64 {
        self.transport_epoch[ep]
    }

    fn underfed(&self, ep: usize) -> bool {
        self.flags[ep] & EP_UNDERRUN != 0
    }

    fn direct_pcm32(&self) -> bool {
        let format = self.snapshot.state.endpoints[1].format;
        format.sample_type == SAMPLE_PCM && format.valid_bits == 32
    }

    fn ending(&self, ep: usize) -> bool {
        self.flags[ep] & EP_DRAINING != 0
    }

    fn exchange(&mut self, exchange: &Exchange) -> [usize; MAX_ENDPOINTS] {
        self.kept = Default::default();
        self.deferred = false;
        if !self.retire_pending() {
            return [0; MAX_ENDPOINTS];
        }
        if self.period_ns == 0 || self.snapshot.paced_period_ns != self.period_ns {
            return [0; MAX_ENDPOINTS];
        }
        self.shared.leased.store(true, SeqCst);
        let file = self.shared.file.load(SeqCst);
        if file == 0 || self.shared.epoch.load(SeqCst) != self.snapshot.epoch {
            self.shared.leased.store(false, SeqCst);
            self.deferred = true;
            return [0; MAX_ENDPOINTS];
        }

        let mut size = HEADER_BYTES;
        let request = self.request.as_mut().expect("available request");
        request.input = ExchangeIn {
            size: size_of::<ExchangeIn>() as u32,
            version: CONTRACT_VERSION,
            qpc: (u128::from(exchange.qpc_ns) * u128::from(self.qpc_frequency) / 1_000_000_000)
                as u64,
            endpoints: std::array::from_fn(|ep| {
                let valid = exchange.seq[ep] == self.stream_seq[ep];
                let want = if !valid {
                    0
                } else if exchange.keep[ep] {
                    exchange.want[ep].min(crate::vs::CARRY_FRAMES)
                } else {
                    exchange.want[ep].min(u32::MAX as usize)
                };
                if exchange.keep[ep] && want > 0 {
                    size = size.next_multiple_of(16) + want * MAX_FRAME_BYTES;
                }
                ExchangeEndpointIn {
                    generation: if valid {
                        self.snapshot.state.endpoints[ep].generation
                    } else {
                        0
                    },
                    flags: if exchange.keep[ep] { EXCHANGE_KEEP } else { 0 },
                    max_frames: want as u32,
                    reserved: 0,
                    in_flight_frames: exchange.in_flight[ep],
                }
            }),
        };
        let wait_ns = (self.period_ns / 4).min(2_000_000);
        let deadline = exchange
            .io_deadline
            .unwrap_or_else(|| Instant::now() + Duration::from_nanos(wait_ns));
        let dac_deadline = deadline + Duration::from_nanos(self.period_ns - wait_ns);
        if Instant::now() >= deadline {
            self.shared.leased.store(false, SeqCst);
            self.deferred = true;
            return [0; MAX_ENDPOINTS];
        }
        let result = request.exchange(file as HANDLE, size, deadline);
        match result {
            Ok(Some(used)) => {
                // Inline dispatch can run past the deadline as well. Drop
                // any audio consumed by that reply and skip DSP this wake.
                let frames = if Instant::now() >= dac_deadline {
                    for (ep, lost) in request.lost_frames(used).into_iter().enumerate() {
                        if lost {
                            self.transport_lost(ep);
                        }
                    }
                    self.deferred = true;
                    self.shared.refresh.store(true, Release);
                    [0; MAX_ENDPOINTS]
                } else {
                    self.exchange_done(used)
                };
                self.shared.leased.store(false, SeqCst);
                frames
            }
            Ok(None) => {
                let request = self.request.take().expect("pending request");
                if self
                    .pending
                    .push(Pending {
                        file,
                        request,
                        in_flight: true,
                        hold: None,
                    })
                    .is_err()
                {
                    unreachable!("one pending request and one retirement slot");
                }
                [0; MAX_ENDPOINTS]
            }
            Err(error) => {
                self.shared.connection_error(&error);
                self.shared.leased.store(false, SeqCst);
                self.deferred = true;
                [0; MAX_ENDPOINTS]
            }
        }
    }

    fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
        let format = self.snapshot.state.endpoints[ep].format;
        let Some((bytes, sample)) = frame_format(format) else {
            return 0;
        };
        let Some(request) = self.request.as_ref() else {
            return 0;
        };
        let kept = &mut self.kept[ep];
        let frames = (kept.len() / (2 * bytes)).min(dst.len() / 2);
        let end = kept.start + frames * 2 * bytes;
        for (source, output) in request.output[kept.start..end]
            .chunks_exact(2 * bytes)
            .zip(dst.as_chunks_mut::<2>().0)
        {
            output[0] = sample(&source[..bytes]);
            output[1] = sample(&source[bytes..]);
        }
        kept.start = end;
        frames
    }
}

type Decode = fn(&[u8]) -> f32;

fn frame_format(format: Format) -> Option<(usize, Decode)> {
    if format.channels != 2 || format.sample_rate == 0 {
        return None;
    }
    let (bytes, sample): (usize, Decode) =
        match (format.sample_type, format.container_bits, format.valid_bits) {
            (SAMPLE_PCM, 16, 16) => (2, |b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
            (SAMPLE_PCM, 24, 24) => (3, |b| {
                i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2147483648.0
            }),
            (SAMPLE_PCM, 32, 24) => (4, |b| {
                i32::from_le_bytes([0, b[1], b[2], b[3]]) as f32 / 2147483648.0
            }),
            (SAMPLE_PCM, 32, 32) => (4, |b| {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.0
            }),
            (SAMPLE_FLOAT, 32, 32) => (4, |b| {
                let sample = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                if sample.is_finite() { sample } else { 0.0 }
            }),
            _ => return None,
        };
    (usize::from(format.block_align) == 2 * bytes).then_some((bytes, sample))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_windows_request_retires_before_the_slot_is_reused() {
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS,
        };

        // The pipe's listen IOCTL stays pending without a client. This
        // exercises actual overlapped cancellation without relying on the
        // audio driver's EXCHANGE dispatch to report ERROR_IO_PENDING.
        let name: Vec<_> = format!(
            r"\\.\pipe\audivane-reopen-retirement-{}",
            std::process::id()
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                0,
                0,
                null(),
            )
        };
        assert_ne!(pipe, INVALID_HANDLE_VALUE);
        let pipe = Handle(pipe);
        let mut endpoints = KernelEndpoints::new().unwrap();
        let mut request = endpoints.request.take().unwrap();
        *request.operation.get_mut() = OVERLAPPED {
            hEvent: request.event.0,
            ..Default::default()
        };
        let ok = unsafe { ConnectNamedPipe(pipe.0, request.operation.get()) };
        assert_eq!(ok, 0);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(ERROR_IO_PENDING as i32)
        );
        endpoints.shared.leased.store(true, SeqCst);
        assert!(
            endpoints
                .pending
                .push(Pending {
                    file: pipe.0 as usize,
                    request,
                    in_flight: true,
                    hold: None,
                })
                .is_ok()
        );
        assert!(!endpoints.retire_pending());
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            endpoints
                .retirement
                .as_mut()
                .unwrap()
                .poll(&endpoints.shared);
            if endpoints.retire_pending() {
                break;
            }
            if Instant::now() >= until {
                // The OS may still access the request after a cancellation
                // timeout. Keep its storage alive until the test exits.
                std::mem::forget(endpoints);
                panic!("the pending operation did not retire");
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!endpoints.shared.leased.load(SeqCst));
        assert_eq!(endpoints.transport_epoch, [0; MAX_ENDPOINTS]);
    }

    #[test]
    fn startup_waits_for_the_slot_only_until_the_handoff_deadline() {
        let mut endpoints = KernelEndpoints::new().unwrap();
        let request = endpoints.request.take().unwrap();
        endpoints.startup_wait_until = Some(Instant::now() + REOPEN_HOLD);
        assert!(endpoints.reopen_slot_pending());
        endpoints.end_open();
        assert!(endpoints.startup_wait_until.unwrap() <= Instant::now() + HANDOFF_WAIT);
        endpoints.startup_wait_until = Some(Instant::now());
        assert!(!endpoints.reopen_slot_pending());
        assert!(endpoints.request.is_none());

        // Keep the startup window open while the worker returns the slot.
        endpoints.startup_wait_until = Some(Instant::now() + REOPEN_HOLD);
        endpoints.period_ns = 1_000_000;
        endpoints.snapshot.paced_period_ns = endpoints.period_ns;
        endpoints.shared.file.store(usize::MAX, SeqCst);
        assert!(
            endpoints
                .retirement
                .as_mut()
                .unwrap()
                .returned
                .push(Retired {
                    request,
                    dropped: [false; MAX_ENDPOINTS],
                })
                .is_ok()
        );
        endpoints.maintain(true);
        assert!(!endpoints.reopen_slot_pending());
        assert!(endpoints.request.is_some());
        // Maintenance left the slot ready for startup, without an EXCHANGE.
        assert!(!endpoints.deferred);
    }

    #[test]
    fn a_heartbeat_requires_the_original_reopen_and_connection_before_its_deadline() {
        let now = Instant::now();
        let hold = ReopenHold {
            id: 19,
            epoch: 2,
            generations: [23, 42],
            deadline: now + REOPEN_HOLD,
            inhibit: Arc::default(),
        };
        let shared = Shared::default();
        shared.file.store(1, SeqCst);
        shared.epoch.store(2, SeqCst);
        shared.heartbeat.store(19, Release);
        assert!(hold.active(&shared, 1, now));
        hold.inhibit.store(1, Release);
        assert!(!hold.active(&shared, 1, now));
        hold.inhibit.store(0, Release);
        assert!(!hold.active(&shared, 1, hold.deadline));
        shared.heartbeat.store(0, Release);
        assert!(!hold.active(&shared, 1, now));
        shared.heartbeat.store(20, Release);
        assert!(!hold.active(&shared, 1, now));
        shared.heartbeat.store(19, Release);
        shared.file.store(0, SeqCst);
        assert!(!hold.active(&shared, 1, now));
        shared.file.store(1, SeqCst);
        shared.epoch.store(3, SeqCst);
        assert!(!hold.active(&shared, 1, now));
    }

    #[test]
    fn a_heartbeat_holds_both_positions_and_rejects_a_stale_generation() {
        let hold = ReopenHold {
            id: 1,
            epoch: 1,
            generations: [23, 42],
            deadline: Instant::now() + REOPEN_HOLD,
            inhibit: Arc::default(),
        };
        let mut request = Box::new(Request::new().unwrap());
        request.input = hold.input();
        let [dsp, direct] = request.input.endpoints;
        assert_eq!([dsp.generation, direct.generation], [23, 42]);
        assert_eq!([dsp.max_frames, direct.max_frames], [0; MAX_ENDPOINTS]);
        assert_eq!(
            [dsp.in_flight_frames, direct.in_flight_frames],
            [i64::MAX; MAX_ENDPOINTS]
        );
        let mut reply = ExchangeOut {
            size: HEADER_BYTES as u32,
            version: CONTRACT_VERSION,
            ..Default::default()
        };
        reply.endpoints[0].generation = dsp.generation;
        reply.endpoints[1].generation = direct.generation + 1;
        // Write into the request buffer as the driver would on completion.
        unsafe {
            request
                .output
                .as_mut_ptr()
                .cast::<ExchangeOut>()
                .write_unaligned(reply)
        };
        let pending = Pending {
            file: 1,
            request,
            in_flight: false,
            hold: Some(hold),
        };
        assert_eq!(
            pending.heartbeat_loss(&Shared::default(), HEADER_BYTES as u32),
            [false, true]
        );
    }
}

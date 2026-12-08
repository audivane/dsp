//! The virtual driver's v4 control device. The worker owns the file and
//! publishes metadata. The render thread leases the file for one EXCHANGE.

use crate::driver::SinkVolumePort;
use crate::endpoint::{EndpointBackend, EpFormat, EpState, Exchange};
use crate::system::DacParams;
use audivane_io_core::varispeed_sched::pull_bound;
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

pub(crate) static IDLE_RATE: AtomicU32 = AtomicU32::new(48_000);

const HEADER_BYTES: usize = size_of::<ExchangeOut>();
const INVALID_EXCHANGE_REPLY: i32 = -1;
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

struct Pending {
    file: usize,
    request: Box<Request>,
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
    fn poll(&mut self, shared: &Shared) {
        if self.current.is_none() {
            let Ok(pending) = self.pending.pop() else {
                return;
            };
            // The lease prevents the worker closing the file until completion.
            unsafe { CancelIoEx(pending.file as HANDLE, pending.request.operation.get()) };
            self.current = Some(pending);
        }
        let pending = self.current.as_mut().expect("pending request");
        let dropped = match pending.request.complete(pending.file as HANDLE) {
            Ok(None) => return,
            Ok(Some(used)) => pending.request.lost_frames(used),
            Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {
                [false; MAX_ENDPOINTS]
            }
            Err(error) => {
                shared.connection_error(&error);
                [true; MAX_ENDPOINTS]
            }
        };
        let request = self.current.take().expect("pending request").request;
        shared.leased.store(false, SeqCst);
        shared.refresh.store(true, Release);
        // One request can be in flight. The return slot is empty until we
        // receive a new request, which requires the render thread to take it.
        let _ = self.returned.push(Retired { request, dropped });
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
    volume.endpoint_connection(false, result.as_ref().err().map(ToString::to_string));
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
        retirement.poll(shared);
        shared.take_reopen_error()?;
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
            volume.endpoint_connection(true, None);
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
        if unsafe { WaitForSingleObject(changed.0, 5) } == WAIT_OBJECT_0 {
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

// The request has one render-thread owner. Its event can be signalled by
// the I/O manager, which accesses only the stable boxed request/buffers.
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

    fn lost_frames(&self, used: u32) -> [bool; MAX_ENDPOINTS] {
        if (used as usize) < HEADER_BYTES || used as usize > self.output.len() {
            return [true; MAX_ENDPOINTS];
        }
        // Only the integer header is inspected. Request output stays owned
        // here until the OS has returned a terminal completion.
        let reply = unsafe { self.output.as_ptr().cast::<ExchangeOut>().read_unaligned() };
        if !valid_header::<ExchangeOut>(reply.size as usize, reply.version) {
            return [true; MAX_ENDPOINTS];
        }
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

    fn discontinuity(&mut self, ep: usize) {
        self.stream_seq[ep] = self.stream_seq[ep].wrapping_add(1);
    }

    fn transport_lost(&mut self, ep: usize) {
        self.discontinuity(ep);
        self.transport_epoch[ep] = self.transport_epoch[ep].wrapping_add(1);
    }

    fn exchange_done(&mut self, used: u32) -> [usize; MAX_ENDPOINTS] {
        let request = self.request.as_ref().expect("completed request");
        let out = &request.output;
        if (used as usize) < HEADER_BYTES || used as usize > out.len() {
            self.shared.request_reopen(INVALID_EXCHANGE_REPLY);
            return [0; MAX_ENDPOINTS];
        }
        // SAFETY: all fields are integers and the complete header is present.
        let reply = unsafe { out.as_ptr().cast::<ExchangeOut>().read_unaligned() };
        if !valid_header::<ExchangeOut>(reply.size as usize, reply.version) {
            self.shared.request_reopen(INVALID_EXCHANGE_REPLY);
            return [0; MAX_ENDPOINTS];
        }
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
        port.endpoint_connection(false, None);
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
                        let message = error.to_string();
                        port.endpoint_connection(false, Some(message.clone()));
                        if message != last_error {
                            log::warn!("Audivane virtual endpoints: {message}");
                            last_error = message;
                        }
                    }
                    if !shared.stop.load(Acquire) {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
        {
            startup_status.endpoint_connection(false, Some(err.to_string()));
            log::error!("cannot start virtual endpoint worker: {err}");
        }
    }

    fn clock(&mut self, period: Option<DacParams>) {
        self.period_ns = period.map_or(0, |p| {
            (u64::from(p.period_frames) * 1_000_000_000).div_ceil(u64::from(p.rate.max(1)))
        });
        self.shared.period_ns.store(self.period_ns, Release);
    }

    fn refresh_state(&mut self) {
        self.refresh();
    }

    fn maintain(&mut self) {
        self.refresh();
        if self.period_ns != 0 && self.snapshot.paced_period_ns == self.period_ns {
            let state = self.state();
            let _ = self.exchange(&Exchange {
                seq: state.map(|e| e.format.seq),
                in_flight: [i64::MAX; MAX_ENDPOINTS],
                ..Default::default()
            });
        }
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
                let want = if valid {
                    exchange.want[ep].min(crate::vs::CARRY_FRAMES)
                } else {
                    0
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
        let result = request.submit(file as HANDLE, size).and_then(|result| {
            if result.is_some() {
                return Ok(result);
            }
            let budget_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32;
            if budget_ms != 0 {
                unsafe { WaitForSingleObject(request.event.0, budget_ms) };
            }
            request.complete(file as HANDLE)
        });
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
                if self.pending.push(Pending { file, request }).is_err() {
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

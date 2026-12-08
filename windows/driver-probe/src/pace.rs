//! `pace`: a stand-in for the daemon. Attaches, sets both endpoints to the
//! daemon-paced clock and runs one EXCHANGE per period on its own clock
//! (a QPC timer, optionally off by some ppm), keeping one endpoint's
//! frames (optionally into a WAV) and discarding the other's. Checks the
//! position the driver publishes against the contract's formula.

use std::io;
use std::mem::size_of;
use std::ptr::null;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
    INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};

use crate::contract::{self, Clock, ExchangeEndpointIn, ExchangeIn, SetClockIn, State};
use crate::control::{Control, Event, wide};
use crate::wav::{WavFormat, WavWriter};

pub struct PaceOptions {
    pub seconds: f64,
    pub period_ms: u32,
    /// The tool's clock error: positive runs fast (consumes more).
    pub ppm: f64,
    pub target_us: u32,
    /// The endpoint whose frames are kept.
    pub endpoint: usize,
    pub wav: Option<String>,
    pub in_flight_ms: u32,
    /// Stop exchanging for `stall_ms` once, `stall_at` seconds in.
    pub stall_at: Option<f64>,
    pub stall_ms: u64,
    pub quiet: bool,
}

fn qpc() -> i64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceCounter(&mut v) };
    v
}

fn qpc_frequency() -> i64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceFrequency(&mut v) };
    v
}

struct Timer(HANDLE);

impl Timer {
    fn new() -> io::Result<Self> {
        let h = unsafe {
            CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }

    /// Sleeps until the QPC value `deadline`.
    fn wait_until(&self, deadline: i64, freq: i64) -> io::Result<()> {
        let now = qpc();
        if deadline <= now {
            return Ok(());
        }
        let hns = ((deadline - now) as i128 * 10_000_000 / freq as i128) as i64;
        let due = -hns.max(1);
        if unsafe { SetWaitableTimer(self.0, &due, 0, None, null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe { WaitForSingleObject(self.0, INFINITE) };
        Ok(())
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn wav_format(f: &contract::Format) -> WavFormat {
    WavFormat {
        rate: f.sample_rate,
        channels: f.channels,
        container_bits: f.container_bits,
        valid_bits: f.valid_bits,
        float: f.sample_type == contract::SAMPLE_FLOAT,
    }
}

#[derive(Default)]
struct EpStats {
    exchanges: u64,
    frames: u64,
    priming_periods: u64,
    underruns: u64,
    underrun_times: Vec<f64>,
    stale: u64,
    watchdog: u64,
    position_checks: u64,
    position_holds: u64,
    draining: u64,
    position_mismatches: u64,
    first_mismatch: Option<String>,
    last_position: u64,
    /// Generation of the last reply: a new one (a new stream, or Prepare)
    /// restarts the position at 0.
    last_generation: u32,
    acc: u64,
}

pub fn pace(opts: &PaceOptions) -> Result<i32, Box<dyn std::error::Error>> {
    let control = Control::open()?;
    let state_event = Event::new()?;
    let ready_event = Event::new()?;
    let attached = control.attach_with_ready(&state_event, &ready_event)?;
    let endpoints = (attached.endpoint_count as usize).min(contract::MAX_ENDPOINTS);
    let speed = 1.0 + opts.ppm / 1e6;
    let mut clock = SetClockIn {
        period_us: ((f64::from(opts.period_ms) * 1_000.0 / speed).ceil() as u32)
            .min(contract::MAX_PERIOD_US),
        reserved: 0,
        size: size_of::<SetClockIn>() as u32,
        version: contract::CONTRACT_VERSION,
        endpoints: [Clock::default(); contract::MAX_ENDPOINTS],
    };
    for c in clock.endpoints.iter_mut() {
        *c = Clock {
            mode: contract::CLOCK_DAEMON_PACED,
            target_us: opts.target_us,
        };
    }
    control.set_clock(&clock)?;

    let task = wide("Pro Audio");
    let mut task_index = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut task_index) };
    let timer = Timer::new()?;
    let freq = qpc_frequency();
    let period_qpc = opts.period_ms as f64 / 1000.0 * freq as f64 / speed;
    println!(
        "pace: {} endpoint(s), period {} ms, clock {:+.0} ppm, target {} us, keep endpoint {}, in flight {} ms{}",
        endpoints,
        opts.period_ms,
        opts.ppm,
        opts.target_us,
        opts.endpoint,
        opts.in_flight_ms,
        if mmcss.is_null() { " (no MMCSS)" } else { "" }
    );

    let mut state: State = control.get_state()?;
    let mut buffer = vec![0u8; 4 << 20];
    let mut stats: [EpStats; contract::MAX_ENDPOINTS] = Default::default();
    let mut wav: Option<WavWriter> = None;
    let mut wav_files = 0u32;
    let mut late_wakeups = 0u64;
    let mut max_late_ms = 0f64;
    let mut ready_signals = 0u64;
    let mut stalled = false;
    let start = Instant::now();
    let t0 = qpc();
    let mut next_print = 1.0;
    let mut k: u64 = 0;
    let mut exchange_ticks =
        Vec::with_capacity((opts.seconds * 1000.0 / opts.period_ms as f64).ceil() as usize);

    while start.elapsed() < Duration::from_secs_f64(opts.seconds) {
        k += 1;
        let deadline = t0 + (k as f64 * period_qpc) as i64;
        timer.wait_until(deadline, freq)?;
        let now = qpc();
        let late_ms = (now - deadline) as f64 * 1000.0 / freq as f64;
        if late_ms > opts.period_ms as f64 {
            late_wakeups += 1;
        }
        max_late_ms = max_late_ms.max(late_ms);

        if let Some(at) = opts.stall_at
            && !stalled
            && start.elapsed().as_secs_f64() >= at
        {
            stalled = true;
            println!(
                "{:8.3} stalling {} ms",
                start.elapsed().as_secs_f64(),
                opts.stall_ms
            );
            std::thread::sleep(Duration::from_millis(opts.stall_ms));
            // Resume on the clock grid from now.
            let behind = ((qpc() - t0) as f64 / period_qpc) as u64;
            k = k.max(behind);
        }

        if ready_event.wait(0)? {
            ready_signals += 1;
        }
        if state_event.wait(0)? {
            state = control.get_state()?;
        }

        let mut input = ExchangeIn {
            size: size_of::<ExchangeIn>() as u32,
            version: contract::CONTRACT_VERSION,
            qpc: now as u64,
            endpoints: [ExchangeEndpointIn::default(); contract::MAX_ENDPOINTS],
        };
        let mut in_flight = [0i64; contract::MAX_ENDPOINTS];
        for i in 0..endpoints {
            let e = &state.endpoints[i];
            let rate = e.format.sample_rate as u64;
            if e.stream_state == contract::STREAM_NONE || rate == 0 {
                stats[i].acc = 0;
                continue;
            }
            // One nominal period of the tool's clock at the endpoint's rate.
            let total = stats[i].acc + opts.period_ms as u64 * rate;
            stats[i].acc = total % 1000;
            if i == opts.endpoint {
                in_flight[i] = (opts.in_flight_ms as u64 * rate / 1000) as i64;
            }
            input.endpoints[i] = ExchangeEndpointIn {
                generation: e.generation,
                flags: if i == opts.endpoint {
                    contract::EXCHANGE_KEEP
                } else {
                    0
                },
                max_frames: (total / 1000) as u32,
                reserved: 0,
                in_flight_frames: in_flight[i],
            };
        }

        let payload: usize = input
            .endpoints
            .iter()
            .zip(&state.endpoints)
            .filter(|(request, _)| request.flags & contract::EXCHANGE_KEEP != 0)
            .map(|(request, endpoint)| {
                15 + request.max_frames as usize * endpoint.format.block_align as usize
            })
            .sum();
        let size = (size_of::<contract::ExchangeOut>() + payload).min(buffer.len());
        let before = qpc();
        let (reply, _used) = control.exchange(&input, &mut buffer[..size])?;
        exchange_ticks.push(qpc() - before);
        let t = start.elapsed().as_secs_f64();
        let mut reread = false;
        for i in 0..endpoints {
            let o = &reply.endpoints[i];
            let s = &mut stats[i];
            if o.generation != state.endpoints[i].generation {
                reread = true;
            }
            if o.flags & contract::EP_STREAM == 0 {
                continue;
            }
            if o.generation != s.last_generation {
                s.last_generation = o.generation;
                s.last_position = 0;
            }
            s.exchanges += 1;
            s.frames += o.frames as u64;
            if o.flags & contract::EP_PRIMING != 0 {
                s.priming_periods += 1;
            }
            if o.flags & contract::EP_STALE != 0 {
                s.stale += 1;
            }
            if o.flags & contract::EP_WATCHDOG != 0 {
                s.watchdog += 1;
                println!("{t:8.3} [{i}] watchdog interrupted the stream");
            }
            if o.flags & contract::EP_DRAINING != 0 {
                s.draining += 1;
            }
            if o.flags & contract::EP_UNDERRUN != 0 {
                s.underruns += 1;
                if s.underrun_times.len() < 20 {
                    s.underrun_times.push(t);
                }
            }
            // A watchdog reply holds the last position. Other paced replies
            // can publish consumed - in flight - kept now.
            let running_paced = o.flags & contract::EP_RUNNING != 0
                && o.flags & contract::EP_PACED != 0
                && o.flags & (contract::EP_STALE | contract::EP_WATCHDOG) == 0;
            if running_paced {
                let kept = if input.endpoints[i].flags & contract::EXCHANGE_KEEP != 0 {
                    o.frames as u64
                } else {
                    0
                };
                let lag = (in_flight[i].max(0) as u64).min(o.frames_consumed) + kept;
                let want = o.frames_consumed.saturating_sub(lag);
                s.position_checks += 1;
                if o.flags & contract::EP_HELD != 0 {
                    // The last pair holds (this call's position or Qpc went
                    // back); the monotonic check below covers it.
                    s.position_holds += 1;
                } else if o.position_frames != want {
                    s.position_mismatches += 1;
                    s.first_mismatch.get_or_insert(format!(
                        "t {t:.3}: position {} expected {} (consumed {}, in flight {}, kept {})",
                        o.position_frames, want, o.frames_consumed, in_flight[i], kept
                    ));
                }
            }
            if o.position_frames < s.last_position {
                s.position_mismatches += 1;
                s.first_mismatch
                    .get_or_insert(format!("t {t:.3}: position went back"));
            }
            s.last_position = o.position_frames;

            if i == opts.endpoint && o.frames > 0 && opts.wav.is_some() {
                let format = wav_format(&state.endpoints[i].format);
                if wav.as_ref().map(|w| w.format()) != Some(format) {
                    if let Some(w) = wav.take() {
                        w.finish()?;
                    }
                    let base = opts.wav.as_deref().unwrap_or("capture.wav");
                    let path = if wav_files == 0 {
                        base.to_string()
                    } else {
                        format!("{base}.{wav_files}.wav")
                    };
                    wav_files += 1;
                    println!("{t:8.3} writing {path} ({})", format.describe());
                    wav = Some(WavWriter::create(&path, format)?);
                }
                let start_byte = o.data_offset as usize;
                let end = start_byte + o.frames as usize * o.block_align as usize;
                if let Some(w) = wav.as_mut() {
                    w.write(&buffer[start_byte..end])?;
                }
            }
        }
        if reread || reply.sequence != state.sequence {
            state = control.get_state()?;
        }

        if !opts.quiet && t >= next_print {
            next_print += 1.0;
            let e = &state.endpoints[opts.endpoint];
            let o = &reply.endpoints[opts.endpoint];
            println!(
                "{t:8.3} [{}] {} flags 0x{:02x} fifo {}/{} consumed {} pos {} | underruns {} late {} watchdog {} | wake late {:.2} ms max",
                opts.endpoint,
                contract::stream_state_name(o.stream_state),
                o.flags,
                o.fifo_frames,
                o.target_frames,
                o.frames_consumed,
                o.position_frames,
                e.underruns,
                e.late_packets,
                e.watchdog_trips,
                max_late_ms
            );
        }
    }

    if let Some(w) = wav.take() {
        let frames = w.frames();
        w.finish()?;
        println!("pace: wrote {frames} frames");
    }
    let state = control.get_state()?;
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "pace: done after {elapsed:.2} s, {k} periods, {late_wakeups} wakeups over a period late (max {max_late_ms:.2} ms), {ready_signals} ready signal(s)"
    );
    if !exchange_ticks.is_empty() {
        exchange_ticks.sort_unstable();
        let last = exchange_ticks.len() - 1;
        let us = |i| exchange_ticks[i] as f64 * 1_000_000.0 / freq as f64;
        println!(
            "pace: EXCHANGE p50 {:.1} us, p99 {:.1} us, max {:.1} us",
            us(last / 2),
            us(last * 99 / 100),
            us(last)
        );
    }
    let mut failures = 0;
    for (i, (s, e)) in stats
        .iter()
        .zip(&state.endpoints)
        .enumerate()
        .take(endpoints)
    {
        println!(
            "pace: [{i}] {} exchanges, {} frames ({:.1} s at {} Hz), priming {} periods, stale {}, underruns {} {:?}, watchdog {}",
            s.exchanges,
            s.frames,
            s.frames as f64 / e.format.sample_rate.max(1) as f64,
            e.format.sample_rate,
            s.priming_periods,
            s.stale,
            s.underruns,
            s.underrun_times,
            s.watchdog
        );
        println!(
            "pace: [{i}] position checks {}, held {}, mismatches {}, draining replies {}{}",
            s.position_checks,
            s.position_holds,
            s.position_mismatches,
            s.draining,
            s.first_mismatch
                .as_deref()
                .map(|m| format!(" (first: {m})"))
                .unwrap_or_default()
        );
        println!(
            "pace: [{i}] driver: completed {} (notify failures {}) late packets {} SetRenderPacket {} (late {} ahead {} eos {}) underruns {} watchdog trips {} timer glitches {}",
            e.packets_completed,
            e.notify_failures,
            e.late_packets,
            e.render_packet_calls,
            e.render_packet_late,
            e.render_packet_ahead,
            e.eos_count,
            e.underruns,
            e.watchdog_trips,
            e.timer_glitches
        );
        if s.position_mismatches > 0 {
            failures += 1;
        }
    }
    Ok(if failures == 0 { 0 } else { 1 })
}

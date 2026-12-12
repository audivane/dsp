//! A minimal player for the player output drivers, loading them through COM
//! the way players do. A test tool.
//!
//! ```text
//! play gen OUT.wav RATE BITS SECONDS     a deterministic noise-like signal
//! play <dsp|direct> FILE.wav... [--live] [--buffer N] [--timeinfo 0|1]
//!      [--idle SECONDS] [--freeze PID:MS] [--timelog OUT.csv]
//! play <dsp|direct> --hold SECONDS       init only, then release
//! play <dsp|direct> --reset-test sync|race FILE.wav COUNT
//! ```
//!
//! `--reset-test` provokes reset requests by moving the section's reset
//! epoch (as a DAC loss does). `sync`: the reset handler stops, rebuilds
//! the buffers and starts again inside the handler, on the driver's
//! thread. `race`: a slow reset handler while the main thread stops and
//! disposes; nothing may call the host after `stop` returned.
//!
//! `--idle` waits after `createBuffers`, before the first `start` (an
//! initialised, stopped host; restart the engine meanwhile). `--freeze`
//! suspends process PID (the engine) for MS ms around each stop/start
//! between files, as a DAC open that outlasts the driver's drain would.
//!
//! Each file plays at its own rate: stop, set the rate, start again (as
//! players do between tracks), or with `--live` a rate change while
//! running. Prints one line per file and how the driver answered; a reset
//! request from the driver ends playback (exit code 4). `--timelog` writes
//! the time info of every buffer switch (sample position, system time ns,
//! rate, and the host's own QPC time ns) and prints a summary.

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
}

#[cfg(windows)]
fn main() {
    std::process::exit(match win::run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    });
}

#[cfg(windows)]
mod win {
    use audivane_player_out::abi::*;
    use audivane_win_player_out_contract::DRIVERS;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, Ordering::*};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };

    type Iasio = *mut *const IAsioVtbl<c_void>;

    struct Play {
        samples: Vec<i32>,
        bits: u32,
        frames: usize,
        size: usize,
        float: bool,
        pos: AtomicU64,
    }

    /// The driver's buffers per channel and half (replaced by a rebuild).
    static BUFS: [[AtomicPtr<c_void>; 2]; 2] = [
        [AtomicPtr::new(null_mut()), AtomicPtr::new(null_mut())],
        [AtomicPtr::new(null_mut()), AtomicPtr::new(null_mut())],
    ];
    /// `--reset-test`: the driver, the handler's behaviour and what it saw.
    static DRV: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
    static SYNC_RESET: AtomicBool = AtomicBool::new(false);
    static SLOW_RESET_MS: AtomicU64 = AtomicU64::new(0);
    /// The handler stays this long after its rebuild (`outlive`).
    static AFTER_REBUILD_MS: AtomicU64 = AtomicU64::new(0);
    static HANDLER_RETURNED: AtomicBool = AtomicBool::new(false);
    /// `pause`: the handler waits after its inline stop until resumed.
    static PAUSE_AFTER_STOP: AtomicBool = AtomicBool::new(false);
    static PAUSED: AtomicBool = AtomicBool::new(false);
    static RESUME: AtomicBool = AtomicBool::new(false);
    static RESETS: AtomicU64 = AtomicU64::new(0);
    static STOPPED: AtomicBool = AtomicBool::new(false);
    static AFTER_STOP: AtomicU64 = AtomicU64::new(0);
    static HANDLER_CODES: [AtomicI32; 4] = [
        AtomicI32::new(1),
        AtomicI32::new(1),
        AtomicI32::new(1),
        AtomicI32::new(1),
    ];
    static SIZE: AtomicU64 = AtomicU64::new(0);

    static PLAY: AtomicPtr<Play> = AtomicPtr::new(null_mut());
    static DONE: AtomicBool = AtomicBool::new(false);
    static RESET: AtomicBool = AtomicBool::new(false);
    static TIME_INFO: AtomicBool = AtomicBool::new(true);
    static SWITCHES: AtomicU64 = AtomicU64::new(0);

    fn fill(index: i32) {
        SWITCHES.fetch_add(1, Relaxed);
        if STOPPED.load(Acquire) {
            AFTER_STOP.fetch_add(1, Relaxed);
        }
        let p = PLAY.load(Acquire);
        if p.is_null() {
            return;
        }
        // SAFETY: the play outlives the stream; the buffers are the driver's.
        let p = unsafe { &*p };
        let at = p.pos.fetch_add(p.size as u64, AcqRel) as usize;
        for ch in 0..2 {
            let dst = BUFS[ch][index as usize & 1].load(Acquire);
            for i in 0..p.size {
                let f = at + i;
                let s = if f < p.frames {
                    p.samples[f * 2 + ch]
                } else {
                    0
                };
                // SAFETY: the driver's half buffer holds `size` 32-bit samples.
                unsafe {
                    if p.float {
                        let v = s as f32 / (1u64 << (p.bits - 1)) as f32;
                        *dst.cast::<f32>().add(i) = v;
                    } else {
                        *dst.cast::<i32>().add(i) = s << (32 - p.bits);
                    }
                }
            }
        }
        // Played out: the file plus a second for the engine's queues.
        if at > p.frames + p.size * 4 {
            DONE.store(true, Release);
        }
    }

    unsafe extern "C" fn switch(index: i32, _direct: AsioBool) {
        fill(index);
    }

    /// `--timelog`: (position, system time, rate, host QPC) per switch.
    const TIMELOG: usize = 1 << 18;
    static TIMES: [[AtomicU64; 4]; TIMELOG] = [const { [const { AtomicU64::new(0) }; 4] }; TIMELOG];
    static TIMES_N: AtomicU64 = AtomicU64::new(0);

    fn qpc_ns() -> u64 {
        use windows_sys::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let (mut c, mut f) = (0i64, 0i64);
        // SAFETY: out-pointers to locals.
        unsafe {
            QueryPerformanceCounter(&mut c);
            QueryPerformanceFrequency(&mut f);
        }
        (c as u128 * 1_000_000_000 / f.max(1) as u128) as u64
    }

    unsafe extern "C" fn switch_time(t: *mut AsioTime, index: i32, _d: AsioBool) -> *mut AsioTime {
        let n = TIMES_N.fetch_add(1, Relaxed) as usize;
        if n < TIMELOG && !t.is_null() {
            // SAFETY: the driver's time info for this switch.
            let i = unsafe { &(*t).time_info };
            let w = |v: AsioU64| (u64::from(v.hi) << 32) | u64::from(v.lo);
            let row = &TIMES[n];
            row[0].store(w(i.sample_position), Relaxed);
            row[1].store(w(i.system_time), Relaxed);
            row[2].store(i.sample_rate as u64, Relaxed);
            row[3].store(qpc_ns(), Relaxed);
        }
        fill(index);
        t
    }

    /// Write the time log and summarise: per rate, the spread of the time
    /// steps against the nominal block time, and whether the pairs go
    /// forward.
    fn write_timelog(path: &str) -> Result<(), String> {
        let n = (TIMES_N.load(Relaxed) as usize).min(TIMELOG);
        let rows: Vec<[u64; 4]> = TIMES[..n]
            .iter()
            .map(|r| std::array::from_fn(|k| r[k].load(Relaxed)))
            .collect();
        let mut text = String::from("position,system_ns,rate,host_qpc_ns\n");
        for r in &rows {
            text += &format!("{},{},{},{}\n", r[0], r[1], r[2], r[3]);
        }
        std::fs::write(path, text).map_err(|e| e.to_string())?;
        let (mut back, mut worst, mut host_worst) = (0, 0f64, 0f64);
        for w in rows.windows(2) {
            let (a, b) = (w[0], w[1]);
            if b[0] <= a[0] || b[1] <= a[1] {
                back += 1;
                continue;
            }
            if b[2] != a[2] || b[2] == 0 {
                continue;
            }
            let nominal = (b[0] - a[0]) as f64 * 1e9 / b[2] as f64;
            worst = worst.max(((b[1] - a[1]) as f64 - nominal).abs() / nominal);
            host_worst = host_worst.max(((b[3] - a[3]) as f64 - nominal).abs() / nominal);
        }
        println!(
            "timelog: {n} switches, {back} not forward, worst step error {:.2} % (host wake times {:.0} %)",
            worst * 100.0,
            host_worst * 100.0
        );
        Ok(())
    }

    unsafe extern "C" fn rate_changed(_rate: f64) {}

    unsafe extern "C" fn message(selector: i32, value: i32, _m: *mut c_void, _o: *mut f64) -> i32 {
        match selector {
            MSG_SELECTOR_SUPPORTED => matches!(
                value,
                MSG_RESET_REQUEST
                    | MSG_ENGINE_VERSION
                    | MSG_LATENCIES_CHANGED
                    | MSG_SUPPORTS_TIME_INFO
            ) as i32,
            MSG_ENGINE_VERSION => 2,
            MSG_RESET_REQUEST => {
                RESETS.fetch_add(1, Relaxed);
                if STOPPED.load(Acquire) {
                    AFTER_STOP.fetch_add(1, Relaxed);
                }
                let ms = SLOW_RESET_MS.load(Relaxed);
                if ms > 0 {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                if SYNC_RESET.load(Relaxed) {
                    // SAFETY: the driver outlives the test.
                    unsafe { rebuild(DRV.load(Acquire)) };
                    let ms = AFTER_REBUILD_MS.load(Relaxed);
                    if ms > 0 {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                } else {
                    RESET.store(true, Release);
                }
                HANDLER_RETURNED.store(true, Release);
                1
            }
            MSG_LATENCIES_CHANGED => 1,
            MSG_SUPPORTS_TIME_INFO => TIME_INFO.load(Relaxed) as i32,
            _ => 0,
        }
    }

    /// A host that reopens inside its reset handler: stop, dispose, create
    /// and start, on the driver's thread.
    unsafe fn rebuild(drv: *mut c_void) {
        // SAFETY: a live driver and valid pointers.
        unsafe {
            let v = &**drv.cast::<*const IAsioVtbl<c_void>>();
            HANDLER_CODES[0].store((v.stop)(drv), Relaxed);
            if PAUSE_AFTER_STOP.load(Relaxed) {
                PAUSED.store(true, Release);
                let t0 = Instant::now();
                while !RESUME.load(Acquire) && t0.elapsed().as_secs() < 5 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            HANDLER_CODES[1].store((v.dispose_buffers)(drv), Relaxed);
            let mut infos = buffer_infos();
            let size = SIZE.load(Relaxed) as i32;
            let r = (v.create_buffers)(drv, infos.as_mut_ptr(), 2, size, &CALLBACKS);
            HANDLER_CODES[2].store(r, Relaxed);
            set_bufs(&infos);
            HANDLER_CODES[3].store((v.start)(drv), Relaxed);
        }
    }

    fn buffer_infos() -> [AsioBufferInfo; 2] {
        [0, 1].map(|ch| AsioBufferInfo {
            is_input: 0,
            channel_num: ch,
            buffers: [null_mut(); 2],
        })
    }

    fn set_bufs(infos: &[AsioBufferInfo; 2]) {
        for (ch, info) in infos.iter().enumerate() {
            for half in 0..2 {
                BUFS[ch][half].store(info.buffers[half], Release);
            }
        }
    }

    /// Move endpoint `ep`'s reset epoch, as a DAC loss does.
    fn poke_epoch(ep: usize) -> Result<(), String> {
        ring(ep)?.header.reset_epoch.fetch_add(1, AcqRel);
        Ok(())
    }

    /// Endpoint `ep`'s section of the current engine run.
    fn ring(ep: usize) -> Result<audivane_win_player_out_contract::View<'static>, String> {
        use audivane_win_player_out_contract::{
            INDEX_BYTES, INDEX_NAME, Index, SECTION_BYTES, View, section_name,
        };
        use windows_sys::Win32::System::Memory::{
            FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingW,
        };
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        // SAFETY: test-only mappings of the engine's sections, kept for the
        // process's life.
        unsafe {
            let index = OpenFileMappingW(FILE_MAP_READ, 0, wide(INDEX_NAME).as_ptr());
            let base = MapViewOfFile(index, FILE_MAP_READ, 0, 0, INDEX_BYTES);
            if base.Value.is_null() {
                return Err("no index".into());
            }
            let (token, _) = Index::from_raw(base.Value.cast())
                .current()
                .ok_or("no engine run")?;
            let access = FILE_MAP_READ | FILE_MAP_WRITE;
            let ring = OpenFileMappingW(access, 0, wide(&section_name(token, ep)).as_ptr());
            let base = MapViewOfFile(ring, access, 0, 0, SECTION_BYTES);
            if base.Value.is_null() {
                return Err("no section".into());
            }
            Ok(View::from_raw(base.Value.cast()))
        }
    }

    static CALLBACKS: AsioCallbacks = AsioCallbacks {
        buffer_switch: Some(switch),
        sample_rate_did_change: Some(rate_changed),
        asio_message: Some(message),
        buffer_switch_time_info: Some(switch_time),
    };

    struct Driver(Iasio);

    impl Driver {
        fn v(&self) -> &IAsioVtbl<c_void> {
            // SAFETY: a live COM object.
            unsafe { &**self.0 }
        }
        fn this(&self) -> *mut c_void {
            self.0.cast()
        }
        fn error(&self) -> String {
            let mut buf = [0u8; 128];
            // SAFETY: a 124-byte message buffer at least.
            unsafe { (self.v().get_error_message)(self.this(), buf.as_mut_ptr()) };
            let n = buf.iter().position(|&b| b == 0).unwrap_or(0);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }
    }

    impl Drop for Driver {
        fn drop(&mut self) {
            // SAFETY: our reference.
            unsafe { (self.v().release)(self.this()) };
        }
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: *mut c_void) -> i32;
        fn NtResumeProcess(process: *mut c_void) -> i32;
    }

    /// A suspended process, resumed on drop.
    struct Frozen {
        process: *mut c_void,
        since: Instant,
    }

    impl Frozen {
        fn new(pid: u32) -> Result<Self, String> {
            const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
            // SAFETY: a handle we own; closed on drop.
            unsafe {
                let process = windows_sys::Win32::System::Threading::OpenProcess(
                    PROCESS_SUSPEND_RESUME,
                    0,
                    pid,
                );
                if process.is_null() {
                    return Err(format!("cannot open process {pid}"));
                }
                NtSuspendProcess(process);
                Ok(Self {
                    process,
                    since: Instant::now(),
                })
            }
        }
    }

    impl Drop for Frozen {
        fn drop(&mut self) {
            // SAFETY: our handle.
            unsafe {
                NtResumeProcess(self.process);
                windows_sys::Win32::Foundation::CloseHandle(self.process);
            }
        }
    }

    fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    }

    fn generate(args: &[String]) -> Result<i32, String> {
        let [out, rate, bits, secs] = args else {
            return Err("gen OUT.wav RATE BITS SECONDS".into());
        };
        let rate: u32 = rate.parse().map_err(|_| "rate")?;
        let bits: u16 = bits.parse().map_err(|_| "bits")?;
        let secs: u32 = secs.parse().map_err(|_| "seconds")?;
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(out, spec).map_err(|e| e.to_string())?;
        let mut x = 0x2545_f491_u32 ^ rate ^ u32::from(bits);
        let max = (1i64 << (bits - 1)) - 1;
        for n in 0..rate * secs {
            for ch in 0..2 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                // A tone plus noise at about -12 dBFS, every bit in use.
                let t = n as f64 / rate as f64;
                let tone = (2.0 * std::f64::consts::PI * (440.0 + 220.0 * ch as f64) * t).sin();
                let noise = (x as f64 / u32::MAX as f64) * 2.0 - 1.0;
                let v = ((0.2 * tone + 0.05 * noise) * max as f64) as i32;
                w.write_sample(v).map_err(|e| e.to_string())?;
            }
        }
        w.finalize().map_err(|e| e.to_string())?;
        println!("wrote {out}: {rate} Hz, {bits}-bit, {secs} s");
        Ok(0)
    }

    fn read(path: &str) -> Result<(u32, u32, Vec<i32>), String> {
        let mut r = hound::WavReader::open(path).map_err(|e| format!("{path}: {e}"))?;
        let spec = r.spec();
        if spec.channels != 2 || spec.sample_format != hound::SampleFormat::Int {
            return Err(format!("{path}: stereo integer WAV only"));
        }
        let samples = r
            .samples::<i32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok((spec.sample_rate, u32::from(spec.bits_per_sample), samples))
    }

    pub fn run() -> Result<i32, String> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some(first) = args.first() else {
            return Err("usage: see the source".into());
        };
        if first == "gen" {
            return generate(&args[1..]);
        }
        let ep = match first.as_str() {
            "dsp" => 0,
            "direct" => 1,
            _ => return Err("driver: dsp or direct".into()),
        };
        TIME_INFO.store(arg(&args, "--timeinfo") != Some("0"), Relaxed);
        let clsid = Guid::from_u128(DRIVERS[ep].1);
        let mut obj: *mut c_void = null_mut();
        // SAFETY: COM calls with valid pointers.
        unsafe {
            CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED as u32);
            let hr = CoCreateInstance(
                (&clsid as *const Guid).cast(),
                null_mut(),
                CLSCTX_INPROC_SERVER,
                (&clsid as *const Guid).cast(),
                &mut obj,
            );
            if hr != 0 {
                return Err(format!("CoCreateInstance {hr:#x}"));
            }
        }
        let d = Driver(obj.cast());
        let mut name = [0u8; 32];
        // SAFETY: interface calls on a live driver with valid buffers.
        unsafe {
            (d.v().get_driver_name)(d.this(), name.as_mut_ptr());
            let n = name.iter().position(|&b| b == 0).unwrap_or(0);
            println!("driver: {}", String::from_utf8_lossy(&name[..n]));
            if (d.v().init)(d.this(), null_mut()) == ASIO_FALSE {
                println!("init refused: {}", d.error());
                return Ok(3);
            }
        }
        if let Some(mode) = arg(&args, "--reset-test") {
            return reset_test(&d, ep, mode, &args);
        }
        if let Some(secs) = arg(&args, "--hold") {
            let secs: u64 = secs.parse().map_err(|_| "hold")?;
            println!("init ok; holding {secs} s");
            std::thread::sleep(Duration::from_secs(secs));
            return Ok(0);
        }
        let live = args.iter().any(|a| a == "--live");
        let mut idle = arg(&args, "--idle").and_then(|s| s.parse::<u64>().ok());
        let freeze = arg(&args, "--freeze").and_then(|s| {
            let (pid, ms) = s.split_once(':')?;
            Some((pid.parse::<u32>().ok()?, ms.parse::<u64>().ok()?))
        });
        let files: Vec<&String> = args[1..].iter().filter(|a| a.ends_with(".wav")).collect();
        let mut running = false;
        let mut kept: Vec<Box<Play>> = Vec::new();
        let mut size = 0usize;
        let mut infos = [
            AsioBufferInfo {
                is_input: 0,
                channel_num: 0,
                buffers: [null_mut(); 2],
            },
            AsioBufferInfo {
                is_input: 0,
                channel_num: 1,
                buffers: [null_mut(); 2],
            },
        ];
        let mut code = 0;
        for file in files {
            let (rate, bits, samples) = read(file)?;
            let mut started = Instant::now();
            // SAFETY: interface calls on a live driver with valid pointers.
            unsafe {
                let v = d.v();
                let can = (v.can_sample_rate)(d.this(), f64::from(rate));
                let frozen = match freeze {
                    Some((pid, ms)) if running && !live => Some((Frozen::new(pid)?, ms)),
                    _ => None,
                };
                if running && !live {
                    (v.stop)(d.this());
                    (v.dispose_buffers)(d.this());
                    running = false;
                }
                let set = (v.set_sample_rate)(d.this(), f64::from(rate));
                if !running {
                    let (mut min, mut max, mut pref, mut gran) = (0, 0, 0, 0);
                    (v.get_buffer_size)(d.this(), &mut min, &mut max, &mut pref, &mut gran);
                    size = arg(&args, "--buffer")
                        .and_then(|b| b.parse().ok())
                        .unwrap_or(pref) as usize;
                    let r = (v.create_buffers)(
                        d.this(),
                        infos.as_mut_ptr(),
                        2,
                        size as i32,
                        &CALLBACKS,
                    );
                    if r != ASE_OK {
                        return Err(format!("createBuffers {r}"));
                    }
                }
                let mut info = AsioChannelInfo {
                    channel: 0,
                    is_input: 0,
                    is_active: 0,
                    channel_group: 0,
                    sample_type: 0,
                    name: [0; 32],
                };
                (v.get_channel_info)(d.this(), &mut info);
                let play = Box::new(Play {
                    frames: samples.len() / 2,
                    samples,
                    bits,
                    size,
                    float: info.sample_type == ST_FLOAT32_LSB,
                    pos: AtomicU64::new(0),
                });
                set_bufs(&infos);
                DONE.store(false, Release);
                PLAY.store((&*play as *const Play).cast_mut(), Release);
                kept.push(play);
                if !running {
                    if let Some(secs) = idle.take() {
                        println!("buffers created; idle {secs} s before start");
                        std::thread::sleep(Duration::from_secs(secs));
                        started = Instant::now();
                    }
                    let r = (v.start)(d.this());
                    if r != ASE_OK {
                        println!("start refused ({r}): {}", d.error());
                        return Ok(5);
                    }
                    running = true;
                }
                if let Some((f, ms)) = frozen {
                    let rest = Duration::from_millis(ms).saturating_sub(f.since.elapsed());
                    std::thread::sleep(rest);
                    println!(
                        "engine frozen {} ms across stop/start",
                        f.since.elapsed().as_millis()
                    );
                }
                let p = kept.last().map(|p| p.frames).unwrap_or(0);
                let limit = Duration::from_secs_f64(p as f64 / f64::from(rate) + 15.0);
                while !DONE.load(Acquire) && !RESET.load(Acquire) && started.elapsed() < limit {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let (mut li, mut lo) = (0, 0);
                (v.get_latencies)(d.this(), &mut li, &mut lo);
                let mut pos = AsioU64::default();
                let mut stamp = AsioU64::default();
                let sp = (v.get_sample_position)(d.this(), &mut pos, &mut stamp);
                let mut now = 0.0;
                (v.get_sample_rate)(d.this(), &mut now);
                println!(
                    "{file}: {rate} Hz {bits}-bit, canSampleRate {can}, setSampleRate {set}, \
                     buffer {size}, type {}, played {:.2} s for {:.2} s of audio, rate now {now}, \
                     latency out {lo}, position {} ({sp}), switches {}, reset {}{}",
                    info.sample_type,
                    started.elapsed().as_secs_f64(),
                    p as f64 / f64::from(rate),
                    (u64::from(pos.hi) << 32) | u64::from(pos.lo),
                    SWITCHES.load(Relaxed),
                    RESET.load(Acquire),
                    if DONE.load(Acquire) {
                        ""
                    } else {
                        " (NOT DONE)"
                    }
                );
                if RESET.load(Acquire) {
                    code = 4;
                    break;
                }
            }
        }
        if running {
            // SAFETY: interface calls on a live driver.
            unsafe {
                (d.v().stop)(d.this());
                (d.v().dispose_buffers)(d.this());
            }
        }
        PLAY.store(null_mut(), Release);
        drop(d);
        drop(kept);
        if let Some(path) = arg(&args, "--timelog") {
            write_timelog(path)?;
        }
        Ok(code)
    }

    /// `--reset-test sync|race|outlive|startstop FILE.wav COUNT`.
    ///
    /// - `sync`: the handler stops, disposes, creates and starts inside.
    /// - `race`: the main thread stops against a slow handler.
    /// - `outlive`: the handler rebuilds, then stays a while; the main
    ///   thread's stop must wait for it.
    /// - `pause`: the handler pauses after its inline stop, an external
    ///   stop enters and waits, then the handler rebuilds and starts: the
    ///   external stop must stop that new run too before it returns.
    /// - `startstop`: start and stop at once, COUNT times; no stream may
    ///   stay running. Then holds the stopped claim 8 s.
    fn reset_test(d: &Driver, ep: usize, mode: &str, args: &[String]) -> Result<i32, String> {
        let file = args
            .iter()
            .find(|a| a.ends_with(".wav"))
            .ok_or("a WAV file")?;
        let count: usize = args.last().and_then(|c| c.parse().ok()).unwrap_or(5);
        let (rate, bits, samples) = read(file)?;
        DRV.store(d.this(), Release);
        let play = Box::new(Play {
            frames: samples.len() / 2,
            samples,
            bits,
            size: 0,
            float: ep == 0,
            pos: AtomicU64::new(0),
        });
        let mut failures = 0;
        // SAFETY: interface calls on a live driver with valid pointers.
        unsafe {
            let v = d.v();
            (v.set_sample_rate)(d.this(), f64::from(rate));
            let (mut min, mut max, mut pref, mut gran) = (0, 0, 0, 0);
            (v.get_buffer_size)(d.this(), &mut min, &mut max, &mut pref, &mut gran);
            SIZE.store(pref as u64, Relaxed);
            let mut play = play;
            play.size = pref as usize;
            PLAY.store(&mut *play, Release);
            let mut infos = buffer_infos();
            let r = (v.create_buffers)(d.this(), infos.as_mut_ptr(), 2, pref, &CALLBACKS);
            if r != ASE_OK {
                return Err(format!("createBuffers {r}"));
            }
            set_bufs(&infos);
            if mode == "startstop" {
                let view = ring(ep)?;
                for i in 0..count {
                    let s = (v.start)(d.this());
                    let t = (v.stop)(d.this());
                    let running = view.header.running.load(Acquire);
                    let ok = s == ASE_OK && t == ASE_OK && !view.is_running();
                    failures += usize::from(!ok);
                    println!(
                        "startstop {i}: start {s}, stop {t}, running word {running}{}",
                        if ok { "" } else { "  FAIL" }
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(500));
                let late = view.is_running();
                failures += usize::from(late);
                println!("startstop: running 500 ms later: {late}; holding the claim 8 s");
                std::thread::sleep(Duration::from_secs(8));
                (v.dispose_buffers)(d.this());
                PLAY.store(null_mut(), Release);
                drop(play);
                println!("reset test {mode}: {failures} failed of {count}");
                return Ok(i32::from(failures > 0) * 6);
            }
            if (v.start)(d.this()) != ASE_OK {
                return Err(format!("start: {}", d.error()));
            }
            std::thread::sleep(Duration::from_millis(800));
            for i in 0..count {
                let before = (SWITCHES.load(Relaxed), RESETS.load(Relaxed));
                if mode == "sync" {
                    SYNC_RESET.store(true, Relaxed);
                    poke_epoch(ep)?;
                    let t0 = Instant::now();
                    while RESETS.load(Relaxed) == before.1 && t0.elapsed().as_secs() < 3 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    std::thread::sleep(Duration::from_millis(800));
                    let codes = HANDLER_CODES.each_ref().map(|c| c.load(Relaxed));
                    let grew = SWITCHES.load(Relaxed) - before.0;
                    let ok =
                        RESETS.load(Relaxed) == before.1 + 1 && codes == [ASE_OK; 4] && grew > 10;
                    failures += usize::from(!ok);
                    println!(
                        "sync {i}: resets +{}, handler stop/dispose/create/start {codes:?}, \
                         switches +{grew} after{}",
                        RESETS.load(Relaxed) - before.1,
                        if ok { "" } else { "  FAIL" }
                    );
                } else if mode == "pause" {
                    SYNC_RESET.store(true, Relaxed);
                    PAUSE_AFTER_STOP.store(true, Relaxed);
                    PAUSED.store(false, Release);
                    RESUME.store(false, Release);
                    HANDLER_CODES.iter().for_each(|c| c.store(1, Relaxed));
                    poke_epoch(ep)?;
                    let t0 = Instant::now();
                    while !PAUSED.load(Acquire) && t0.elapsed().as_secs() < 3 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let paused = PAUSED.load(Acquire);
                    // The external stop, from another thread: it enters
                    // while the instance is idle and the handler pauses.
                    let drv = d.this() as usize;
                    let external = std::thread::spawn(move || {
                        let drv = drv as *mut c_void;
                        // The driver outlives this thread (inside the outer
                        // unsafe block).
                        let v = &**drv.cast::<*const IAsioVtbl<c_void>>();
                        let t = Instant::now();
                        let stop = (v.stop)(drv);
                        let took = t.elapsed().as_millis();
                        let at = SWITCHES.load(Relaxed);
                        std::thread::sleep(Duration::from_millis(300));
                        (stop, took, SWITCHES.load(Relaxed) - at)
                    });
                    std::thread::sleep(Duration::from_millis(150));
                    RESUME.store(true, Release);
                    let (stop, took, after) = external.join().map_err(|_| "external stop")?;
                    let codes = HANDLER_CODES.each_ref().map(|c| c.load(Relaxed));
                    let ok = paused && stop == ASE_OK && after == 0 && codes == [ASE_OK; 4];
                    failures += usize::from(!ok);
                    println!(
                        "pause {i}: handler paused {paused}, external stop {stop} in {took} ms, \
                         handler stop/dispose/create/start {codes:?}, switches after stop {after}{}",
                        if ok { "" } else { "  FAIL" }
                    );
                    SYNC_RESET.store(false, Relaxed);
                    PAUSE_AFTER_STOP.store(false, Relaxed);
                    let s = (v.start)(d.this());
                    if s != ASE_OK {
                        println!("restart refused ({s}): {}", d.error());
                        return Ok(5);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                } else if mode == "outlive" {
                    SYNC_RESET.store(true, Relaxed);
                    AFTER_REBUILD_MS.store(400, Relaxed);
                    HANDLER_RETURNED.store(false, Release);
                    poke_epoch(ep)?;
                    // The handler has rebuilt and started again, and still
                    // runs.
                    let t0 = Instant::now();
                    while RESETS.load(Relaxed) == before.1 && t0.elapsed().as_secs() < 3 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    std::thread::sleep(Duration::from_millis(150));
                    let still = !HANDLER_RETURNED.load(Acquire);
                    let t1 = Instant::now();
                    let stop = (v.stop)(d.this());
                    let returned = HANDLER_RETURNED.load(Acquire);
                    let took = t1.elapsed().as_millis();
                    let dispose = (v.dispose_buffers)(d.this());
                    let ok = still && stop == ASE_OK && returned && dispose == ASE_OK;
                    failures += usize::from(!ok);
                    println!(
                        "outlive {i}: handler in flight at stop {still}, stop {stop} in {took} ms, \
                         handler returned before stop did {returned}, dispose {dispose}{}",
                        if ok { "" } else { "  FAIL" }
                    );
                    SYNC_RESET.store(false, Relaxed);
                    AFTER_REBUILD_MS.store(0, Relaxed);
                    let mut infos = buffer_infos();
                    let r = (v.create_buffers)(d.this(), infos.as_mut_ptr(), 2, pref, &CALLBACKS);
                    set_bufs(&infos);
                    let s = (v.start)(d.this());
                    if r != ASE_OK || s != ASE_OK {
                        println!("restart refused ({r}, {s}): {}", d.error());
                        return Ok(5);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                } else {
                    // A slow handler; the main thread stops at a varying
                    // point: before the reset, while it is pending, while
                    // the handler runs.
                    SLOW_RESET_MS.store(300, Relaxed);
                    let delay = [0u64, 1, 20, 150][i % 4];
                    poke_epoch(ep)?;
                    std::thread::sleep(Duration::from_millis(delay));
                    let t0 = Instant::now();
                    let stop = (v.stop)(d.this());
                    let took = t0.elapsed().as_millis();
                    STOPPED.store(true, Release);
                    let dispose = (v.dispose_buffers)(d.this());
                    std::thread::sleep(Duration::from_millis(700));
                    let after = AFTER_STOP.load(Relaxed);
                    let ok = stop == ASE_OK && dispose == ASE_OK && after == 0;
                    failures += usize::from(!ok);
                    println!(
                        "race {i} (stop {delay} ms after the trigger): stop {stop} in {took} ms, \
                         dispose {dispose}, resets +{}, host calls after stop {after}{}",
                        RESETS.load(Relaxed) - before.1,
                        if ok { "" } else { "  FAIL" }
                    );
                    // Next round: a fresh stream.
                    STOPPED.store(false, Release);
                    AFTER_STOP.store(0, Relaxed);
                    SLOW_RESET_MS.store(0, Relaxed);
                    let mut infos = buffer_infos();
                    let r = (v.create_buffers)(d.this(), infos.as_mut_ptr(), 2, pref, &CALLBACKS);
                    set_bufs(&infos);
                    let s = (v.start)(d.this());
                    if r != ASE_OK || s != ASE_OK {
                        println!("restart refused ({r}, {s}): {}", d.error());
                        return Ok(5);
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            SYNC_RESET.store(false, Relaxed);
            (v.stop)(d.this());
            (v.dispose_buffers)(d.this());
            PLAY.store(null_mut(), Release);
            drop(play);
        }
        println!("reset test {mode}: {failures} failed of {count}");
        Ok(i32::from(failures > 0) * 6)
    }
}

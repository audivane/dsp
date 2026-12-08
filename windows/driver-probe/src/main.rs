//! driver-probe: test tool for the Audivane DSP Windows driver.
//!
//!   driver-probe state                      print the driver state once
//!   driver-probe watch [--seconds N] [--interval-ms M] [--no-attach]
//!                                           attach and print every change
//!   driver-probe open [--as USER]           open the control device and report
//!                                           (--as: password in AV_PROBE_PASSWORD)
//!   driver-probe selftest                   contract error paths
//!   driver-probe endpoints                  list render endpoints
//!   driver-probe spam [--seconds N] [--churn]
//!                                           attach again and again, checking
//!                                           state invariants (--churn: also
//!                                           close and reopen the handle)
//!   driver-probe jackrace [--iterations N] [--attach-us A] [--close-us C]
//!                                           race ATTACH against closing the
//!                                           handle, then check the jack
//!                                           unplugs after the grace period
//!                                           and stays plugged while attached
//!   driver-probe endpoints                  list render endpoints
//!   driver-probe play [--exclusive] [--rate R] [--bits B] [--seconds S] [--device NAME]
//!                     [--pause-every MS [--pause-ms MS]]
//!                                           fails on no progress or a position step back
//!   driver-probe set-format --rate R [--bits B] [--device NAME]
//!   driver-probe pace [--seconds S] [--period-ms P] [--ppm X] [--target-us T] [--endpoint N]
//!                     [--wav FILE] [--in-flight-ms M] [--stall-at S --stall-ms MS] [--quiet]
//!                                           act as the daemon: paced EXCHANGE on a QPC clock
//!   driver-probe gen-wav FILE [--rate R] [--bits B] [--seconds S]
//!                                           write deterministic noise
//!   driver-probe compare SOURCE CAPTURE     find SOURCE in CAPTURE, compare bit for bit
//!   driver-probe play --file FILE ...       play a WAV file in its own format
//!
//!   driver-probe volume [--endpoint N] [--keys]
//!                                           attach and check the volume and mute
//!                                           nodes through IAudioEndpointVolume
//!                                           (--keys: the media keys too, on the
//!                                           interactive desktop)
//!   driver-probe set-volume [--level SCALAR] [--mute 0|1] [--endpoint N]
//!
//! Bits: f32 (default), 16, 24, 24in32, 32. The device is the driver's
//! "Audivane DSP" endpoint, or "Audivane Direct" with --endpoint 1 (found by
//! their KS filter interfaces, since Windows gives both the same friendly
//! name), unless --device NAME picks another by friendly name.

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod contract;
#[cfg(windows)]
mod control;
#[cfg(windows)]
mod pace;
#[cfg(windows)]
mod volume;
#[cfg(windows)]
mod wav;

#[cfg(not(windows))]
fn main() {
    eprintln!("driver-probe runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match app::run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(windows)]
mod app {
    use std::io;
    use std::mem::size_of;
    use std::time::{Duration, Instant};

    use crate::audio::{self, PlayOptions, SampleKind};
    use crate::contract::{
        self, AttachIn, Clock, EndpointState, ExchangeIn, ExchangeOut, Header, SetClockIn, State,
    };
    use crate::control::{Control, Event, Impersonation, current_user, process_name};
    use crate::pace::{PaceOptions, pace};
    use crate::volume::{VolumeOptions, set_volume, volume};
    use crate::wav;

    type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

    struct Args<'a> {
        rest: &'a [String],
    }

    impl<'a> Args<'a> {
        fn flag(&self, name: &str) -> bool {
            self.rest.iter().any(|a| a == name)
        }

        fn value(&self, name: &str) -> Option<&'a str> {
            let i = self.rest.iter().position(|a| a == name)?;
            self.rest.get(i + 1).map(|s| s.as_str())
        }

        fn parse<T: std::str::FromStr>(&self, name: &str, default: T) -> AnyResult<T> {
            match self.value(name) {
                None => Ok(default),
                Some(v) => v
                    .parse()
                    .map_err(|_| format!("bad value for {name}: {v}").into()),
            }
        }

        fn kind(&self) -> AnyResult<SampleKind> {
            let v = self.value("--bits").unwrap_or("f32");
            SampleKind::parse(v)
                .ok_or_else(|| format!("bad --bits {v}: use f32, 16, 24, 24in32 or 32").into())
        }

        /// --endpoint N: the endpoint's index (0 "Audivane DSP", 1 "Audivane Direct").
        fn endpoint(&self) -> AnyResult<usize> {
            let i: usize = self.parse("--endpoint", 0)?;
            if i >= contract::MAX_ENDPOINTS {
                return Err(format!("bad --endpoint {i}").into());
            }
            Ok(i)
        }

        /// --device NAME, else the name of --endpoint N.
        fn device(&self) -> &'a str {
            self.value("--device")
                .unwrap_or_else(|| contract::ENDPOINT_NAMES[self.endpoint().unwrap_or(0)])
        }
    }

    pub fn run(argv: &[String]) -> AnyResult<i32> {
        let Some(cmd) = argv.first() else {
            usage();
            return Ok(2);
        };
        let args = Args { rest: &argv[1..] };
        match cmd.as_str() {
            "state" => {
                let state = Control::open()?.get_state()?;
                print_state(&state);
                Ok(0)
            }
            "watch" => watch(&args),
            "open" => {
                // --as USER: open as that local account; the password comes
                // from the AV_PROBE_PASSWORD environment variable.
                let _guard = match args.value("--as") {
                    None => None,
                    Some(user) => {
                        let password = std::env::var("AV_PROBE_PASSWORD")
                            .map_err(|_| "open --as needs AV_PROBE_PASSWORD")?;
                        Some(Impersonation::logon(user, &password)?)
                    }
                };
                Ok(open())
            }
            "selftest" => selftest(),
            "spam" => spam(&args),
            "jackrace" => jackrace(&args),
            "endpoints" => {
                audio::com_init()?;
                for e in audio::endpoints(true)? {
                    println!(
                        "{:<12} {:<40} {}{}",
                        audio::state_name(e.state),
                        e.name,
                        e.id,
                        audio::reference(&e)
                            .map(|r| format!("  [{r}]"))
                            .unwrap_or_default()
                    );
                }
                Ok(0)
            }
            "play" => {
                audio::com_init()?;
                let endpoint = audio::find_endpoint(args.device())?;
                let file = args.value("--file").map(wav::read).transpose()?;
                let (rate, kind) = match &file {
                    Some(w) => (
                        w.format.rate,
                        SampleKind::of_wav(&w.format).ok_or_else(|| {
                            format!("unsupported file format {}", w.format.describe())
                        })?,
                    ),
                    None => (args.parse("--rate", 48_000)?, args.kind()?),
                };
                let opts = PlayOptions {
                    file,
                    exclusive: args.flag("--exclusive"),
                    rate,
                    kind,
                    seconds: args.parse("--seconds", 5.0)?,
                    frequency: args.parse("--freq", 1000.0)?,
                    pause_every_ms: args
                        .value("--pause-every")
                        .map(|v| v.parse::<u64>())
                        .transpose()
                        .map_err(|_| "bad value for --pause-every")?,
                    pause_ms: args.parse("--pause-ms", 200)?,
                };
                println!(
                    "play: endpoint {:?} ({})",
                    endpoint.name,
                    audio::state_name(endpoint.state)
                );
                audio::play(&endpoint, &opts)?;
                Ok(0)
            }
            "set-format" => {
                audio::com_init()?;
                let endpoint = audio::find_endpoint(args.device())?;
                let rate: u32 = args.parse("--rate", 0)?;
                if rate == 0 {
                    return Err("set-format needs --rate".into());
                }
                let kind = args.kind()?;
                audio::set_device_format(&endpoint, rate, kind)?;
                println!("set-format: {:?} now {} Hz {:?}", endpoint.name, rate, kind);
                Ok(0)
            }
            "volume" => volume(&VolumeOptions {
                device: args.device(),
                index: args.endpoint()?,
                keys: args.flag("--keys"),
            }),
            "set-volume" => {
                let level = args
                    .value("--level")
                    .map(|v| v.parse::<f32>())
                    .transpose()
                    .map_err(|_| "bad value for --level")?;
                let mute = args
                    .value("--mute")
                    .map(|v| v.parse::<u8>().map(|m| m != 0))
                    .transpose()
                    .map_err(|_| "bad value for --mute")?;
                set_volume(args.device(), level, mute)
            }
            "pace" => {
                let opts = PaceOptions {
                    seconds: args.parse("--seconds", 10.0)?,
                    period_ms: args.parse("--period-ms", 10)?,
                    ppm: args.parse("--ppm", 0.0)?,
                    target_us: args.parse("--target-us", 2 * 10_000 + 2_000)?,
                    endpoint: args.endpoint()?,
                    wav: args.value("--wav").map(str::to_string),
                    in_flight_ms: args.parse("--in-flight-ms", 0)?,
                    stall_at: args
                        .value("--stall-at")
                        .map(|v| v.parse::<f64>())
                        .transpose()
                        .map_err(|_| "bad value for --stall-at")?,
                    stall_ms: args.parse("--stall-ms", 500)?,
                    quiet: args.flag("--quiet"),
                };
                if opts.endpoint >= contract::MAX_ENDPOINTS {
                    return Err("--endpoint is 0 or 1".into());
                }
                pace(&opts)
            }
            "gen-wav" => {
                let path = args.rest.first().ok_or("gen-wav needs a file name")?;
                let kind = args.kind()?;
                let (container_bits, valid_bits, float) = match kind {
                    SampleKind::F32 => (32, 32, true),
                    SampleKind::I16 => (16, 16, false),
                    SampleKind::I24 => (24, 24, false),
                    SampleKind::I24In32 => (32, 24, false),
                    SampleKind::I32 => (32, 32, false),
                };
                let format = wav::WavFormat {
                    rate: args.parse("--rate", 48_000)?,
                    channels: 2,
                    container_bits,
                    valid_bits,
                    float,
                };
                let seconds: f64 = args.parse("--seconds", 10.0)?;
                let frames = (seconds * format.rate as f64) as usize;
                wav::write(path, &wav::generate(format, frames))?;
                println!("gen-wav: {path}: {frames} frames, {}", format.describe());
                Ok(0)
            }
            "compare" => {
                let (Some(a), Some(b)) = (args.rest.first(), args.rest.get(1)) else {
                    return Err("compare needs SOURCE and CAPTURE".into());
                };
                let source = wav::read(a)?;
                let capture = wav::read(b)?;
                println!(
                    "compare: source {} frames ({}), capture {} frames ({})",
                    source.frames(),
                    source.format.describe(),
                    capture.frames(),
                    capture.format.describe()
                );
                let r = wav::compare(&source, &capture);
                let Some(offset) = r.offset else {
                    println!("compare: FAIL, the source's first frame is not in the capture");
                    return Ok(1);
                };
                println!(
                    "compare: source starts at capture frame {offset}; {} frames compared, {} differ{}",
                    r.compared,
                    r.mismatches,
                    r.first_mismatch
                        .map(|i| format!(" (first at source frame {i})"))
                        .unwrap_or_default()
                );
                let pass = r.mismatches == 0 && r.compared == source.frames();
                println!("compare: {}", if pass { "PASS, bit-exact" } else { "FAIL" });
                Ok(if pass { 0 } else { 1 })
            }
            "-h" | "--help" | "help" => {
                usage();
                Ok(0)
            }
            other => {
                eprintln!("unknown command {other:?}");
                usage();
                Ok(2)
            }
        }
    }

    fn usage() {
        eprintln!(
            "usage: driver-probe <command>\n\
             \x20 state | watch [--seconds N] [--interval-ms M] [--no-attach] | open [--as USER] | selftest\n\
             \x20 spam [--seconds N] [--churn] | jackrace [--iterations N] [--attach-us A] [--close-us C]\n\
             \x20 endpoints\n\
             \x20 play [--exclusive] [--rate R] [--bits f32|16|24|24in32|32] [--seconds S] [--freq F] [--device NAME]\n\
             \x20      [--pause-every MS [--pause-ms MS]]\n\
             \x20 set-format --rate R [--bits B] [--device NAME]\n\
             \x20 pace [--seconds S] [--period-ms P] [--ppm X] [--target-us T] [--endpoint N] [--wav FILE]\n\
             \x20      [--in-flight-ms M] [--stall-at S --stall-ms MS] [--quiet]\n\
             \x20 gen-wav FILE [--rate R] [--bits B] [--seconds S] | compare SOURCE CAPTURE\n\
             \x20 play --file FILE [--exclusive] [--device NAME]\n\
             \x20 volume [--endpoint N] [--keys] | set-volume [--level SCALAR] [--mute 0|1] [--endpoint N]\n\
             --endpoint N (0 DSP, 1 Direct) also picks the device for play and set-format."
        );
    }

    fn timestamp(start: Instant) -> String {
        format!("{:8.3}", start.elapsed().as_secs_f64())
    }

    fn print_state(s: &State) {
        println!(
            "seq {} flags 0x{:x}{} endpoints {}",
            s.sequence,
            s.flags,
            if s.flags & contract::STATE_ATTACHED != 0 {
                " (attached)"
            } else {
                ""
            },
            s.endpoint_count
        );
        for (i, e) in s
            .endpoints
            .iter()
            .take(s.endpoint_count as usize)
            .enumerate()
        {
            println!("  [{i}] {}", describe_endpoint(e));
            println!("      {}", describe_counters(e));
        }
    }

    fn describe_endpoint(e: &EndpointState) -> String {
        let format = if e.format.sample_rate == 0 {
            "no format".to_string()
        } else {
            e.format.describe()
        };
        let opener = if e.opener_pid == 0 {
            String::new()
        } else {
            format!(" opener {} ({})", e.opener_pid, process_name(e.opener_pid))
        };
        format!(
            "gen {} stream {} clock {}{} jack {} | {} | packets {}x{} B | vol {:.2} dB{}{}",
            e.generation,
            contract::stream_state_name(e.stream_state),
            if e.clock_mode == contract::CLOCK_FREE_RUN {
                "free-run"
            } else {
                "daemon"
            },
            if e.flags & contract::EP_PRIMING != 0 {
                " (priming)"
            } else if e.flags & contract::EP_PACED != 0 {
                " (paced)"
            } else {
                ""
            },
            if e.jack_present != 0 {
                "present"
            } else {
                "unplugged"
            },
            format,
            e.packet_count,
            e.packet_size,
            e.volume_level as f64 / 65536.0,
            if e.mute != 0 { " muted" } else { "" },
            opener
        )
    }

    fn describe_counters(e: &EndpointState) -> String {
        format!(
            "completed {} (notify failures {}) pos {} frames | SetRenderPacket {} (late {}, ahead {}, eos {}) last flags 0x{:x} | timer glitches {}\n      \
             fifo {}/{} (cap {}) consumed {} | exchanges {} underruns {} late packets {} watchdog {}",
            e.packets_completed,
            e.notify_failures,
            e.position_frames,
            e.render_packet_calls,
            e.render_packet_late,
            e.render_packet_ahead,
            e.eos_count,
            e.last_render_flags,
            e.timer_glitches,
            e.fifo_frames,
            e.target_frames,
            e.fifo_capacity,
            e.frames_consumed,
            e.exchanges,
            e.underruns,
            e.late_packets,
            e.watchdog_trips
        )
    }

    /// The fields whose change the driver signals (everything but counters).
    fn reported(e: &EndpointState) -> impl PartialEq {
        (
            e.generation,
            e.stream_state,
            e.clock_mode,
            e.jack_present,
            e.opener_pid,
            e.packet_count,
            e.packet_size,
            e.volume_level,
            e.mute,
            e.format,
        )
    }

    fn watch(args: &Args) -> AnyResult<i32> {
        let seconds: f64 = args.parse("--seconds", 0.0)?;
        let interval_ms: u32 = args.parse("--interval-ms", 1000)?;
        let attach = !args.flag("--no-attach");
        let control = Control::open()?;
        let event = Event::new()?;
        if attach {
            let out = control.attach(&event)?;
            println!(
                "attached: driver reports {} endpoint(s)",
                out.endpoint_count
            );
        }
        let start = Instant::now();
        let mut last = control.get_state()?;
        println!("{} initial", timestamp(start));
        print_state(&last);

        let mut events = 0u64;
        let mut spurious = 0u64;
        loop {
            if seconds > 0.0 && start.elapsed() >= Duration::from_secs_f64(seconds) {
                break;
            }
            let signalled = attach && event.wait(interval_ms)?;
            if !attach {
                std::thread::sleep(Duration::from_millis(interval_ms as u64));
            }
            let now = control.get_state()?;
            let n = now.endpoint_count as usize;
            let changed: Vec<usize> = (0..n)
                .filter(|&i| reported(&now.endpoints[i]) != reported(&last.endpoints[i]))
                .collect();
            if signalled {
                events += 1;
                if changed.is_empty() && now.flags == last.flags {
                    spurious += 1;
                }
            }
            if !changed.is_empty() || now.flags != last.flags {
                println!(
                    "{} {} seq {} -> {}",
                    timestamp(start),
                    if signalled {
                        "EVENT"
                    } else {
                        "POLL (no event)"
                    },
                    last.sequence,
                    now.sequence
                );
                for i in changed {
                    println!("  [{i}] {}", describe_endpoint(&now.endpoints[i]));
                }
            }
            for i in 0..n {
                let e = &now.endpoints[i];
                if e.stream_state == contract::STREAM_RUN
                    || e.packets_completed != last.endpoints[i].packets_completed
                {
                    println!("{}   [{i}] {}", timestamp(start), describe_counters(e));
                }
            }
            last = now;
        }
        println!("watch: {events} events, {spurious} without a visible change");
        Ok(0)
    }

    fn open() -> i32 {
        let user = current_user();
        match Control::open() {
            Ok(_) => {
                println!("open as {user}: OK");
                0
            }
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(-1);
                println!("open as {user}: failed, error {code}: {e}");
                // Exit with the Win32 error so scripts can tell access
                // denied (5) from busy (170) or missing (2).
                if code > 0 { code } else { 1 }
            }
        }
    }

    fn expect_err(name: &str, result: io::Result<impl Sized>, want: i32, failures: &mut u32) {
        match result {
            Ok(_) => {
                println!("FAIL {name}: succeeded, expected error {want}");
                *failures += 1;
            }
            Err(e) if e.raw_os_error() == Some(want) => println!("ok   {name}: error {want}"),
            Err(e) => {
                println!("FAIL {name}: {e} (expected error {want})");
                *failures += 1;
            }
        }
    }

    fn check(name: &str, ok: bool, detail: String, failures: &mut u32) {
        if ok {
            println!("ok   {name}: {detail}");
        } else {
            println!("FAIL {name}: {detail}");
            *failures += 1;
        }
    }

    fn selftest() -> AnyResult<i32> {
        const ERROR_INVALID_FUNCTION: i32 = 1;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        const ERROR_BUSY: i32 = 170;
        const ERROR_REVISION_MISMATCH: i32 = 1306;
        const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
        const ERROR_INVALID_HANDLE: i32 = 6;
        let mut failures = 0u32;

        let control = Control::open()?;
        expect_err("second open", Control::open(), ERROR_BUSY, &mut failures);

        let state = control.get_state()?;
        check(
            "get_state",
            state.endpoint_count as usize == contract::MAX_ENDPOINTS
                && state.flags & contract::STATE_ATTACHED == 0
                && state.flags & contract::STATE_READY != 0,
            format!(
                "{} endpoint(s), flags 0x{:x}",
                state.endpoint_count, state.flags
            ),
            &mut failures,
        );
        check(
            "unattached jack",
            jacks(&state) == 0,
            format!("jack_present {}", jacks(&state)),
            &mut failures,
        );

        let bad = Header {
            size: size_of::<Header>() as u32,
            version: 99,
        };
        expect_err(
            "get_state bad version",
            control.get_state_raw(&bad),
            ERROR_REVISION_MISMATCH,
            &mut failures,
        );
        let oversized = Header {
            size: size_of::<Header>() as u32 + 64,
            version: contract::CONTRACT_VERSION,
        };
        expect_err(
            "get_state size beyond input",
            control.get_state_raw(&oversized),
            ERROR_INVALID_PARAMETER,
            &mut failures,
        );
        let short = [0u8; 4];
        let mut out = State::default();
        expect_err(
            "get_state short input",
            control.ioctl(
                contract::IOCTL_GET_STATE,
                &short,
                crate::control::as_bytes_mut(&mut out),
            ),
            ERROR_INSUFFICIENT_BUFFER,
            &mut failures,
        );
        let mut small = [0u8; 16];
        let header = Header {
            size: size_of::<Header>() as u32,
            version: contract::CONTRACT_VERSION,
        };
        let small_result = control.ioctl(
            contract::IOCTL_GET_STATE,
            crate::control::as_bytes(&header),
            &mut small,
        );
        match small_result {
            Err(e) if e.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER) => {
                println!("ok   get_state small output: error {ERROR_INSUFFICIENT_BUFFER}")
            }
            other => {
                println!("FAIL get_state small output: {other:?}");
                failures += 1;
            }
        }
        expect_err(
            "unknown ioctl",
            control.ioctl(
                contract::IOCTL_GET_STATE + 0x10 * 4,
                crate::control::as_bytes(&header),
                &mut small,
            ),
            ERROR_INVALID_FUNCTION,
            &mut failures,
        );

        let null_event = AttachIn {
            size: size_of::<AttachIn>() as u32,
            version: contract::CONTRACT_VERSION,
            state_event: 0,
            ready_event: 0,
        };
        expect_err(
            "attach null event",
            control.attach_raw(&null_event),
            ERROR_INVALID_PARAMETER,
            &mut failures,
        );
        let mut bogus = null_event;
        bogus.state_event = 0x7FF0;
        expect_err(
            "attach bogus handle",
            control.attach_raw(&bogus),
            ERROR_INVALID_HANDLE,
            &mut failures,
        );
        let mut wrong_version = null_event;
        wrong_version.version = contract::CONTRACT_VERSION + 1;
        expect_err(
            "attach bad version",
            control.attach_raw(&wrong_version),
            ERROR_REVISION_MISMATCH,
            &mut failures,
        );

        // SET_CLOCK and EXCHANGE are for the owner only.
        const ERROR_BAD_COMMAND: i32 = 22;
        let paced = |target_us: u32, mode: u32| SetClockIn {
            size: size_of::<SetClockIn>() as u32,
            version: contract::CONTRACT_VERSION,
            endpoints: [Clock { mode, target_us }; contract::MAX_ENDPOINTS],
            period_us: 0,
            reserved: 0,
        };
        let exchange_in = |flags: u32| {
            let mut x = ExchangeIn {
                size: size_of::<ExchangeIn>() as u32,
                version: contract::CONTRACT_VERSION,
                ..ExchangeIn::default()
            };
            for e in &mut x.endpoints {
                e.flags = flags;
                e.max_frames = 480;
            }
            x
        };
        let mut xbuf = vec![0u8; 1 << 16];
        expect_err(
            "set_clock unattached",
            control.set_clock(&paced(0, contract::CLOCK_DAEMON_PACED)),
            ERROR_BAD_COMMAND,
            &mut failures,
        );
        expect_err(
            "exchange unattached",
            control.exchange(&exchange_in(contract::EXCHANGE_KEEP), &mut xbuf),
            ERROR_BAD_COMMAND,
            &mut failures,
        );

        let event = Event::new()?;
        match control.attach(&event) {
            Ok(out) => println!("ok   attach: {} endpoint(s)", out.endpoint_count),
            Err(e) => {
                println!("FAIL attach: {e}");
                failures += 1;
            }
        }
        check(
            "attach signals",
            event.wait(1000)?,
            "state event set".into(),
            &mut failures,
        );
        let state = control.get_state()?;
        check(
            "attached state",
            state.flags & contract::STATE_ATTACHED != 0 && jacks(&state) == 1,
            format!("flags 0x{:x}, jack {}", state.flags, jacks(&state)),
            &mut failures,
        );
        let event2 = Event::new()?;
        expect_err(
            "double attach",
            control.attach(&event2),
            ERROR_BUSY,
            &mut failures,
        );

        expect_err(
            "set_clock bad mode",
            control.set_clock(&paced(0, 7)),
            ERROR_INVALID_PARAMETER,
            &mut failures,
        );
        expect_err(
            "set_clock target too large",
            control.set_clock(&paced(
                contract::MAX_TARGET_US + 1,
                contract::CLOCK_DAEMON_PACED,
            )),
            ERROR_INVALID_PARAMETER,
            &mut failures,
        );
        expect_err(
            "exchange unknown flag",
            control.exchange(&exchange_in(0x100), &mut xbuf),
            ERROR_INVALID_PARAMETER,
            &mut failures,
        );
        let mut tiny = [0u8; 16];
        expect_err(
            "exchange small output",
            control.exchange(&exchange_in(contract::EXCHANGE_KEEP), &mut tiny),
            ERROR_INSUFFICIENT_BUFFER,
            &mut failures,
        );
        let mut x = exchange_in(contract::EXCHANGE_KEEP);
        x.version = contract::CONTRACT_VERSION + 1;
        expect_err(
            "exchange bad version",
            control.exchange(&x, &mut xbuf),
            ERROR_REVISION_MISMATCH,
            &mut failures,
        );
        match control.set_clock(&paced(0, contract::CLOCK_DAEMON_PACED)) {
            Ok(()) => println!("ok   set_clock paced"),
            Err(e) => {
                println!("FAIL set_clock paced: {e}");
                failures += 1;
            }
        }
        let state = control.get_state()?;
        check(
            "clock mode reported",
            clocks(&state) == contract::CLOCK_DAEMON_PACED,
            format!("clock_mode {}", clocks(&state)),
            &mut failures,
        );
        let mut x = exchange_in(contract::EXCHANGE_KEEP);
        for (e, s) in x.endpoints.iter_mut().zip(&state.endpoints) {
            e.generation = s.generation;
        }
        match control.exchange(&x, &mut xbuf) {
            Ok((reply, used)) => check(
                "exchange",
                reply.endpoints.iter().zip(&state.endpoints).all(|(r, s)| {
                    r.generation == s.generation
                        && (r.flags & contract::EP_STREAM != 0 || r.frames == 0)
                }) && used >= size_of::<ExchangeOut>(),
                reply
                    .endpoints
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        format!(
                            "[{i}] gen {} flags 0x{:x} frames {}",
                            r.generation, r.flags, r.frames
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
                    + &format!(", used {used}"),
                &mut failures,
            ),
            Err(e) => {
                println!("FAIL exchange: {e}");
                failures += 1;
            }
        }

        drop(control);
        // The 5 s grace period: the jack stays present until it expires.
        let control = Control::open()?;
        let state = control.get_state()?;
        check(
            "detached, in grace",
            state.flags & contract::STATE_ATTACHED == 0 && jacks(&state) == 1,
            format!("flags 0x{:x}, jack {}", state.flags, jacks(&state)),
            &mut failures,
        );
        check(
            "detach resets the clock",
            clocks(&state) == contract::CLOCK_FREE_RUN,
            format!("clock_mode {}", clocks(&state)),
            &mut failures,
        );
        std::thread::sleep(Duration::from_millis(contract::GRACE_MS as u64 + 1000));
        let state = control.get_state()?;
        check(
            "grace expired",
            jacks(&state) == 0,
            format!("jack {}", jacks(&state)),
            &mut failures,
        );
        drop(control);

        println!(
            "selftest: {}",
            if failures == 0 {
                "PASS".to_string()
            } else {
                format!("{failures} failure(s)")
            }
        );
        Ok(if failures == 0 { 0 } else { 1 })
    }

    /// The jack state if every endpoint in use agrees, else u32::MAX.
    fn jacks(s: &State) -> u32 {
        let n = (s.endpoint_count as usize).clamp(1, contract::MAX_ENDPOINTS);
        let first = s.endpoints[0].jack_present;
        if s.endpoints[..n].iter().all(|e| e.jack_present == first) {
            first
        } else {
            u32::MAX
        }
    }

    /// The clock mode if every endpoint in use agrees, else u32::MAX.
    fn clocks(s: &State) -> u32 {
        let n = (s.endpoint_count as usize).clamp(1, contract::MAX_ENDPOINTS);
        let first = s.endpoints[0].clock_mode;
        if s.endpoints[..n].iter().all(|e| e.clock_mode == first) {
            first
        } else {
            u32::MAX
        }
    }

    /// The invariants GET_STATE must satisfy: an owner implies ready and a
    /// present jack; not ready implies no owner and an unplugged jack.
    fn invariant_violation(s: &State) -> Option<String> {
        let attached = s.flags & contract::STATE_ATTACHED != 0;
        let ready = s.flags & contract::STATE_READY != 0;
        let jack = jacks(s);
        if attached && (!ready || jack != 1) {
            return Some(format!(
                "attached but ready {ready} jack {jack} (seq {})",
                s.sequence
            ));
        }
        if !ready && (attached || jack != 0) {
            return Some(format!(
                "not ready but attached {attached} jack {jack} (seq {})",
                s.sequence
            ));
        }
        None
    }

    fn jack_of(control: &Control) -> io::Result<(u32, bool)> {
        let s = control.get_state()?;
        Ok((jacks(&s), s.flags & contract::STATE_ATTACHED != 0))
    }

    /// Busy-waits `us` microseconds, to place two threads' calls closely.
    fn spin_us(us: u64) {
        let until = Instant::now() + Duration::from_micros(us);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
    }

    /// ATTACH on one thread while another closes the handle, then checks
    /// the jack: plugged while a later owner holds it past the grace period,
    /// and unplugged no sooner than the grace period after the last close
    /// (and not left plugged).
    fn jackrace(args: &Args) -> AnyResult<i32> {
        use crate::control::{attach_on, close_raw};
        use std::sync::{Arc, Barrier};

        let iterations: u32 = args.parse("--iterations", 20)?;
        // Random delays before ATTACH and before the close, in microseconds.
        let attach_us: u64 = args.parse("--attach-us", 60)?;
        let close_us: u64 = args.parse("--close-us", 200)?;
        let grace = Duration::from_millis(contract::GRACE_MS as u64);
        let start = Instant::now();
        let mut seed =
            start.elapsed().as_nanos() as u64 ^ 0xA076_1D64_78BD_642F ^ std::process::id() as u64;
        let mut random = |max: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % max.max(1)
        };
        let mut failures = 0u32;
        let mut won = 0u32;
        let mut lost = std::collections::BTreeMap::<i32, u32>::new();

        for i in 0..iterations {
            // 1. The race: ATTACH starts, the handle closes around it.
            let control = Control::open()?;
            let event = Event::new()?;
            let handle = control.into_raw() as usize;
            let event_raw = event.raw() as usize;
            let barrier = Arc::new(Barrier::new(2));
            let attach_delay = random(attach_us);
            let close_delay = random(close_us);
            let b = Arc::clone(&barrier);
            let attacher = std::thread::spawn(move || {
                b.wait();
                spin_us(attach_delay);
                attach_on(handle as _, event_raw as _)
                    .map(|_| ())
                    .map_err(|e| e.raw_os_error().unwrap_or(-1))
            });
            barrier.wait();
            spin_us(close_delay);
            close_raw(handle as _);
            let mut closed_at = Instant::now();
            let attach = attacher.join().map_err(|_| "attach thread panicked")?;
            drop(event);
            let mut plugged_by_us = attach.is_ok();
            match attach {
                Ok(()) => won += 1,
                Err(code) => *lost.entry(code).or_default() += 1,
            }

            // 2. Every other iteration: a new owner within the grace period
            //    must keep the jack plugged past it.
            let reattach = i % 2 == 1;
            if reattach {
                let owner = Control::open()?;
                let owner_event = Event::new()?;
                owner.attach(&owner_event)?;
                let held = Instant::now();
                while held.elapsed() < grace + Duration::from_millis(1500) {
                    let (jack, attached) = jack_of(&owner)?;
                    if jack != 1 || !attached {
                        failures += 1;
                        println!(
                            "{} [{i}] FAIL attached owner sees jack {jack} attached {attached} after {:.2} s",
                            timestamp(start),
                            held.elapsed().as_secs_f64()
                        );
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                drop(owner);
                closed_at = Instant::now();
                plugged_by_us = true;
            }

            // 3. Unattached watcher: the jack unplugs, not before the grace
            //    period since the last owner left, and not much after it.
            let watcher = Control::open()?;
            let unplugged = loop {
                let (jack, attached) = jack_of(&watcher)?;
                if attached {
                    failures += 1;
                    println!(
                        "{} [{i}] FAIL an owner is attached with no client",
                        timestamp(start)
                    );
                    break None;
                }
                if jack == 0 {
                    break Some(closed_at.elapsed());
                }
                if closed_at.elapsed() > grace + Duration::from_millis(2000) {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            drop(watcher);
            match unplugged {
                None => {
                    failures += 1;
                    println!(
                        "{} [{i}] FAIL jack still plugged {:.2} s after the last owner left",
                        timestamp(start),
                        closed_at.elapsed().as_secs_f64()
                    );
                }
                Some(after) if plugged_by_us && after + Duration::from_millis(100) < grace => {
                    failures += 1;
                    println!(
                        "{} [{i}] FAIL unplugged after {:.2} s, before the grace period",
                        timestamp(start),
                        after.as_secs_f64()
                    );
                }
                Some(after) => println!(
                    "{} [{i}] attach {} (delays {attach_delay}/{close_delay} us){} -> unplugged after {:.2} s",
                    timestamp(start),
                    match attach {
                        Ok(()) => "won".to_string(),
                        Err(code) => format!("lost ({code})"),
                    },
                    if reattach { ", reattached" } else { "" },
                    after.as_secs_f64()
                ),
            }
        }
        println!(
            "jackrace: {iterations} iterations, attach won {won}, lost {lost:?}, failures {failures}"
        );
        Ok(if failures == 0 { 0 } else { 1 })
    }

    #[derive(Default, Debug)]
    struct SpamStats {
        opens: u64,
        open_absent: u64,
        open_busy: u64,
        attaches: u64,
        attach_not_ready: u64,
        removed: u64,
        forced_detaches: u64,
        states: u64,
        violations: u64,
        other_errors: u64,
    }

    fn spam(args: &Args) -> AnyResult<i32> {
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        const ERROR_NOT_READY: i32 = 21;
        const ERROR_BUSY: i32 = 170;
        const ERROR_DEVICE_REMOVED: i32 = 1617;
        // An open that races a disable or removal (see the client contract).
        const ERROR_NO_SUCH_DEVICE: i32 = 433;
        let seconds: f64 = args.parse("--seconds", 30.0)?;
        let churn = args.flag("--churn");
        let start = Instant::now();
        let deadline = start + Duration::from_secs_f64(seconds);
        let mut seed =
            start.elapsed().as_nanos() as u64 ^ 0x9E37_79B9_7F4A_7C15 ^ std::process::id() as u64;
        let mut random_ms = |max: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % max.max(1)
        };
        let mut st = SpamStats::default();

        while Instant::now() < deadline {
            let control = match Control::open() {
                Ok(c) => c,
                Err(e) => {
                    match e.raw_os_error() {
                        Some(ERROR_FILE_NOT_FOUND | ERROR_NO_SUCH_DEVICE) => st.open_absent += 1,
                        Some(ERROR_BUSY) => st.open_busy += 1,
                        _ => {
                            st.other_errors += 1;
                            println!("{} open: {e}", timestamp(start));
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            st.opens += 1;
            let event = Event::new()?;
            let hold_until = if churn {
                Instant::now() + Duration::from_millis(random_ms(60))
            } else {
                deadline
            };
            let mut attached = false;
            while Instant::now() < hold_until.min(deadline) {
                if !attached {
                    match control.attach(&event) {
                        Ok(_) => {
                            attached = true;
                            st.attaches += 1;
                        }
                        Err(e) => match e.raw_os_error() {
                            Some(ERROR_NOT_READY) => {
                                st.attach_not_ready += 1;
                                std::thread::sleep(Duration::from_millis(2));
                                continue;
                            }
                            Some(ERROR_DEVICE_REMOVED) => {
                                st.removed += 1;
                                break;
                            }
                            _ => {
                                st.other_errors += 1;
                                println!("{} attach: {e}", timestamp(start));
                                break;
                            }
                        },
                    }
                }
                match control.get_state() {
                    Ok(s) => {
                        st.states += 1;
                        if let Some(v) = invariant_violation(&s) {
                            st.violations += 1;
                            println!("{} VIOLATION {v}", timestamp(start));
                        }
                        if attached && s.flags & contract::STATE_ATTACHED == 0 {
                            st.forced_detaches += 1;
                            attached = false;
                        }
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_DEVICE_REMOVED) => {
                        st.removed += 1;
                        break;
                    }
                    Err(e) => {
                        st.other_errors += 1;
                        println!("{} get_state: {e}", timestamp(start));
                        break;
                    }
                }
                event.wait(random_ms(8) as u32)?;
            }
            drop(control);
        }
        println!("spam: {st:?}");
        Ok(if st.violations == 0 && st.other_errors == 0 {
            0
        } else {
            1
        })
    }
}

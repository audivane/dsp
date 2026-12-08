//! Play WAV files to a DAC in WASAPI exclusive mode and check that the
//! bytes handed to WASAPI are the file's samples, bit for bit.
//!
//! ```text
//! play_wav list
//! play_wav probe [DEVICE]
//! play_wav gen OUT.wav --rate HZ --bits 16|24|32 [--seconds S]
//! play_wav play [--device DEVICE] [--format s32|s24|s24_3|s16] [--period FRAMES]
//!               [--repeat-for SECS] [--stall-every N --stall-ms MS] [--trace N]
//!               [--no-timer] FILE.wav...
//! play_wav wait-probe
//! ```
//!
//! `DEVICE` is an endpoint id or a unique friendly name (default: the
//! default output). `play` takes 16, 24 or 32-bit integer PCM, opens each
//! file at its own rate (a new file at another rate is a rate reopen),
//! hashes (SHA-256) the bytes it hands to WASAPI for the file's frames,
//! and compares them with the file's data chunk zero-padded to the wire
//! container (and with silent extra channels when the device opened
//! wider): equal means bit-perfect. `--repeat-for` loops a file and
//! checks every pass. `--stall-every` sleeps in the render callback to
//! provoke underruns (a test of the underrun count). `--trace` prints the
//! first N DAC readings. `gen` writes a stereo test signal at -20 dBFS
//! with low-level noise that exercises every bit. `wait-probe` measures
//! how long `WaitOnAddress` with a short timeout sleeps, with and without
//! the 1 ms timer and MMCSS.

#[cfg(not(windows))]
fn main() {
    eprintln!("play_wav runs on Windows only");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    app::main()
}

#[cfg(windows)]
mod app {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, bail};
    use audivane_io_wasapi::render::{self, Flow, RenderStats};
    use audivane_io_wasapi::wire::{self, candidate_formats};
    use audivane_io_wasapi::{
        DacReading, Mmcss, NegotiatedParams, TimerResolution, WasapiConfig, WasapiError,
        WasapiOutput, list_endpoints, qpc_now_ns,
    };
    use audivane_protocol::SampleFormat;
    use sha2::{Digest, Sha256};

    pub fn main() -> anyhow::Result<()> {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some("list") => list(),
            Some("probe") => probe(args.get(1).map(String::as_str)),
            Some("gen") => gen_wav(&args[1..]),
            Some("play") => play(&args[1..]),
            Some("wait-probe") => wait_probe(),
            _ => bail!(
                "usage: play_wav list | probe [DEVICE] | gen OUT --rate HZ --bits B [--seconds S] | play [options] FILE... | wait-probe"
            ),
        }
    }

    fn list() -> anyhow::Result<()> {
        for e in list_endpoints()? {
            println!(
                "{} {}\n    id: {}\n    adapter: {}",
                if e.default { "*" } else { " " },
                e.name,
                e.id,
                e.adapter.as_deref().unwrap_or("-")
            );
        }
        Ok(())
    }

    fn device_id(name: Option<&str>) -> anyhow::Result<String> {
        Ok(match name {
            Some(n) => audivane_io_wasapi::resolve(n)?.id,
            None => audivane_io_wasapi::default_endpoint()?.id,
        })
    }

    fn probe(name: Option<&str>) -> anyhow::Result<()> {
        let id = device_id(name)?;
        let rates = audivane_io_core::output_plan::probe_rates(
            audivane_protocol::ALLOWED_RATES,
            64,
            audivane_protocol::MAX_OUTPUT_RATE,
        );
        let t = Instant::now();
        let caps = audivane_io_wasapi::probe(&id, 2, &rates)?;
        println!(
            "probe of {} rates in {:.0} ms; channels {} (device {}..{}); rates {}..{} Hz",
            rates.len(),
            t.elapsed().as_secs_f64() * 1e3,
            caps.channels,
            caps.channels_min,
            caps.channels_max,
            caps.rate_min,
            caps.rate_max
        );
        for m in &caps.modes {
            println!("  {} channels:", m.channels);
            for r in &m.rates {
                let f: Vec<String> = r
                    .formats
                    .iter()
                    .map(|f| format!("{}({})", f.format.name(), f.sbits.unwrap_or(0)))
                    .collect();
                println!("    {:>8} Hz: {}", r.rate, f.join(" "));
            }
        }
        Ok(())
    }

    fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    }

    fn gen_wav(args: &[String]) -> anyhow::Result<()> {
        let out = args.first().context("gen OUT.wav")?;
        let rate: u32 = flag(args, "--rate").context("--rate")?.parse()?;
        let bits: u16 = flag(args, "--bits").context("--bits")?.parse()?;
        let seconds: f64 = flag(args, "--seconds").unwrap_or("10").parse()?;
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(out, spec)?;
        let full = ((1i64 << (bits - 1)) - 1) as f64;
        let amp = full * 0.1; // -20 dBFS
        let mut rng = 0x9E37_79B9_7F4A_7C15_u64;
        let mut noise = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 9) as i64 - 4 // +-4 LSB
        };
        let n = (seconds * f64::from(rate)) as u64;
        for i in 0..n {
            let t = i as f64 / f64::from(rate);
            for f in [997.0, 1499.0] {
                let v = (amp * (2.0 * std::f64::consts::PI * f * t).sin()).round() as i64 + noise();
                w.write_sample(v as i32)?;
            }
        }
        w.finalize()?;
        println!("wrote {out}: {rate} Hz, {bits}-bit, {seconds} s");
        Ok(())
    }

    /// A WAV file's format and raw data chunk.
    struct Wav {
        channels: u16,
        rate: u32,
        container_bits: u16,
        valid_bits: u16,
        data: Vec<u8>,
    }

    fn read_wav(path: &str) -> anyhow::Result<Wav> {
        let b = std::fs::read(path).with_context(|| format!("reading {path}"))?;
        if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
            bail!("{path}: not a RIFF WAVE file");
        }
        let (mut fmt, mut data) = (None, None);
        let mut at = 12;
        while at + 8 <= b.len() {
            let id = &b[at..at + 4];
            let len = u32::from_le_bytes(b[at + 4..at + 8].try_into()?) as usize;
            let body = b.get(at + 8..at + 8 + len);
            match (id, body) {
                (b"fmt ", Some(body)) => fmt = Some(body.to_vec()),
                (b"data", Some(body)) => data = Some(body.to_vec()),
                (b"fmt " | b"data", None) => bail!(
                    "{path}: '{}' chunk of {len} bytes runs past the end of the file",
                    String::from_utf8_lossy(id)
                ),
                _ => {}
            }
            at += 8 + len + (len & 1);
        }
        let f = fmt.context("no fmt chunk")?;
        if f.len() < 16 {
            bail!("{path}: fmt chunk of {} bytes (16 at least)", f.len());
        }
        let tag = u16::from_le_bytes([f[0], f[1]]);
        let channels = u16::from_le_bytes([f[2], f[3]]);
        let rate = u32::from_le_bytes(f[4..8].try_into()?);
        let container_bits = u16::from_le_bytes([f[14], f[15]]);
        let valid_bits = match tag {
            1 => container_bits,
            0xFFFE if f.len() >= 40 => {
                if f[24..28] != [1, 0, 0, 0] {
                    bail!("{path}: not integer PCM");
                }
                u16::from_le_bytes([f[18], f[19]])
            }
            0xFFFE => bail!(
                "{path}: extensible fmt chunk of {} bytes (40 needed)",
                f.len()
            ),
            _ => bail!("{path}: format tag {tag:#x} is not integer PCM"),
        };
        // 8-bit WAV is unsigned (silence 0x80) and has no wire format here.
        if !matches!(container_bits, 16 | 24 | 32) {
            bail!("{path}: {container_bits}-bit samples (16, 24 or 32 only)");
        }
        if valid_bits == 0 || valid_bits > container_bits {
            bail!("{path}: {valid_bits} valid bits in a {container_bits}-bit container");
        }
        if channels == 0 || rate == 0 {
            bail!("{path}: {channels} channels at {rate} Hz");
        }
        let data = data.context("no data chunk")?;
        let frame = usize::from(channels) * usize::from(container_bits / 8);
        if data.is_empty() || !data.len().is_multiple_of(frame) {
            bail!(
                "{path}: data chunk of {} bytes is not a whole number of {frame}-byte frames",
                data.len()
            );
        }
        Ok(Wav {
            channels,
            rate,
            container_bits,
            valid_bits,
            data,
        })
    }

    impl Wav {
        fn sample_bytes(&self) -> usize {
            usize::from(self.container_bits / 8)
        }

        /// Left-justified i32 samples: each sample's bytes in the top of
        /// the word.
        fn samples(&self) -> Vec<i32> {
            let w = self.sample_bytes();
            self.data
                .chunks_exact(w)
                .map(|s| {
                    let mut b = [0u8; 4];
                    b[4 - w..].copy_from_slice(s);
                    i32::from_le_bytes(b)
                })
                .collect()
        }

        /// SHA-256 of the data chunk as the wire should carry it: each
        /// sample's bytes zero-padded at the low end to `container` bytes,
        /// and each frame followed by exact zeros for the device channels
        /// past the file's (`device_channels` of them in all). Built from
        /// the file bytes alone, not from the packer.
        fn expected_digest(&self, container: usize, device_channels: usize) -> [u8; 32] {
            let w = self.sample_bytes();
            let channels = usize::from(self.channels);
            let mut h = Sha256::new();
            let pad = [0u8; 4];
            let extra = vec![0u8; device_channels.saturating_sub(channels) * container];
            for frame in self.data.chunks_exact(w * channels) {
                for s in frame.chunks_exact(w) {
                    if container >= w {
                        h.update(&pad[..container - w]);
                        h.update(s);
                    } else {
                        h.update(&s[w - container..]);
                    }
                }
                h.update(&extra);
            }
            h.finalize().into()
        }
    }

    fn parse_format(s: &str) -> anyhow::Result<SampleFormat> {
        Ok(match s {
            "s32" => SampleFormat::S32,
            "s24" => SampleFormat::S24,
            "s24_3" => SampleFormat::S24_3,
            "s16" => SampleFormat::S16,
            _ => bail!("format {s}: s32, s24, s24_3 or s16"),
        })
    }

    /// The file position and per-period bookkeeping shared by the fill and
    /// inspect callbacks (both on the render thread).
    struct Feed<'a> {
        samples: &'a [i32],
        channels: usize,
        pos: Cell<usize>,
        /// Data frames in the period just filled.
        data_frames: Cell<usize>,
        /// Frames of the period that close a pass (looping).
        pass_end: Cell<Option<usize>>,
        deadline_ns: u64,
        periods: Cell<u64>,
        stall_every: u64,
        stall: Duration,
    }

    impl Feed<'_> {
        fn fill(&self, buf: &mut [i32]) -> Flow {
            let n = self.periods.get() + 1;
            self.periods.set(n);
            if self.stall_every > 0 && n > 100 && n.is_multiple_of(self.stall_every) {
                std::thread::sleep(self.stall);
            }
            let frames = buf.len() / self.channels;
            let mut done = 0;
            self.pass_end.set(None);
            let mut flow = Flow::Continue;
            while done < frames {
                let pos = self.pos.get();
                let left = (self.samples.len() - pos) / self.channels;
                let take = left.min(frames - done);
                let (a, b) = (done * self.channels, (done + take) * self.channels);
                buf[a..b].copy_from_slice(&self.samples[pos..pos + take * self.channels]);
                done += take;
                self.pos.set(pos + take * self.channels);
                if self.pos.get() == self.samples.len() {
                    self.pass_end.set(Some(done));
                    if self.deadline_ns > 0 && qpc_now_ns() < self.deadline_ns {
                        self.pos.set(0);
                    } else {
                        buf[done * self.channels..].fill(0);
                        flow = Flow::Last;
                        break;
                    }
                }
            }
            self.data_frames.set(done);
            flow
        }
    }

    struct Check {
        hasher: Sha256,
        expected: [u8; 32],
        frame_bytes: usize,
        passes_ok: u64,
        passes_bad: u64,
        last: [u8; 32],
    }

    impl Check {
        fn inspect(&mut self, feed: &Feed<'_>, bytes: &[u8]) {
            let data = feed.data_frames.get() * self.frame_bytes;
            match feed.pass_end.get() {
                Some(end) => {
                    let end = end * self.frame_bytes;
                    self.hasher.update(&bytes[..end]);
                    self.last = self.hasher.finalize_reset().into();
                    if self.last == self.expected {
                        self.passes_ok += 1;
                    } else {
                        self.passes_bad += 1;
                    }
                    self.hasher.update(&bytes[end..data]);
                }
                None => self.hasher.update(&bytes[..data]),
            }
        }
    }

    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// What the render thread hands back after playing one file.
    struct Played {
        result: Result<(), WasapiError>,
        check: Check,
        /// Readings with the underruns counted before them.
        trace: Vec<(DacReading, u64)>,
        underruns: u64,
        resyncs: u64,
        credited: u64,
    }

    fn print_opened(p: &NegotiatedParams, open_ms: f64, wav: &Wav) {
        let w = wire::wire_format(p.format);
        let lossless = u32::from(wav.valid_bits) <= p.valid_bits;
        println!(
            "  opened in {open_ms:.1} ms: {:?} ({}/{}) at {} channels, period {} frames ({:.2} ms), stream latency {} frames{}",
            p.format,
            w.valid_bits,
            w.container_bits,
            p.device_channels,
            p.period_frames,
            f64::from(p.period_frames) * 1e3 / f64::from(p.rate),
            p.stream_latency_frames,
            if lossless {
                ""
            } else {
                " (wire narrower than the file: not bit-perfect by design)"
            }
        );
    }

    fn play(args: &[String]) -> anyhow::Result<()> {
        let mut files = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if args[i].starts_with("--") {
                i += if args[i] == "--no-timer" { 1 } else { 2 };
            } else {
                files.push(args[i].clone());
                i += 1;
            }
        }
        if files.is_empty() {
            bail!("play: no files");
        }
        let id = device_id(flag(args, "--device"))?;
        let format = flag(args, "--format").map(parse_format).transpose()?;
        let period: u32 = flag(args, "--period").unwrap_or("0").parse()?;
        let repeat_for: f64 = flag(args, "--repeat-for").unwrap_or("0").parse()?;
        let stall_every: u64 = flag(args, "--stall-every").unwrap_or("0").parse()?;
        let stall_ms: u64 = flag(args, "--stall-ms").unwrap_or("0").parse()?;
        let trace_n: usize = flag(args, "--trace").unwrap_or("0").parse()?;
        let trace_from: usize = flag(args, "--trace-from").unwrap_or("0").parse()?;
        let _timer = if args.iter().any(|a| a == "--no-timer") {
            None
        } else {
            TimerResolution::new(1)
        };
        let mut all_ok = true;
        for file in &files {
            let wav = read_wav(file)?;
            let file_digest: [u8; 32] = Sha256::digest(&wav.data).into();
            println!(
                "{file}: {} Hz, {}/{} bits, {} ch, {:.1} s, data sha256 {}",
                wav.rate,
                wav.valid_bits,
                wav.container_bits,
                wav.channels,
                wav.data.len() as f64
                    / (f64::from(wav.rate) * f64::from(wav.channels) * wav.sample_bytes() as f64),
                hex(&file_digest)
            );
            let cfg = WasapiConfig {
                device: id.clone(),
                rate: wav.rate,
                channels: u32::from(wav.channels),
                period_frames: if period > 0 { period } else { wav.rate / 100 },
                preferred_format: format,
                strict_format: format.is_some(),
                ..WasapiConfig::default()
            };
            let formats = candidate_formats(cfg.preferred_format, cfg.strict_format);
            let samples = wav.samples();
            let stats = RenderStats::new();
            let stop = AtomicBool::new(false);
            let done = AtomicBool::new(false);
            let mmcss = AtomicU64::new(0);
            let (cfg_ref, formats_ref, wav_ref, samples_ref) = (&cfg, &formats, &wav, &samples);
            let (stats_ref, stop_ref, done_ref, mmcss_ref) = (&stats, &stop, &done, &mmcss);
            // The stream lives on the render thread: it opens there, and
            // this thread waits for the result.
            let (opened_tx, opened_rx) = mpsc::channel();
            let (played, p) = std::thread::scope(|s| {
                let h = s.spawn(move || {
                    let played = (|| {
                        let t = Instant::now();
                        let th = render::prepare()?;
                        mmcss_ref.store(u64::from(th.mmcss()), Ordering::Relaxed);
                        let mut out = WasapiOutput::open_with_formats(cfg_ref, formats_ref)?;
                        let p = out.params();
                        let _ = opened_tx.send(Ok((p, t.elapsed().as_secs_f64() * 1e3)));
                        let w = wire::wire_format(p.format);
                        let device_channels = p.device_channels as usize;
                        let mut check = Check {
                            hasher: Sha256::new(),
                            expected: wav_ref.expected_digest(w.bytes(), device_channels),
                            frame_bytes: device_channels * w.bytes(),
                            passes_ok: 0,
                            passes_bad: 0,
                            last: [0; 32],
                        };
                        let feed = Feed {
                            samples: samples_ref,
                            channels: usize::from(wav_ref.channels),
                            pos: Cell::new(0),
                            data_frames: Cell::new(0),
                            pass_end: Cell::new(None),
                            deadline_ns: if repeat_for > 0.0 {
                                qpc_now_ns() + (repeat_for * 1e9) as u64
                            } else {
                                0
                            },
                            periods: Cell::new(0),
                            stall_every,
                            stall: Duration::from_millis(stall_ms),
                        };
                        let mut scratch =
                            vec![0i32; p.period_frames as usize * usize::from(wav_ref.channels)];
                        let mut trace: Vec<(DacReading, u64)> = Vec::with_capacity(trace_n);
                        let mut wake = 0usize;
                        let r = render::run(
                            &mut out,
                            &mut scratch,
                            stop_ref,
                            stats_ref,
                            |buf, r| {
                                wake += 1;
                                if let Some(r) = r
                                    && wake > trace_from
                                    && trace.len() < trace.capacity()
                                {
                                    trace.push((*r, stats_ref.underruns.load(Ordering::Relaxed)));
                                }
                                feed.fill(buf)
                            },
                            |bytes| check.inspect(&feed, bytes),
                        );
                        let counts = (out.underruns(), out.tracker().resyncs());
                        let credited = out.tracker().credited();
                        // The stream is dropped here, on its own thread.
                        drop(out);
                        Ok::<_, WasapiError>(Played {
                            result: r,
                            check,
                            trace,
                            underruns: counts.0,
                            resyncs: counts.1,
                            credited,
                        })
                    })();
                    done_ref.store(true, Ordering::Relaxed);
                    if let Err(e) = &played {
                        let _ = opened_tx.send(Err(e.to_string()));
                    }
                    played
                });
                let opened = opened_rx.recv();
                let Ok(Ok((p, open_ms))) = opened else {
                    let why = match opened {
                        Ok(Err(e)) => e,
                        _ => "the render thread ended".into(),
                    };
                    let _ = h.join();
                    return (Err(anyhow::anyhow!("open: {why}")), None);
                };
                print_opened(&p, open_ms, wav_ref);
                let started = Instant::now();
                let mut last_report = Instant::now();
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    if repeat_for > 0.0 && last_report.elapsed() >= Duration::from_secs(30) {
                        last_report = Instant::now();
                        println!(
                            "  t={:>4.0}s periods {} underruns {} missed {} delay {} (min {}, max {}) max cycle {:.0} us",
                            started.elapsed().as_secs_f64(),
                            stats.periods.load(Ordering::Relaxed),
                            stats.underruns.load(Ordering::Relaxed),
                            stats.missed_events.load(Ordering::Relaxed),
                            stats.delay_frames.load(Ordering::Relaxed),
                            stats.min_delay_frames.load(Ordering::Relaxed),
                            stats.max_delay_frames.load(Ordering::Relaxed),
                            stats.max_cycle_ns.load(Ordering::Relaxed) as f64 / 1e3,
                        );
                    }
                }
                let played = h
                    .join()
                    .expect("render thread")
                    .map(|pl| (pl, started.elapsed().as_secs_f64()))
                    .map_err(anyhow::Error::from);
                (played, Some(p))
            });
            let (
                Played {
                    result,
                    check,
                    trace,
                    underruns,
                    resyncs,
                    credited,
                },
                elapsed,
            ) = played?;
            let p = p.expect("opened");
            let lossless = u32::from(wav.valid_bits) <= p.valid_bits;
            if !lossless {
                all_ok = false;
            }
            if !trace.is_empty() {
                let t0 = trace[0].0.qpc_ns;
                for (i, (r, n)) in trace.iter().enumerate() {
                    let i = i + 1;
                    println!(
                        "  wake {:>3} t={:>8.3} ms pos {:>7} delay {:>6} underruns before {n}",
                        i + trace_from,
                        (r.qpc_ns.saturating_sub(t0)) as f64 / 1e6,
                        r.position,
                        r.delay_frames,
                    );
                }
            }
            if let Err(e) = &result {
                println!("  render error: {e} (device lost: {})", e.is_device_lost());
                all_ok = false;
            }
            let ok = check.passes_bad == 0 && check.passes_ok > 0 && lossless;
            all_ok &= ok;
            println!(
                "  played {elapsed:.3} s, {} periods, MMCSS {}, underruns {} (tracker {}, position resyncs {}, credited {} frames), missed events {}, delay min {} max {} frames, max cycle {:.0} us",
                stats.periods.load(Ordering::Relaxed),
                if mmcss.load(Ordering::Relaxed) == 1 {
                    "on"
                } else {
                    "off"
                },
                stats.underruns.load(Ordering::Relaxed),
                underruns,
                resyncs,
                credited,
                stats.missed_events.load(Ordering::Relaxed),
                stats.min_delay_frames.load(Ordering::Relaxed),
                stats.max_delay_frames.load(Ordering::Relaxed),
                stats.max_cycle_ns.load(Ordering::Relaxed) as f64 / 1e3,
            );
            println!(
                "  wire sha256 {} expected {} passes ok {} bad {}: {}",
                hex(&check.last),
                hex(&check.expected),
                check.passes_ok,
                check.passes_bad,
                if ok { "BIT-PERFECT" } else { "MISMATCH" }
            );
            if check.expected == file_digest {
                println!("  (wire layout equals the file layout: expected = file data sha256)");
            }
        }
        if !all_ok {
            bail!("not every file played bit-perfect");
        }
        Ok(())
    }

    /// How long `WaitOnAddress` with a 1, 2 and 3 ms timeout sleeps when
    /// nobody wakes it: the late-lane wait of the dsp-core channel workers.
    fn wait_probe() -> anyhow::Result<()> {
        use windows::Win32::System::Threading::WaitOnAddress;
        fn measure(label: &str) {
            let word = 0u32;
            let expected = 0u32;
            for ms in [1u32, 2, 3] {
                let mut d: Vec<f64> = (0..200)
                    .map(|_| {
                        let t = Instant::now();
                        // SAFETY: both pointers are live u32s; nobody
                        // wakes the address, so this times out.
                        let _ = unsafe {
                            WaitOnAddress(
                                (&raw const word).cast(),
                                (&raw const expected).cast(),
                                4,
                                Some(ms),
                            )
                        };
                        t.elapsed().as_secs_f64() * 1e3
                    })
                    .collect();
                d.sort_by(f64::total_cmp);
                println!(
                    "  {label:<28} timeout {ms} ms: median {:.2} p99 {:.2} max {:.2} ms",
                    d[100], d[198], d[199]
                );
            }
        }
        measure("default timer");
        {
            let _mm = Mmcss::pro_audio().ok();
            measure("MMCSS Pro Audio");
        }
        let _t = TimerResolution::new(1);
        measure("timeBeginPeriod(1)");
        let _mm = Mmcss::pro_audio().ok();
        measure("timeBeginPeriod(1) + MMCSS");
        Ok(())
    }
}

//! Paced playback probe for a bundled model. With --pcm, remix a stereo
//! f32le pipe instead of the test sweep. All device I/O stays outside StemsRt.
use audivane_dsp_core::stems::MixTarget;
use audivane_protocol::ipc::{StemControl, StemName, StemsLayout};
use audivane_stems::{
    bundled,
    catalog::Models,
    host,
    rt::{DelayTable, RtMsg, RtState, RtStatus, StemsRt},
};
use std::{
    io::{Read, Write},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "10".into());
    let pcm = mode == "--pcm";
    let seconds: u32 = if pcm { 0 } else { mode.parse()? };
    let q: usize = args.next().unwrap_or_else(|| "1024".into()).parse()?;
    let timing = args.next().unwrap_or_else(|| "normal".into());
    if !matches!(timing.as_str(), "normal" | "extra" | "buffered") {
        return Err("expected normal, extra or buffered".into());
    }
    let wait = timing == "extra";
    let mute = args.next().unwrap_or_else(|| "vocals".into());
    let id = args.next().unwrap_or_else(|| bundled::BUNDLED_ID.into());
    let rate: u32 = args.next().unwrap_or_else(|| "48000".into()).parse()?;
    if !matches!(rate, 44_100 | 48_000)
        || args.next().is_some()
        || !(64..=4096).contains(&q)
        || !q.is_multiple_of(32)
    {
        return Err(
            "usage: stems_play [seconds|--pcm] [frames] [normal|extra|buffered] [stem to mute] [model id] [44100|48000]"
                .into(),
        );
    }
    let found = Models::discover(None).find(&id)?;
    let m = found.manifest;
    let want = host::Want {
        layout: if m.layouts().contains(&StemsLayout::Six) {
            StemsLayout::Six
        } else {
            StemsLayout::Four
        },
        steps: host::Steps { wait, split: false },
        ..Default::default()
    };
    let stage = host::load_stage(&found.dir, &m, rate, &want)?;
    let stats = stage.worker.shared();
    let mute = StemName::parse(&mute).ok_or("unknown stem")?;
    if !stage.stems.contains(&mute) {
        return Err("stem unavailable in this layout".into());
    }
    let control = StemControl {
        muted: true,
        ..Default::default()
    };
    let controls: Vec<_> = stage
        .stems
        .iter()
        .map(|s| (*s == mute).then_some(&control))
        .collect();
    let target = MixTarget::design(&controls, rate as f64);
    let (mut tx, rx) = rtrb::RingBuffer::new(4);
    let (retire, _retired) = rtrb::RingBuffer::new(4);
    let status = Arc::new(RtStatus::default());
    // For decoded files, leave a half second between source submission
    // and remix. This is local to the file player, below the ring capacity
    // at 48 kHz, and trimmed from the emitted stream.
    let table = if timing == "buffered" {
        DelayTable::fixed(rate, rate as usize / 2)
    } else {
        host::delay_table(q as u32, wait, stage.model_frames)
    };
    let delay = table.get(rate, q as u32);
    let mut rt = StemsRt::new(stage.ends, table, rx, retire, status.clone(), q, rate);
    tx.push(RtMsg::Mix { target, rate })
        .map_err(|_| "mix queue full")?;
    let mut input = vec![0f32; q * 2];
    let mut bytes = vec![0u8; q * 8];
    let mut source = std::io::stdin().lock();
    let mut sink = std::io::stdout().lock();
    let warm = (rate as usize + delay).div_ceil(q) * q;
    let mut length = if pcm {
        usize::MAX
    } else {
        seconds as usize * rate as usize
    };
    let mut start = Instant::now();
    let mut delta = 0f64;
    let mut active = 0;
    let mut history = vec![0f32; delay * 2];
    let mut pos = 0;
    let mut t = 0;
    while t < warm || t - warm < length.saturating_add(delay) {
        input.fill(0.);
        if t >= warm {
            let offset = t - warm;
            if pcm && offset < length {
                let mut n = 0;
                while n < bytes.len() {
                    let got = source.read(&mut bytes[n..])?;
                    if got == 0 {
                        break;
                    }
                    n += got;
                }
                if !n.is_multiple_of(8) {
                    return Err("truncated stereo frame".into());
                }
                if n < bytes.len() {
                    length = offset + n / 8;
                }
                for (v, b) in input.iter_mut().zip(bytes[..n].as_chunks::<4>().0) {
                    *v = f32::from_le_bytes(*b);
                    if !v.is_finite() {
                        return Err("non-finite PCM".into());
                    }
                }
            } else if !pcm {
                for (j, pair) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let a = std::f64::consts::TAU * (offset + j) as f64 / rate as f64;
                    pair[0] = ((175. + 2. * a) * a).sin() as f32 * 0.15;
                    pair[1] = ((180. + 2. * a) * a).cos() as f32 * 0.12;
                }
            }
        }
        // Absolute pacing. A late callback must not slow down the source clock.
        if t == 0 {
            start = Instant::now();
        }
        let deadline = start + Duration::from_secs_f64(t as f64 / rate as f64);
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        rt.poll(true);
        let out = rt.process(&input, rate);
        if !out.iter().all(|x| x.is_finite()) {
            return Err("non-finite mix".into());
        }
        let skip = (warm + delay).saturating_sub(t).min(q);
        let take = (warm + delay)
            .saturating_add(length)
            .saturating_sub(t)
            .min(q);
        if RtState::from_u8(status.state.load(Relaxed)) == RtState::Active {
            active += take - skip;
        }
        for (&x, &y) in input.iter().zip(out) {
            delta += (y - history[pos]).powi(2) as f64;
            history[pos] = x;
            pos = (pos + 1) % history.len();
        }
        if pcm {
            for (v, b) in out[skip * 2..take * 2]
                .iter()
                .zip(bytes.as_chunks_mut::<4>().0)
            {
                *b = v.to_le_bytes();
            }
            sink.write_all(&bytes[..(take - skip) * 8])?;
        }
        t += q;
    }
    let misses = status.misses.load(Relaxed);
    let drops = stats.dropped.load(Relaxed);
    eprintln!(
        "{id} {rate}Hz {:?} Q={q} timing={timing} delay={delay} frames active={active}/{} misses={misses} fallback={} dropped={drops} overloads={} busy={}‰ p99={}us remix_energy={delta:.6}",
        stage.engine,
        length,
        status.fallback_frames.load(Relaxed),
        status.overloads.load(Relaxed),
        stats.busy_permille.load(Relaxed),
        stats.hop_us_p99.load(Relaxed)
    );
    if let Some(err) = stats.error() {
        return Err(err.into());
    }
    if active == 0
        || active != length
        || drops > 0
        || misses > 0
        || status.fallback_frames.load(Relaxed) > 0
        || status.overloads.load(Relaxed) > 0
        || (!pcm && delta == 0.)
    {
        return Err("playback probe failed".into());
    }
    Ok(())
}

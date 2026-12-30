//! Status, limiter, output and passthrough reporting.

use super::*;

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum LimiterModeArg {
    Off,
    Limit,
    AutoHeadroom,
}

pub(crate) fn status_line(status: &audivane_protocol::ipc::Status) -> String {
    let vol = status
        .volume
        .as_ref()
        .map(|v| {
            let vol_db = if v.volume_db == 0.0 { 0.0 } else { v.volume_db };
            let tag = "dsp";
            let mute = if v.muted { " MUTE" } else { "" };
            format!("  vol {vol_db:.1} dB ({tag}{mute})")
        })
        .unwrap_or_default();
    format!(
        "{}  {}  {} Hz -> {} Hz ({})  {:.1} ms  dsp load {:.1}%{vol}  {}",
        status_state(status),
        status.device,
        status.graph_rate,
        status.output_rate,
        status.rate_ratio,
        status.latency_ms,
        status.dsp_load * 100.0,
        passthrough_line(&status.passthrough)
    )
}

pub(crate) fn print_outputs(o: &OutputsStatus) {
    if o.followers.is_empty() {
        println!("followers:  none");
        return;
    }
    let parked = o
        .followers
        .iter()
        .filter(|f| f.state == FollowerState::Parked)
        .count();
    if parked > 0 {
        println!("followers:  {} saved, {parked} parked", o.followers.len());
    }
    println!("alignment:  {}", format_alignment(o));
    if o.master.rate_hz > 0 {
        println!("main:       {}", format_path_latency(&o.master));
    }
    for f in &o.followers {
        println!("follower:   {}", format_follower(f));
        if f.latency.rate_hz > 0 {
            println!("            {}", format_path_latency(&f.latency));
        }
    }
}

pub(crate) fn format_alignment(o: &OutputsStatus) -> String {
    let mut s = format!("{:.0} ms on the main output", o.alignment_ms);
    match (o.alignment_need_ms, o.alignment_shrink_ms) {
        (Some(need), Some(to)) => {
            s += &format!(
                " (the followers need {need:.1} ms: down to {to:.0} ms at the next silence)"
            )
        }
        (Some(need), None) => s += &format!(" (the followers need {need:.1} ms)"),
        (None, Some(to)) => s += &format!(" (down to {to:.0} ms at the next silence)"),
        (None, None) => {}
    }
    s
}

pub(crate) fn format_path_latency(l: &audivane_protocol::ipc::PathLatency) -> String {
    format!(
        "latency {:.0} frames ({:.0} µs) = chain {:.0} + compensation {:.0} + alignment {:.0} \
         frames at {} Hz",
        l.total_frames,
        l.total_us,
        l.chain_frames,
        l.compensation_frames,
        l.alignment_frames,
        l.rate_hz
    )
}

pub(crate) fn print_status(
    status: &audivane_protocol::ipc::Status,
    config: Option<&EngineConfig>,
) -> CtlResult<()> {
    println!("audivane-dsp {}", status.version);
    println!("state:      {}", status_state(status));
    println!("device:     {}", status.device);
    if !status.unresolved_devices.is_empty() {
        println!(
            "held:       identical DACs changed USB ports; which is which? \
             (`devices assign OUTPUT DEVICE ...`)"
        );
        for u in &status.unresolved_devices {
            println!(
                "            {} was on {}; now one of {}",
                u.output,
                u.identity
                    .port_chain()
                    .map_or_else(|| u.identity.to_string(), |c| format!("USB port {c}")),
                u.candidates.join(", ")
            );
        }
    }
    println!(
        "format:     {}",
        status
            .format
            .map(|f| format!("{f:?}").to_lowercase() + &used_bits_note(status, f))
            .unwrap_or_else(|| "not negotiated".to_string())
    );
    println!(
        "rate:       {} Hz graph -> {} Hz DAC ({})",
        status.graph_rate, status.output_rate, status.rate_ratio
    );
    if !status.effective_rates.is_empty() {
        let rates: Vec<String> = status.effective_rates.iter().map(u32::to_string).collect();
        println!(
            "rates:      {} Hz offered (default {})",
            rates.join(", "),
            status
                .effective_default_rate
                .map_or_else(|| "-".to_string(), |r| r.to_string())
        );
    }
    if !status.effective_rates.is_empty() && status.direct_rates != status.effective_rates {
        // Direct's rates: native ones (bit-perfect) and, with the engine
        // bypass resampler, ones the engine converts.
        let native = |r: &u32| {
            status
                .device_caps
                .as_ref()
                .is_none_or(|c| c.rates.iter().any(|x| x.rate == *r))
        };
        let (bit_perfect, converted): (Vec<u32>, Vec<u32>) =
            status.direct_rates.iter().partition(|r| native(r));
        let list = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
        if status.direct_rates.is_empty() {
            println!("direct:     no native rate (Audivane Direct cannot play here)");
        } else if converted.is_empty() {
            println!(
                "direct:     {} Hz bit-perfect (other rates resampled)",
                list(&bit_perfect)
            );
        } else {
            println!(
                "direct:     {} Hz bit-perfect, {} Hz converted by the engine",
                list(&bit_perfect),
                list(&converted)
            );
        }
    }
    if let Some(b) = &status.bypass_resampler {
        let mode = match b.mode {
            audivane_protocol::ipc::BypassResampler::Engine => "engine",
            audivane_protocol::ipc::BypassResampler::Pipewire => "pipewire",
        };
        if b.active {
            println!(
                "bypass:     {mode}, converting {} Hz -> {} Hz (not bit-perfect)",
                status.graph_rate, status.output_rate
            );
        } else if let Some(reason) = &b.reason {
            println!("bypass:     {mode}, {reason}");
        }
    }
    if let Some(caps) = &status.device_caps {
        println!("device can: {}", caps.summary());
    }
    match (status.dither_bits, status.dither_bits_b) {
        (Some(a), Some(b)) => println!("dither:     A {a} bits, B {b} bits"),
        (Some(bits), None) => println!("dither:     {bits} bits"),
        (None, _) => {}
    }
    let conv = if status.conv_latency_ms > 0.0 {
        format!(" (convolution {:.1} ms)", status.conv_latency_ms)
    } else {
        String::new()
    };
    println!(
        "buffers:    quantum {} frames, latency {:.1} ms{conv}",
        status.quantum, status.latency_ms
    );
    if let Some(overlap) = status.stage_overlap {
        use audivane_protocol::ipc::StageOverlapState;
        match overlap.state {
            StageOverlapState::Active => {
                let frames = overlap.delay_out_frames;
                let ms = 1000.0 * f64::from(frames) / f64::from(status.output_rate.max(1));
                println!("overlap:    {frames} output frames ({ms:.2} ms) added");
            }
            StageOverlapState::Unavailable => println!(
                "overlap:    unavailable on this route (requested {} input frames)",
                overlap.requested_frames
            ),
            StageOverlapState::Off => {}
        }
    }
    let peak = if status.rt_load_max > 0.0 {
        format!(" (peak {:.1}%)", status.rt_load_max * 100.0)
    } else {
        String::new()
    };
    println!(
        "engine:     dsp {}, load {:.1}%{}, xruns {}",
        if status.dsp_enabled { "on" } else { "off" },
        status.dsp_load * 100.0,
        peak,
        status.xruns
    );
    if let Some(vs) = &status.varispeed
        && (vs.enabled
            || vs.active
            || vs.error.is_some()
            || vs.held.is_some()
            || vs.overload_hold != VarispeedOverloadHold::None)
    {
        println!("varispeed:  {}", format_varispeed(vs));
    }
    if !status.outputs.followers.is_empty() {
        print_outputs(&status.outputs);
    }
    if let Some(note) = &status.direct_note {
        println!("direct:     {note}");
    }
    if let Some(error) = &status.error {
        println!("error:      {error}");
    }
    if let Some(overload) = &status.overload {
        println!("overload:   {}", overload.message);
    }
    if let Some(now) = &status.upsampler_fallback_now
        && let Some(text) = rate_fallback_text(now)
    {
        println!(
            "upsampler:  plays {text} at {} instead of the requested filter",
            khz(now.source_rate)
        );
    }
    if let Some(line) = per_rate_line(&status.upsampler_rates) {
        println!("per rate:   {line}");
    }
    match status.active_sink {
        Some(sink) => println!("sink:       {} (active)", sink_name(sink)),
        None => println!("sink:       none"),
    }
    println!("{}", passthrough_line(&status.passthrough));
    if let Some(volume) = &status.volume {
        println!("volume:     {}", format_volume(volume));
    }
    match &status.ab {
        Some(ab) if ab.enabled => {
            println!(
                "A/B:        side {}, offset {:+.2} dB",
                side_name(ab.current),
                ab.offset_db
            );
            if ab.measuring.is_some() || matches!(ab.level, LevelMatch::Measured { .. }) {
                println!("            {}", describe_measure(ab));
            }
        }
        _ => println!("A/B:        off"),
    }
    match &status.preset {
        Some(preset) => println!(
            "preset:     {:?}{}",
            preset.name,
            if preset.modified {
                " (modified)"
            } else {
                " (saved)"
            }
        ),
        None => println!("preset:     none"),
    }
    if let Some(cfg) = config {
        println!(
            "crossfeed:  {}",
            summarize_crossfeed(
                cfg.chain.crossfeed.as_ref(),
                XfRate::new(Some(status.graph_rate), cfg.rate.default_rate),
                None
            )
        );
        println!("eq:         {}", summarize_eq(cfg.chain.eq.as_ref()));
        println!("conv:       {}", summarize_conv(&cfg.chain.convolution));
        println!(
            "harmonics:  {}",
            summarize_harmonics(cfg.chain.harmonics.as_ref())
        );
    }
    Ok(())
}

/// The state as `status` prints it: "waiting for device" while the
/// configured device is not there.
pub(crate) fn status_state(status: &audivane_protocol::ipc::Status) -> &'static str {
    if status.pipewire_reconnecting {
        "waiting for PipeWire"
    } else if status.waiting_for_device {
        "waiting for device"
    } else {
        state_name(status.state)
    }
}

pub(crate) fn state_name(state: audivane_protocol::ipc::EngineState) -> &'static str {
    use audivane_protocol::ipc::EngineState::*;
    match state {
        Idle => "idle",
        Ready => "ready",
        Playing => "playing",
        Switching => "switching",
        Error => "error",
    }
}

pub(crate) fn passthrough_reasons(passthrough: &audivane_protocol::ipc::Passthrough) -> String {
    use audivane_protocol::ipc::PassthroughBreak::*;
    passthrough
        .broken_because
        .iter()
        .map(|reason| match reason {
            DspActive => "DSP is on".to_string(),
            Upsampling { ratio } => format!("upsampling x{ratio}"),
            RateConversion {
                graph_rate,
                output_rate,
            } => format!("resampling {graph_rate} -> {output_rate} Hz"),
            Varispeed { speed } => format!("varispeed {}x", format_speed(*speed)),
            Volume { node, volume } if *volume == 0.0 => format!("node {node} is muted"),
            Volume { node, volume } => format!(
                "volume of node {node} is {}%; set it to 100% for bit-perfect playback",
                slider_percent(*volume)
            ),
            Mixing { streams } => format!("{streams} streams mixed"),
            Resampled {
                stream_rate,
                graph_rate,
            } => format!("resampled {stream_rate} -> {graph_rate} Hz"),
            ChannelMix {
                stream_channels,
                sink_channels,
            } => format!("channel mix {stream_channels} -> {sink_channels}"),
            SourceOver24Bit => "source has more than 24 bits".to_string(),
            Truncated {
                source_bits,
                output_bits,
            } => format!("{source_bits}-bit source truncated to {output_bits}-bit output"),
            NotPlaying => "nothing is playing".to_string(),
            NoOutput => "the output is not playing: nothing reaches the DAC".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// How many bits the DAC converts if the device reports its resolution.
pub(crate) fn used_bits_note(
    status: &audivane_protocol::ipc::Status,
    format: SampleFormat,
) -> String {
    let used = status.device_caps.as_ref().and_then(|caps| {
        caps.rates
            .iter()
            .find(|r| r.rate == status.output_rate)?
            .formats
            .iter()
            .find(|f| f.format == format)?
            .sbits
    });
    match used {
        Some(bits) if bits < format.bits() => {
            format!(" (DAC converts {bits} of {} bits)", format.bits())
        }
        Some(bits) => format!(" (all {bits} bits used)"),
        None => String::new(),
    }
}

/// A linear PipeWire volume as desktop sliders (pavucontrol, KDE, GNOME)
/// show it: they use a cubic scale, so linear 0.27 reads 65%.
pub(crate) fn slider_percent(volume: f64) -> u32 {
    (volume.max(0.0).cbrt() * 100.0).round() as u32
}

/// One line for the passthrough verdict, including anything we could not
/// verify (a caveat never changes `intact`). "Not bit-perfect" is not an
/// error: DSP and upsampling change the samples on purpose.
pub(crate) fn passthrough_line(passthrough: &audivane_protocol::ipc::Passthrough) -> String {
    use audivane_protocol::ipc::PassthroughBreak;
    let only_idle = passthrough
        .broken_because
        .iter()
        .all(|b| matches!(b, PassthroughBreak::NotPlaying));
    let mut text = if passthrough.intact {
        "passthrough: bit-perfect".to_string()
    } else if only_idle {
        "passthrough: nothing is playing".to_string()
    } else {
        format!(
            "passthrough: not bit-perfect ({})",
            passthrough_reasons(passthrough)
        )
    };
    for caveat in &passthrough.caveats {
        text.push_str(" (");
        text.push_str(&passthrough_caveat(caveat));
        text.push(')');
    }
    text
}

pub(crate) fn passthrough_caveat(caveat: &audivane_protocol::ipc::PassthroughCaveat) -> String {
    use audivane_protocol::ipc::PassthroughCaveat::*;
    match caveat {
        UnknownSourcePrecision { format } => {
            format!("source precision unknown: {format} container")
        }
    }
}

/// The source rates that fall back ([`Status::upsampler_rates`]), one
/// line: `192 kHz light filter (estimate 171%)`; `None` when the request
/// runs at every rate.
pub(crate) fn per_rate_line(rows: &[audivane_protocol::ipc::RateAdmission]) -> Option<String> {
    let parts: Vec<String> = rows
        .iter()
        .filter_map(|r| Some(format!("{} {}", khz(r.source_rate), rate_fallback_text(r)?)))
        .collect();
    (!parts.is_empty()).then(|| format!("falls back at {}", parts.join(", ")))
}

/// What a source rate plays instead and why (`Recommended (too short here
/// (needs about 1,600 taps))`, `light filter (estimate 171%)`); `None`
/// when it plays the request.
pub(crate) fn rate_fallback_text(r: &audivane_protocol::ipc::RateAdmission) -> Option<String> {
    use audivane_protocol::ipc::{OverloadAction, RateFallbackCause};
    let f = r.fallback.as_ref()?;
    let what = match f.action {
        OverloadAction::Reverted => "last setting that ran",
        OverloadAction::Recommended => "Recommended",
        _ => "light filter",
    };
    let why = match f.cause {
        RateFallbackCause::Estimate => format!("estimate {:.0}%", r.load * 100.0),
        RateFallbackCause::Overload => "overloaded".into(),
        RateFallbackCause::Design => f
            .reason
            .clone()
            .unwrap_or_else(|| "the design does not build here".into()),
    };
    Some(format!("{what} ({why})"))
}

pub(crate) fn status_dispatch(client: &mut Client, json: bool) -> CtlResult<i32> {
    let value = client.call(Call::Status)?;
    if json {
        print_json(&value)?;
    } else {
        let status: audivane_protocol::ipc::Status = serde_json::from_value(value)?;
        let config: Option<EngineConfig> = client
            .call(Call::GetConfig)
            .ok()
            .and_then(|v| serde_json::from_value(v).ok());
        print_status(&status, config.as_ref())?;
        if let Some(meters) = client
            .call(Call::Meters)
            .ok()
            .and_then(|v| serde_json::from_value::<audivane_protocol::ipc::Meters>(v).ok())
        {
            println!(
                "clips:      {}  (peak [{:.1}] dBFS in, [{:.1}] dBFS out)",
                clip_line(&meters),
                meters.input_peak_db.first().copied().unwrap_or(-160.0),
                meters.peak_db.first().copied().unwrap_or(-160.0)
            );
            if let Some(limiter) = meters.limiter {
                println!(
                    "limiter:    {}  DAC headroom {:.1} dB (learned {:.1}), max reduction {:.2} dB, {} events",
                    if limiter.active { "active" } else { "off" },
                    limiter.headroom_db,
                    limiter.learned_db,
                    limiter.gain_reduction_db,
                    limiter.events
                );
            }
        }
    }
    Ok(0)
}

pub(crate) fn limiter(
    client: &mut Client,
    mode: Option<LimiterModeArg>,
    ceiling: Option<f64>,
    lookahead: Option<f64>,
    release: Option<f64>,
    json: bool,
) -> CtlResult<i32> {
    let config: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let mut limiter = config.chain.limiter;
    let changed = mode.is_some() || ceiling.is_some() || lookahead.is_some() || release.is_some();
    if let Some(mode) = mode {
        limiter.mode = match mode {
            LimiterModeArg::Off => audivane_protocol::LimiterMode::Off,
            LimiterModeArg::Limit => audivane_protocol::LimiterMode::Limit,
            LimiterModeArg::AutoHeadroom => audivane_protocol::LimiterMode::AutoHeadroom,
        };
    }
    if let Some(v) = ceiling {
        limiter.ceiling_dbfs = v;
    }
    if let Some(v) = lookahead {
        limiter.lookahead_ms = v;
    }
    if let Some(v) = release {
        limiter.release_ms = v;
    }
    if changed {
        client.call(Call::SetLimiter(limiter.clone()))?;
    }
    if json {
        print_json(&serde_json::to_value(&limiter)?)?;
    } else {
        println!(
            "limiter: {:?}, ceiling {:.2} dBFS, look-ahead {:.2} ms, release {:.1} ms",
            limiter.mode, limiter.ceiling_dbfs, limiter.lookahead_ms, limiter.release_ms
        );
    }
    Ok(0)
}

pub(crate) fn output_cmd(client: &mut Client, json: bool) -> CtlResult<i32> {
    let config: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let output = config.chain.output;
    if json {
        print_json(&serde_json::to_value(output)?)?;
    } else {
        println!("output: {} bits, {:?} dither", output.bits, output.dither);
    }
    Ok(0)
}

pub(crate) fn outputs(client: &mut Client, json: bool) -> CtlResult<i32> {
    let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
    if json {
        print_json(&serde_json::to_value(&st.outputs)?)?;
    } else {
        print_outputs(&st.outputs);
    }
    Ok(0)
}

pub(crate) fn now_playing(client: &mut Client, json: bool) -> CtlResult<i32> {
    let value = client.call(Call::NowPlaying)?;
    if json {
        print_json(&value)?;
    } else if let Some(now) =
        serde_json::from_value::<Option<audivane_protocol::ipc::NowPlaying>>(value)?
    {
        println!(
            "{}  [{}]",
            now.title.as_deref().unwrap_or("(no title)"),
            now.status
        );
        if let Some(artist) = &now.artist {
            println!("artist: {artist}");
        }
        if let Some(album) = &now.album {
            println!("album:  {album}");
        }
        let native = match (now.native_rate, now.native_bits) {
            (Some(rate), Some(bits)) => format!("{rate} Hz / {bits}-bit"),
            (Some(rate), None) => format!("{rate} Hz"),
            (None, Some(bits)) => format!("{bits}-bit"),
            (None, None) => "not reported".to_string(),
        };
        println!("native: {native}");
        println!("player: {}", now.player);
    } else {
        println!("nothing playing");
    }
    Ok(0)
}

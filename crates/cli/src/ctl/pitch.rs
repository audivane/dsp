//! Pitch and varispeed playback commands.

use super::*;
use audivane_protocol::ipc::{TUNING_TONAL_SECONDS, TuningState, TuningStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum PitchQualityArg {
    Low,
    High,
    Max,
}

impl From<PitchQualityArg> for PitchQuality {
    fn from(q: PitchQualityArg) -> Self {
        match q {
            PitchQualityArg::Low => Self::Low,
            PitchQualityArg::High => Self::High,
            PitchQualityArg::Max => Self::Max,
        }
    }
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct PitchArgs {
    #[command(subcommand)]
    pub action: Option<PitchAction>,
    /// Pitch shift in cents (-1200..=1200).
    #[arg(long, allow_hyphen_values = true, conflicts_with_all = ["semitones", "reference_hz", "target_hz", "off"])]
    pub cents: Option<f64>,
    /// Pitch shift in semitones (-12..=12).
    #[arg(long, allow_hyphen_values = true, conflicts_with_all = ["cents", "reference_hz", "target_hz", "off"])]
    pub semitones: Option<f64>,
    /// Reference frequency in Hz (e.g. 440); must be paired with --target-hz.
    #[arg(long, requires = "target_hz", conflicts_with = "off")]
    pub reference_hz: Option<f64>,
    /// Target frequency in Hz (e.g. 432); must be paired with --reference-hz.
    #[arg(long, requires = "reference_hz", conflicts_with = "off")]
    pub target_hz: Option<f64>,
    /// Quality preset.
    #[arg(long, value_enum)]
    pub quality: Option<PitchQualityArg>,
    /// Keep the formants (a voice's character) in place while the pitch
    /// moves; costs some CPU. Kept until `--no-preserve-formants`.
    #[arg(long, conflicts_with = "no_preserve_formants")]
    pub preserve_formants: bool,
    /// Let the formants move with the pitch again (the default).
    #[arg(long)]
    pub no_preserve_formants: bool,
    /// Turn pitch shifting off (reset to 0 cents).
    #[arg(long)]
    pub off: bool,
}

#[derive(Subcommand, Debug)]
pub enum PitchAction {
    /// Scan the playing source's tuning against A = 440 Hz and print it
    /// (about 8 to 20 seconds of music). Nothing is applied.
    Detect {
        /// Start the scan and return without waiting (read it later in
        /// `ctl status --json`, `tuning`).
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(Args, Debug)]
pub struct VarispeedArgs {
    /// Speed multiplier (0.5..=2.0), `on`, or `off`. Omit to inspect.
    #[arg(value_name = "SPEED|on|off", allow_hyphen_values = true)]
    pub value: Option<String>,
    /// Speed-change ramp duration in milliseconds (0..=10000; 0 uses the envelope minimum).
    #[arg(long, value_name = "MS", allow_hyphen_values = true)]
    pub ramp_ms: Option<f64>,
    /// Keep the pitch: the speed changes the tempo only (a time stretch,
    /// about 135 ms of delay). Kept until `--no-keep-pitch`.
    #[arg(long, conflicts_with = "no_keep_pitch")]
    pub keep_pitch: bool,
    /// Speed and pitch together again (tape-style varispeed).
    #[arg(long)]
    pub no_keep_pitch: bool,
}

pub(crate) fn format_varispeed(vs: &VarispeedStatus) -> String {
    let mut notes = Vec::new();
    if vs.keep_pitch {
        notes.push("keep pitch".to_string());
    }
    if vs.active {
        if (vs.target - vs.speed).abs() > 1e-6 || vs.ramping {
            let mut t = format!("target {}x", format_speed(vs.target));
            if vs.ramping {
                t.push_str(", ramping");
            }
            notes.push(t);
        }
        if (vs.requested - vs.target).abs() > 1e-6 {
            notes.push(format!("requested {}x", format_speed(vs.requested)));
        }
        if vs.fading {
            notes.push("fading".to_string());
        }
        if vs.speed_limit < 2.0 - 1e-9 {
            let cap = match vs.cap_reason {
                Some(reason) => format!(
                    "cap {}x ({})",
                    format_speed(vs.speed_limit),
                    wire_name(serde_json::to_value(reason))
                ),
                None => format!("cap {}x", format_speed(vs.speed_limit)),
            };
            notes.push(cap);
        }
        if let Some(held) = vs.held {
            notes.push(format!("held: {}", wire_name(serde_json::to_value(held))));
        }
        if vs.overload_hold != VarispeedOverloadHold::None {
            notes.push(format!(
                "overload hold: {}",
                wire_name(serde_json::to_value(vs.overload_hold))
            ));
        }
        if vs.latency_frames > 0.0 {
            notes.push(format!(
                "{:.1} frames{}",
                vs.latency_frames,
                if vs.latency_exact { "" } else { " est." }
            ));
        }
        if vs.underfeed_events > 0 {
            notes.push(format!(
                "{} underfeed{} ({} frames)",
                vs.underfeed_events,
                if vs.underfeed_events == 1 { "" } else { "s" },
                vs.underfeed_frames
            ));
        }
        if vs.short_cycles > 0 {
            notes.push(format!(
                "{} short cycle{}",
                vs.short_cycles,
                if vs.short_cycles == 1 { "" } else { "s" }
            ));
        }
        if let Some(err) = &vs.error {
            notes.push(format!("error: {err}"));
        }
        if notes.is_empty() {
            format!("{}x", format_speed(vs.speed))
        } else {
            format!("{}x ({})", format_speed(vs.speed), notes.join(", "))
        }
    } else if vs.enabled {
        notes.push(format!("requested {}x", format_speed(vs.requested)));
        notes.push("inactive".to_string());
        if vs.overload_hold != VarispeedOverloadHold::None {
            notes.push(format!(
                "overload hold: {}",
                wire_name(serde_json::to_value(vs.overload_hold))
            ));
        }
        if let Some(err) = &vs.error {
            notes.push(format!("error: {err}"));
        }
        format!("on ({})", notes.join(", "))
    } else {
        if vs.overload_hold != VarispeedOverloadHold::None {
            notes.push(format!(
                "overload hold: {}",
                wire_name(serde_json::to_value(vs.overload_hold))
            ));
        }
        if let Some(err) = &vs.error {
            notes.push(format!("error: {err}"));
        }
        if notes.is_empty() {
            "off".to_string()
        } else {
            format!("off ({})", notes.join(", "))
        }
    }
}

pub(crate) fn describe_pitch(p: &PitchConfig) -> String {
    if !p.is_active() {
        return "pitch off".to_string();
    }
    let quality = match p.quality {
        PitchQuality::Low => "low",
        PitchQuality::High => "high",
        PitchQuality::Max => "max",
    };
    let quality = if p.preserve_formants {
        format!("{quality}, formants kept")
    } else {
        quality.to_string()
    };
    let cents = p.effective_cents();
    if let (Some(r), Some(t)) = (p.reference_hz, p.target_hz) {
        format!("pitch {cents:+.2} cents ({r} -> {t} Hz, {quality})")
    } else if let Some(st) = p.semitones {
        format!("pitch {cents:+.2} cents ({st:+} st, {quality})")
    } else {
        format!("pitch {cents:+.2} cents ({quality})")
    }
}

pub(crate) fn format_tuning(t: &TuningStatus) -> String {
    let progress = format!(
        "{:.1} of {TUNING_TONAL_SECONDS:.0} tonal seconds in {:.1} s",
        t.seconds, t.source_seconds
    );
    match (t.state, t.cents) {
        (TuningState::Listening, _) => format!("listening ({progress})"),
        (TuningState::Found, Some(cents)) => {
            let a = 440.0 * 2f64.powf(cents / 1200.0);
            format!(
                "A = {a:.2} Hz ({cents:+.2} cents, confidence {:.2}); to play it at 440: \
                 ctl pitch --reference-hz {a:.2} --target-hz 440",
                t.confidence
            )
        }
        (TuningState::Found | TuningState::Unclear, _) => format!(
            "unclear (confidence {:.2}, {progress}): too little steady pitched music, \
             competing tunings, or a tuning near a quarter tone",
            t.confidence
        ),
        (TuningState::Stale, _) => {
            "stale: the source reset, changed or went quiet since; run `ctl pitch detect` again"
                .to_string()
        }
    }
}

fn detect_tuning(client: &mut Client, no_wait: bool, json: bool) -> CtlResult<i32> {
    let scan: u64 = serde_json::from_value(client.call(Call::DetectTuning)?)?;
    let started = std::time::Instant::now();
    let mut last = String::new();
    loop {
        let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
        let tuning = st.tuning.filter(|t| t.scan == scan);
        let done = no_wait
            || tuning
                .as_ref()
                .is_some_and(|t| t.state != TuningState::Listening)
            || started.elapsed() > Duration::from_secs(120);
        if done {
            if json {
                print_json(&serde_json::to_value(&tuning)?)?;
            } else {
                match &tuning {
                    Some(t) => println!("tuning: {}", format_tuning(t)),
                    None => println!("tuning: scan {scan} started"),
                }
            }
            let found = tuning.is_some_and(|t| t.state == TuningState::Found);
            return Ok(if found || no_wait { 0 } else { 1 });
        }
        if !json && std::io::stderr().is_terminal() {
            let line = tuning.as_ref().map(format_tuning).unwrap_or_default();
            if line != last {
                eprintln!("tuning: {line}");
                last = line;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub(crate) fn pitch(client: &mut Client, args: PitchArgs, json: bool) -> CtlResult<i32> {
    if let Some(PitchAction::Detect { no_wait }) = args.action {
        return detect_tuning(client, no_wait, json);
    }
    let cfg: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let mut pitch = cfg.chain.pitch;
    let mut changed = false;
    if args.off {
        pitch = PitchConfig {
            quality: pitch.quality,
            preserve_formants: pitch.preserve_formants,
            ..Default::default()
        };
        changed = true;
    } else if let Some(cents) = args.cents {
        pitch.enabled = true;
        pitch.cents = cents;
        pitch.semitones = None;
        pitch.reference_hz = None;
        pitch.target_hz = None;
        changed = true;
    } else if let Some(semitones) = args.semitones {
        pitch.enabled = true;
        pitch.cents = 0.0;
        pitch.semitones = Some(semitones);
        pitch.reference_hz = None;
        pitch.target_hz = None;
        changed = true;
    } else if let (Some(ref_hz), Some(tgt_hz)) = (args.reference_hz, args.target_hz) {
        pitch.enabled = true;
        pitch.cents = 0.0;
        pitch.semitones = None;
        pitch.reference_hz = Some(ref_hz);
        pitch.target_hz = Some(tgt_hz);
        changed = true;
    }
    if let Some(quality) = args.quality {
        pitch.quality = quality.into();
        changed = true;
    }
    if args.preserve_formants || args.no_preserve_formants {
        pitch.preserve_formants = args.preserve_formants;
        changed = true;
    }
    if changed {
        client.call(Call::SetPitch(pitch.clone()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&pitch)?);
    } else {
        println!("{}", describe_pitch(&pitch));
    }
    Ok(0)
}

pub(crate) fn varispeed(client: &mut Client, args: VarispeedArgs, json: bool) -> CtlResult<i32> {
    if let Some(ms) = args.ramp_ms
        && !ms.is_finite()
    {
        bail!("invalid --ramp-ms value {ms}: expected a finite number between 0 and 10000");
    }
    let keep_pitch = match (args.keep_pitch, args.no_keep_pitch) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    let status: VarispeedStatus = match args.value.as_deref().map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("off") => {
            if args.ramp_ms.is_some() {
                bail!("--ramp-ms cannot be used with `off`");
            }
            if keep_pitch == Some(true) {
                bail!("--keep-pitch cannot be used with `off`");
            }
            serde_json::from_value(client.call(Call::SetVarispeed {
                enabled: Some(false),
                speed: None,
                ramp_ms: None,
                keep_pitch,
            })?)?
        }
        Some(v) if v.eq_ignore_ascii_case("on") => {
            serde_json::from_value(client.call(Call::SetVarispeed {
                enabled: Some(true),
                speed: None,
                ramp_ms: args.ramp_ms,
                keep_pitch,
            })?)?
        }
        Some(v) => {
            let speed: f64 = match v.parse::<f64>() {
                Ok(s) if s.is_finite() => s,
                _ => bail!(
                    "invalid varispeed value {v:?}: expected a speed between 0.5 and 2.0, `on`, or `off`"
                ),
            };
            serde_json::from_value(client.call(Call::SetVarispeed {
                enabled: Some(true),
                speed: Some(speed),
                ramp_ms: args.ramp_ms,
                keep_pitch,
            })?)?
        }
        None => {
            if args.ramp_ms.is_some() || keep_pitch.is_some() {
                serde_json::from_value(client.call(Call::SetVarispeed {
                    enabled: None,
                    speed: None,
                    ramp_ms: args.ramp_ms,
                    keep_pitch,
                })?)?
            } else {
                let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
                st.varispeed
                    .unwrap_or_else(|| VarispeedStatus::from_config(&VarispeedConfig::default()))
            }
        }
    };
    if json {
        print_json(&serde_json::to_value(&status)?)?;
    } else {
        println!("varispeed: {}", format_varispeed(&status));
    }
    Ok(0)
}

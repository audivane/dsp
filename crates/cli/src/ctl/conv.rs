//! Convolution chain commands and response output.

use super::*;

#[derive(Subcommand, Debug)]
pub enum ConvCommand {
    /// Replace the convolution chain with one or more WAV impulse responses (or --off).
    /// `IN:OUT[:CH]=PATH` gives a filter-matrix entry (from input channel IN
    /// to output OUT; channel CH of the WAV, else a mono file); a run of
    /// entries is one matrix item, e.g. `0:0=sub_L.wav 1:0=sub_R.wav`.
    Set {
        #[arg(value_name = "IR.wav | IN:OUT[:CH]=IR.wav")]
        files: Vec<PathBuf>,
        /// Remove convolution instead.
        #[arg(long)]
        off: bool,
        /// Extra gain for the IR(s), in dB.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gain_db: f64,
        /// Optional display name (for single-IR set).
        #[arg(long)]
        name: Option<String>,
    },
    /// Append a WAV impulse response to the convolution chain, or a filter
    /// matrix given as `IN:OUT[:CH]=PATH` entries.
    Add {
        #[arg(value_name = "IR.wav | IN:OUT[:CH]=IR.wav", required = true)]
        files: Vec<PathBuf>,
        /// Extra gain for the IR, in dB.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gain_db: f64,
        /// Optional display name.
        #[arg(long)]
        name: Option<String>,
        /// Add in disabled state.
        #[arg(long)]
        disabled: bool,
    },
    /// Remove an impulse response by index (0-based), name, or path.
    Remove { target: String },
    /// Enable an impulse response by index (0-based), name, or path.
    Enable { target: String },
    /// Disable an impulse response by index (0-based), name, or path.
    Disable { target: String },
    /// List configured impulse responses, and the guards' warnings.
    List,
    /// Remove all impulse responses from the convolution chain.
    Clear,
    /// Show the frequency response of the convolution: each enabled item
    /// and the combined result per output, at the graph rate.
    Response {
        /// A follower's own chain (default: the master).
        #[arg(long)]
        device: Option<String>,
        /// The A/B side (default: a).
        #[arg(long, value_enum)]
        side: Option<ConvSideArg>,
    },
    /// Show or set the convolution guards: the boost cap (a chain whose
    /// convolution boosts more on any output is refused), the binaural cap
    /// (the same for a measured binaural crossfeed's responses) and the
    /// subsonic limit (a warning for gain below it).
    Safety {
        /// The most the convolution may boost on any output, dB (0..=24).
        #[arg(long)]
        max_boost_db: Option<f64>,
        /// The most a measured binaural crossfeed may boost on either ear,
        /// dB (0..=30).
        #[arg(long)]
        binaural_max_boost_db: Option<f64>,
        /// Warn about gain below this frequency, Hz (5..=60).
        #[arg(long)]
        subsonic_hz: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ConvSideArg {
    A,
    B,
}

pub(crate) fn summarize_conv(convs: &[ConvolutionConfig]) -> String {
    if convs.is_empty() {
        return "off".to_string();
    }
    let enabled = convs.iter().filter(|c| c.enabled).count();
    let names: Vec<String> = convs
        .iter()
        .map(|c| {
            let label = crate::conv_args::conv_label(c);
            if c.enabled {
                label
            } else {
                format!("{label} (off)")
            }
        })
        .collect();
    format!("{enabled}/{} enabled [{}]", convs.len(), names.join(", "))
}

/// The convolution warnings of follower `device`'s own chain.
pub(crate) fn follower_warnings(
    warnings: &[audivane_protocol::ipc::ConvWarning],
    device: &str,
) -> Vec<String> {
    warnings
        .iter()
        .filter(|w| w.device.as_deref() == Some(device))
        .map(|w| w.message.clone())
        .collect()
}

/// The convolution guards' settings and the warnings status reports.
pub(crate) fn print_conv_guards(client: &mut Client, cfg: &EngineConfig) -> CtlResult<()> {
    let safety = cfg.convolution_safety;
    println!(
        "guards: boost cap {:+.1} dB, binaural cap {:+.1} dB, subsonic limit {} Hz",
        safety.max_boost_db, safety.binaural_max_boost_db, safety.subsonic_hz
    );
    let status: Status = serde_json::from_value(client.call(Call::Status)?)?;
    if status.conv_warnings.is_empty() {
        println!("warnings: none");
    }
    for w in &status.conv_warnings {
        println!("warning: {}", w.message);
    }
    Ok(())
}

pub(crate) fn print_conv_list(convs: &[ConvolutionConfig]) {
    if convs.is_empty() {
        println!("convolution: off");
        return;
    }
    for (i, c) in convs.iter().enumerate() {
        let state = if c.enabled { "on " } else { "off" };
        let files = crate::conv_args::conv_files(c);
        let label = match &c.name {
            Some(n) => format!("{n} ({files})"),
            None => files,
        };
        println!("[{i}] {state}  {label}  gain {:+.2} dB", c.gain_db);
    }
}

pub(crate) fn find_conv_index(convs: &[ConvolutionConfig], target: &str) -> CtlResult<usize> {
    if let Ok(idx) = target.parse::<usize>() {
        if idx < convs.len() {
            return Ok(idx);
        }
        bail!(
            "convolution index {idx} out of range (have {} IRs)",
            convs.len()
        );
    }
    if let Some(idx) = convs
        .iter()
        .position(|c| c.name.as_deref() == Some(target) || c.ir_path.to_str() == Some(target))
    {
        return Ok(idx);
    }
    bail!("no convolution IR matches {target:?}");
}

/// The frequencies `conv response` prints, Hz.
pub(crate) const CONV_RESPONSE_AT: [f64; 7] =
    [20.0, 50.0, 100.0, 500.0, 1_000.0, 5_000.0, 15_000.0];

pub(crate) fn conv_curve_name(c: &audivane_protocol::ipc::ConvResponseCurve) -> String {
    let ch = |n: u32| match n {
        0 => "L".to_string(),
        1 => "R".to_string(),
        n => format!("ch{n}"),
    };
    match (c.input, c.output) {
        (Some(i), Some(o)) if i == o => ch(o),
        (Some(i), Some(o)) => format!("{}→{}", ch(i), ch(o)),
        (None, Some(o)) => ch(o),
        _ => "all".into(),
    }
}

pub(crate) fn print_conv_curve(
    name: &str,
    freqs: &[f32],
    c: &audivane_protocol::ipc::ConvResponseCurve,
) {
    let at = |f: f64| {
        freqs
            .iter()
            .enumerate()
            .min_by(|a, b| {
                (f64::from(*a.1) - f)
                    .abs()
                    .total_cmp(&(f64::from(*b.1) - f).abs())
            })
            .map(|(i, _)| i)
    };
    let mut cells = Vec::new();
    for f in CONV_RESPONSE_AT {
        if let Some(i) = at(f).filter(|&i| (f64::from(freqs[i]) / f).log2().abs() < 0.1) {
            cells.push(format!("{:+.1}", c.mag_db[i]));
        } else {
            cells.push("-".into());
        }
    }
    let (lo, hi) = c
        .mag_db
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &m| {
            (lo.min(m), hi.max(m))
        });
    println!(
        "  {name:<28} {}   range {lo:+.1}..{hi:+.1} dB",
        cells
            .iter()
            .map(|c| format!("{c:>6}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
}

pub(crate) fn print_conv_response(r: &audivane_protocol::ipc::ConvResponse) {
    let who = r.device.as_deref().unwrap_or("master");
    let side = match r.side {
        AbSide::A => "",
        AbSide::B => ", A/B side B",
    };
    println!(
        "convolution response ({who}{side}) at {} Hz: combined {} taps",
        r.rate_hz, r.combined_taps
    );
    if r.items.is_empty() {
        println!("  no enabled filters");
        return;
    }
    let head: Vec<String> = CONV_RESPONSE_AT
        .iter()
        .map(|&f| {
            if f >= 1000.0 {
                format!("{:>5}k", f / 1000.0)
            } else {
                format!("{f:>6}")
            }
        })
        .collect();
    println!("  {:<28} {} (dB)", "Hz", head.join(" "));
    for item in &r.items {
        for c in &item.curves {
            let name = format!("[{}] {} {}", item.index, item.label, conv_curve_name(c));
            print_conv_curve(&name, &r.freqs_hz, c);
        }
    }
    for c in &r.outputs {
        print_conv_curve(&format!("combined {}", conv_curve_name(c)), &r.freqs_hz, c);
    }
}

pub(crate) fn conv_dispatch(
    client: &mut Client,
    command: ConvCommand,
    json: bool,
) -> CtlResult<i32> {
    match command {
        ConvCommand::Set {
            files,
            off,
            gain_db,
            name,
        } => {
            if off {
                if !files.is_empty() {
                    bail!("give impulse response files or --off, not both");
                }
                client.call(Call::SetConvolution(Vec::new()))?;
                println!("convolution cleared");
            } else {
                if files.is_empty() {
                    bail!("give at least one impulse response WAV or --off");
                }
                let convs = crate::conv_args::conv_items(&files, gain_db, name.as_deref())?;
                if convs.len() > 1 && name.is_some() {
                    bail!(
                        "--name can only be used with a single item; use `conv add` for named entries"
                    );
                }
                let n = convs.len();
                let what = crate::conv_args::conv_files(&convs[0]);
                let matrix = convs[0].matrix.is_some();
                let reply = client.call(Call::SetConvolution(convs))?;
                if n == 1 && matrix {
                    println!("convolution set to a filter matrix: {what}");
                } else if n == 1 {
                    println!("convolution set from {what}");
                } else {
                    println!("convolution set ({n} IRs)");
                }
                print_notes(&reply);
            }
        }
        ConvCommand::Add {
            files,
            gain_db,
            name,
            disabled,
        } => {
            let mut items = crate::conv_args::conv_items(&files, gain_db, name.as_deref())?;
            if items.len() != 1 {
                bail!("give one IR, or the entries of one filter matrix");
            }
            let mut item = items.remove(0);
            item.enabled = !disabled;
            let what = crate::conv_args::conv_files(&item);
            let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            current.chain.convolution.push(item);
            let idx = current.chain.convolution.len() - 1;
            let reply = client.call(Call::SetConvolution(current.chain.convolution))?;
            println!("added convolution IR [{idx}] {what}");
            print_notes(&reply);
        }
        ConvCommand::Remove { target } => {
            let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let idx = find_conv_index(&current.chain.convolution, &target)?;
            let removed = current.chain.convolution.remove(idx);
            let reply = client.call(Call::SetConvolution(current.chain.convolution))?;
            println!(
                "removed convolution IR [{idx}] {}",
                crate::conv_args::conv_files(&removed)
            );
            print_notes(&reply);
        }
        ConvCommand::Enable { target } => {
            let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let idx = find_conv_index(&current.chain.convolution, &target)?;
            current.chain.convolution[idx].enabled = true;
            let what = crate::conv_args::conv_files(&current.chain.convolution[idx]);
            let reply = client.call(Call::SetConvolution(current.chain.convolution))?;
            println!("enabled convolution IR [{idx}] {what}");
            print_notes(&reply);
        }
        ConvCommand::Disable { target } => {
            let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let idx = find_conv_index(&current.chain.convolution, &target)?;
            current.chain.convolution[idx].enabled = false;
            let what = crate::conv_args::conv_files(&current.chain.convolution[idx]);
            let reply = client.call(Call::SetConvolution(current.chain.convolution))?;
            println!("disabled convolution IR [{idx}] {what}");
            print_notes(&reply);
        }
        ConvCommand::List => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            if json {
                print_json(&serde_json::to_value(&current.chain.convolution)?)?;
            } else {
                print_conv_list(&current.chain.convolution);
                print_conv_guards(client, &current)?;
            }
        }
        ConvCommand::Safety {
            max_boost_db,
            binaural_max_boost_db,
            subsonic_hz,
        } => {
            let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            if max_boost_db.is_none() && binaural_max_boost_db.is_none() && subsonic_hz.is_none() {
                if json {
                    print_json(&serde_json::to_value(current.convolution_safety)?)?;
                } else {
                    print_conv_guards(client, &current)?;
                }
            } else {
                let safety = &mut current.convolution_safety;
                if let Some(v) = max_boost_db {
                    safety.max_boost_db = v;
                }
                if let Some(v) = binaural_max_boost_db {
                    safety.binaural_max_boost_db = v;
                }
                if let Some(v) = subsonic_hz {
                    safety.subsonic_hz = v;
                }
                let safety = *safety;
                let reply = client.call(Call::SetConvolutionSafety(safety))?;
                println!(
                    "convolution guards: boost cap {:+.1} dB, binaural cap {:+.1} dB, \
                         subsonic limit {} Hz",
                    safety.max_boost_db, safety.binaural_max_boost_db, safety.subsonic_hz
                );
                print_notes(&reply);
            }
        }
        ConvCommand::Response { device, side } => {
            let value = client.call(Call::ConvResponse {
                side: side.map(|s| match s {
                    ConvSideArg::A => AbSide::A,
                    ConvSideArg::B => AbSide::B,
                }),
                device: device.clone(),
            })?;
            let response: audivane_protocol::ipc::ConvResponse = serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&response)?);
            } else {
                print_conv_response(&response);
            }
        }
        ConvCommand::Clear => {
            client.call(Call::SetConvolution(Vec::new()))?;
            println!("convolution cleared");
        }
    }
    Ok(0)
}

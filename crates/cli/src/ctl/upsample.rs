//! Upsampling settings, filter designs and response output.

use super::*;

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct UpsampleArgs {
    #[command(subcommand)]
    pub command: Option<UpsampleCommand>,
    #[command(flatten)]
    pub set: UpsampleSetArgs,
}

#[derive(Subcommand, Debug)]
pub enum UpsampleCommand {
    /// Measure the response of the engine's own upsampler filter.
    Response(UpsampleResponseArgs),
}

#[derive(Subcommand, Debug)]
pub enum DesignCommand {
    /// Print the design a preset (or `recommended`) expands to, as JSON for
    /// `upsample --design`.
    Resolve {
        #[arg(value_name = "PRESET")]
        preset: String,
    },
    /// Check a design JSON file (`-` reads stdin) without designing its
    /// kernel: its fields, and its plan at each allowed source rate. Exits
    /// 1 when the design is refused.
    Check(DesignCheckArgs),
}

#[derive(Args, Debug)]
pub struct DesignCheckArgs {
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
    /// Check against this integer ratio instead of chain A's target.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=64), conflicts_with_all = ["max_rate", "max_rate_any", "out_rate"])]
    pub ratio: Option<u32>,
    /// Check against this power-of-two maximum output rate.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with_all = ["max_rate_any", "out_rate"])]
    pub max_rate: Option<u32>,
    /// Check against this maximum output rate in either rate family.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "out_rate")]
    pub max_rate_any: Option<u32>,
    /// Check against this one output rate.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub out_rate: Option<u32>,
    /// Check at this source rate only (default: every allowed rate).
    #[arg(long)]
    pub rate: Option<u32>,
}

#[derive(Args, Debug)]
pub struct UpsampleResponseArgs {
    /// Source (graph) rate; default is the daemon's current graph rate, else
    /// 44100 Hz.
    #[arg(long, value_parser = clap::value_parser!(u32).range(8_000..=3_072_000))]
    pub rate: Option<u32>,
}

#[derive(Args, Debug)]
pub struct UpsampleSetArgs {
    /// Integer ratio of the source rate (e.g. 4).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=64), conflicts_with_all = ["max_rate", "max_rate_any", "out_rate", "off"])]
    pub ratio: Option<u32>,
    /// Highest output rate to reach with a power-of-two ratio.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with_all = ["max_rate_any", "out_rate", "off"])]
    pub max_rate: Option<u32>,
    /// Highest output rate the DAC plays, in either rate family (44.1k
    /// sources may then resample to a 48k-family rate).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with_all = ["out_rate", "off"])]
    pub max_rate_any: Option<u32>,
    /// One explicit output rate for every source rate (fractional or
    /// decimating where needed, e.g. 48000).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "off")]
    pub out_rate: Option<u32>,
    /// Disable upsampling.
    #[arg(long)]
    pub off: bool,
    /// Kernel length at the output rate (1 ..= 8M).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=MAX_KERNEL_TAPS as u64))]
    pub taps: Option<u64>,
    /// Filter phase.
    #[arg(long, value_enum)]
    pub phase: Option<PhaseArg>,
    /// Kaiser window beta (0..40).
    #[arg(long)]
    pub beta: Option<f64>,
    /// Cutoff as a fraction of the input Nyquist ((0, 1]).
    #[arg(long)]
    pub cutoff: Option<f64>,
    /// How the cutoff frequency is chosen.
    #[arg(long, value_enum)]
    pub cutoff_mode: Option<CutoffModeArg>,
    /// What --taps counts: output-rate taps, or taps per input sample (the
    /// kernel then lasts the same time at every ratio).
    #[arg(long, value_enum)]
    pub taps_unit: Option<TapsUnitArg>,
    /// Intermediate phase blend: 0 = minimum, 1 = linear (implies
    /// --phase intermediate).
    #[arg(long)]
    pub phase_mix: Option<f64>,
    /// Automatic taps against an explicit amplitude-error budget in dB.
    #[arg(long, conflicts_with_all = ["auto_taps_match_output", "manual_taps"])]
    pub auto_taps_db: Option<f64>,
    /// Automatic taps matching the output word length and dither.
    #[arg(long, conflicts_with = "manual_taps")]
    pub auto_taps_match_output: bool,
    /// Disable automatic taps and return to manual or band mode.
    #[arg(long)]
    pub manual_taps: bool,
    /// Band design: end of the passband, a fraction of the source Nyquist
    /// (`0.908`) or a frequency in Hz that stays put at every source rate
    /// (`20k`, `20kHz`, `20000Hz`; a plain number above 1.5 is Hz too). A
    /// frequency that does not fit the band at a rate falls back to the
    /// band's fraction there (implies --cutoff-mode band).
    #[arg(long, value_parser = parse_passband_end)]
    pub passband_end: Option<PassbandEnd>,
    /// Band design: start of the stopband, fraction of the source Nyquist
    /// (implies --cutoff-mode band).
    #[arg(long)]
    pub stopband_start: Option<f64>,
    /// Band design: stopband attenuation in dB (implies --cutoff-mode band).
    #[arg(long)]
    pub attenuation: Option<f64>,
    /// Pass the input samples through unchanged (Nyquist filter; linear
    /// phase, cutoff 1.0). `--preserve-samples false` turns it off.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub preserve_samples: Option<bool>,
    /// Window of the windowed sinc.
    #[arg(long, value_enum)]
    pub window: Option<WindowArg>,
    /// Tukey window: tapered fraction of each half of the kernel (0..1].
    #[arg(long)]
    pub taper: Option<f64>,
    /// Select a named filter preset (including `recommended`), or `none` to
    /// clear it.
    #[arg(long, value_name = "NAME", conflicts_with_all = ["manual", "design"])]
    pub preset: Option<String>,
    /// Load a custom filter design from a JSON file.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["preset", "manual"])]
    pub design: Option<PathBuf>,
    /// Clear the active filter preset and return to custom settings.
    #[arg(long)]
    pub manual: bool,
    /// List the built-in upsampler filter presets.
    #[arg(long)]
    pub list_presets: bool,
}

// ---------------------------------------------------------------- output

pub(crate) fn print_design_check(check: &audivane_protocol::ipc::DesignCheck) {
    for e in &check.errors {
        println!("refused {}: {}", e.path, e.message);
    }
    if let Some(a) = &check.advice
        && a.applied
    {
        println!("applied where it builds: {}", a.message);
    }
    for n in &check.notes {
        match &n.plays {
            Some(plays) => println!(
                "{} Hz plays {} ({}): {}",
                n.source_rate,
                plays_name(plays),
                n.path,
                n.message
            ),
            None => println!("{} Hz ({}): {}", n.source_rate, n.path, n.message),
        }
    }
    if let Some(a) = &check.advice {
        for f in &a.fixes {
            println!("fix: {}", f.label);
        }
        for d in &a.details {
            println!("detail {} Hz ({}): {}", d.source_rate, d.ratio, d.message);
        }
    }
    for p in &check.plans {
        let plan = &p.plan;
        let taps = if plan.grid_taps == 0 {
            "fixed filters".to_string()
        } else {
            format!(
                "{}{} taps on the x{} grid",
                if plan.grid_taps_exact { "" } else { "~" },
                plan.grid_taps,
                plan.grid_up
            )
        };
        let cpu = plan
            .cpu_load
            .map_or_else(String::new, |l| format!(", CPU {:.1} %", 100.0 * l));
        let path = plan.bridge.map_or_else(String::new, |bridge| {
            let output = p.ratio.output_rate(p.source_rate).unwrap_or(p.source_rate);
            format!(
                ", x{} to {} Hz to {output} Hz",
                plan.grid_up, bridge.intermediate_rate
            )
        });
        println!(
            "{} Hz ({}): {taps}{path}, design memory {:.1} MB, resident {:.1} MB{cpu}",
            p.source_rate,
            p.ratio,
            plan.workspace_bytes as f64 / 1e6,
            plan.resident_bytes as f64 / 1e6,
        );
    }
    if check.errors.is_empty() && check.plans.is_empty() {
        println!("ok (the target does not upsample at the checked rates)");
    }
}

pub(crate) fn print_upsampler_response(response: &audivane_protocol::ipc::UpsamplerResponse) {
    let phase = match response.phase {
        audivane_protocol::FilterPhase::Linear => "linear",
        audivane_protocol::FilterPhase::Minimum => "minimum",
        audivane_protocol::FilterPhase::Intermediate => "intermediate",
    };
    if let Some(preset) = response.preset {
        println!(
            "upsampler: {} Hz -> {} Hz ({}), preset {}, {} taps, {} phase",
            response.source_rate,
            response.output_rate,
            response.rate_ratio,
            preset.name(),
            response.taps,
            phase
        );
    } else {
        println!(
            "upsampler: {} Hz -> {} Hz ({}), {} taps, {} phase, {:?} window",
            response.source_rate,
            response.output_rate,
            response.rate_ratio,
            response.taps,
            phase,
            response.filter_window
        );
    }
    if response.rate_ratio.is_unity() {
        println!("response:  flat (upsampling off)");
        println!("impulse:   [1.0]");
        return;
    }
    if let Some(plan) = &response.plan
        && let Some(bridge) = plan.bridge
    {
        println!(
            "path:      {} Hz x{} to {} Hz to {} Hz ({} bridge taps)",
            response.source_rate,
            plan.grid_up,
            bridge.intermediate_rate,
            response.output_rate,
            bridge.taps,
        );
    }
    println!(
        "samples:   leak {:.1} dB at the input sample instants{}",
        response.sample_leak_db,
        if response.sample_leak_db < -250.0 {
            " (passes the input samples through)"
        } else {
            ""
        }
    );
    if response.preset.is_none() {
        println!(
            "cutoff:    {:.6} of the lower Nyquist ({:.1} Hz)",
            response.effective_cutoff,
            response.effective_cutoff * f64::from(response.source_rate.min(response.output_rate))
                / 2.0
        );
    }
    println!(
        "passband:  ripple {:.4} dB, -0.1 dB at {:.0} Hz, -3 dB at {:.0} Hz",
        response.passband_ripple_db, response.minus_0_1_db_hz, response.minus_3_db_hz
    );
    println!(
        "stopband:  {:.1} dB from {:.0} Hz (source Nyquist {:.0} Hz)",
        response.stopband_atten_db,
        response.stopband_start_hz,
        f64::from(response.source_rate) / 2.0
    );
    println!(
        "latency:   {} samples at {} Hz ({:.3} ms)",
        response.latency_samples,
        response.output_rate,
        response.latency_samples as f64 * 1000.0 / f64::from(response.output_rate)
    );
    println!(
        "impulse:   {} samples around peak {}",
        response.impulse.len(),
        response.impulse_peak
    );
    if !response.crossings.is_empty() {
        let list: Vec<String> = response
            .crossings
            .iter()
            .map(|c| format!("{} dB {:.3} Hz", c.level_db, c.freq_hz))
            .collect();
        println!("crossings: {}", list.join(", "));
    }
}

pub(crate) fn describe_upsampler(up: &UpsamplerConfig) -> String {
    let target = match up.target {
        RateTarget::Off => "upsampling off".to_string(),
        RateTarget::Ratio(ratio) => format!("upsampling x{ratio}"),
        RateTarget::MaxRate(max) => format!("upsampling up to {max} Hz"),
        RateTarget::MaxRateAny(max) => format!("resampling up to {max} Hz (any rate family)"),
        RateTarget::Rate(rate) => format!("resampling to {rate} Hz"),
    };
    if let Some(preset) = &up.preset {
        return format!("{target} (preset {preset})");
    }
    let Some(stored) = &up.design else {
        return format!("{target} (preset recommended)");
    };
    if let audivane_protocol::FilterDesign::Kernel(k) = &stored.design
        && k.numerics.path == audivane_protocol::design::ArithmeticPath::Standard
        && let Some(m) = editable_config(k)
    {
        let phase = match m.phase {
            FilterPhase::Intermediate => format!("intermediate phase (mix {})", m.phase_mix),
            other => format!("{other:?} phase"),
        };
        let mut extras = String::new();
        if m.preserve_samples {
            extras.push_str(", keeps the input samples");
        }
        match m.window {
            WindowKind::Kaiser => {}
            WindowKind::Gaussian => extras.push_str(", Gaussian window"),
            WindowKind::Tukey => extras.push_str(&format!(", Tukey window (taper {})", m.taper)),
        }
        let taps = match m.taps_unit {
            TapsUnit::Output => format!("{} taps", m.taps),
            TapsUnit::Input => format!("{} taps per input sample", m.taps),
        };
        if let Some(budget) = m.auto_taps {
            let budget = match budget {
                audivane_protocol::FilterErrorBudget::Db(a) => format!("{a} dB"),
                audivane_protocol::FilterErrorBudget::MatchOutput => "matches output".into(),
            };
            return format!(
                "{target} (automatic taps: {budget}, passband to {}, stopband from {}, {phase}{extras})",
                passband_text(&m.band),
                m.band.stopband_start
            );
        }
        return match m.cutoff_mode {
            CutoffMode::Fraction => format!(
                "{target} ({taps}, {phase}, beta {}, cutoff {}{extras})",
                m.kaiser_beta, m.cutoff
            ),
            CutoffMode::NyquistStop => format!(
                "{target} ({taps}, {phase}, beta {}, stop at Nyquist{extras})",
                m.kaiser_beta
            ),
            CutoffMode::Band => format!(
                "{target} (band: passband to {}, stopband from {}, {} dB, {phase}{extras})",
                passband_text(&m.band),
                m.band.stopband_start,
                m.band.attenuation_db
            ),
        };
    }
    let based = match &stored.based_on {
        Some(name) => format!(", based on {name}"),
        None => String::new(),
    };
    format!("{target} (custom {}{based})", stored.design.kind_name())
}

/// A band's passband end as `upsample` prints it: the fraction, or the
/// frequency and the fraction it falls back to.
pub(crate) fn passband_text(band: &audivane_protocol::BandSpec) -> String {
    match band.passband_end_hz {
        Some(hz) => format!("{hz} Hz ({} where it does not fit)", band.passband_end),
        None => band.passband_end.to_string(),
    }
}

/// The Custom builder's fields of a `standard` design for editing: the
/// stepped values at 44.1 kHz, the band as the design holds it (a passband
/// end in Hz kept, not converted).
pub(crate) fn editable_config(
    k: &audivane_protocol::design::KernelDesign,
) -> Option<audivane_dsp_core::upsampling::design::paths::standard::ManualConfig> {
    let mut m =
        audivane_dsp_core::upsampling::design::paths::standard::legacy_config(k, 44_100).ok()?;
    if let Some(b) = audivane_dsp_core::upsampling::design::band_of(
        &audivane_protocol::FilterDesign::Kernel(k.clone()),
    ) {
        m.band = *b;
    }
    Some(m)
}

/// A `--passband-end` value: a fraction of the Nyquist or a frequency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PassbandEnd {
    Fraction(f64),
    Hz(f64),
}

/// `0.908` is a fraction; `20k`, `20kHz`, `20000Hz` and a plain number
/// above 1.5 (the largest band edge) are frequencies.
pub(crate) fn parse_passband_end(s: &str) -> Result<PassbandEnd, String> {
    let t = s.trim().to_ascii_lowercase();
    let (num, scale, unit) = if let Some(n) = t.strip_suffix("khz") {
        (n, 1000.0, true)
    } else if let Some(n) = t.strip_suffix('k') {
        (n, 1000.0, true)
    } else if let Some(n) = t.strip_suffix("hz") {
        (n, 1.0, true)
    } else {
        (t.as_str(), 1.0, false)
    };
    let v: f64 = num
        .trim()
        .parse()
        .map_err(|_| format!("{s:?} is not a fraction (0.908) or a frequency (20k)"))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(format!("{s:?} must be above 0"));
    }
    Ok(if unit || v > 1.5 {
        PassbandEnd::Hz(v * scale)
    } else {
        PassbandEnd::Fraction(v)
    })
}

/// A design name as `design check` prints it.
pub(crate) fn plays_name(plays: &str) -> &str {
    match plays {
        "recommended" => "Recommended",
        "recommended_light" => "a lighter Recommended",
        _ => plays,
    }
}

pub(crate) fn upsample_dispatch(
    client: &mut Client,
    args: UpsampleArgs,
    json: bool,
) -> CtlResult<i32> {
    match args.command {
        Some(UpsampleCommand::Response(response_args)) => {
            let value = client.call(Call::UpsamplerResponse {
                config: None,
                source_rate: response_args.rate,
                window: None,
            })?;
            let response: audivane_protocol::ipc::UpsamplerResponse =
                serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&response)?);
            } else {
                print_upsampler_response(&response);
            }
        }
        None => {
            let set = args.set;
            if set.list_presets {
                let mut names: Vec<&'static str> = vec![audivane_protocol::RECOMMENDED_PRESET];
                names.extend(FilterPreset::ALL.iter().map(|p| p.name()));
                if json {
                    println!("{}", serde_json::to_string(&names)?);
                } else {
                    for name in names {
                        println!("{name}");
                    }
                }
                return Ok(0);
            }
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut upsampler = current.chain.upsampler.clone();
            let mut changed = false;
            if let Some(name) = set.preset {
                if name == "none" {
                    upsampler.preset = None;
                } else if name == audivane_protocol::RECOMMENDED_PRESET
                    || FilterPreset::from_name(&name).is_some()
                {
                    upsampler.preset = Some(name);
                    upsampler.design = None;
                } else {
                    bail!(
                        "unknown filter preset `{name}` (run `avdsp ctl upsample \
                             --list-presets`)"
                    );
                }
                changed = true;
            }
            if let Some(path) = set.design {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read design file {}", path.display()))?;
                let design: audivane_protocol::StoredDesign = serde_json::from_str(&text)
                    .with_context(|| format!("parse design JSON {}", path.display()))?;
                upsampler.design = Some(design);
                upsampler.preset = None;
                changed = true;
            }
            if set.manual {
                upsampler.preset = None;
                changed = true;
            }
            if let Some(ratio) = set.ratio {
                upsampler.target = RateTarget::Ratio(ratio);
                changed = true;
            }
            if let Some(max_rate) = set.max_rate {
                upsampler.target = RateTarget::MaxRate(max_rate);
                changed = true;
            }
            if let Some(max_rate) = set.max_rate_any {
                upsampler.target = RateTarget::MaxRateAny(max_rate);
                changed = true;
            }
            if let Some(rate) = set.out_rate {
                upsampler.target = RateTarget::Rate(rate);
                changed = true;
            }
            if set.off {
                upsampler.target = RateTarget::Off;
                changed = true;
            }
            let band_flag = set.passband_end.is_some()
                || set.stopband_start.is_some()
                || set.attenuation.is_some();
            let manual_flag = set.taps.is_some()
                || set.phase.is_some()
                || set.beta.is_some()
                || set.cutoff.is_some()
                || set.cutoff_mode.is_some()
                || set.taps_unit.is_some()
                || set.phase_mix.is_some()
                || set.auto_taps_db.is_some()
                || set.auto_taps_match_output
                || set.manual_taps
                || band_flag
                || set.window.is_some()
                || set.taper.is_some()
                || set.preserve_samples.is_some();
            if manual_flag {
                let mut m = upsampler
                    .design
                    .as_ref()
                    .and_then(|d| match &d.design {
                        audivane_protocol::FilterDesign::Kernel(k)
                            if k.numerics.path
                                == audivane_protocol::design::ArithmeticPath::Standard =>
                        {
                            editable_config(k)
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                if let Some(taps) = set.taps {
                    m.taps = usize::try_from(taps).unwrap_or(usize::MAX);
                }
                if let Some(phase) = set.phase {
                    m.phase = phase.into();
                }
                if let Some(beta) = set.beta {
                    m.kaiser_beta = beta;
                }
                if set.cutoff_mode == Some(CutoffModeArg::NyquistStop) && set.cutoff.is_some() {
                    bail!("--cutoff cannot be combined with --cutoff-mode nyquist-stop");
                }
                if let Some(cutoff) = set.cutoff {
                    m.cutoff = cutoff;
                    if set.cutoff_mode.is_none() {
                        m.cutoff_mode = CutoffMode::Fraction;
                    }
                }
                if let Some(mode) = set.cutoff_mode {
                    m.cutoff_mode = mode.into();
                }
                if let Some(unit) = set.taps_unit {
                    m.taps_unit = unit.into();
                }
                if let Some(mix) = set.phase_mix {
                    m.phase_mix = mix;
                    if set.phase.is_none() {
                        m.phase = FilterPhase::Intermediate;
                    }
                }
                if let Some(a) = set.auto_taps_db {
                    m.auto_taps = Some(audivane_protocol::FilterErrorBudget::Db(a));
                }
                if set.auto_taps_match_output {
                    m.auto_taps = Some(audivane_protocol::FilterErrorBudget::MatchOutput);
                }
                if set.manual_taps {
                    m.auto_taps = None;
                }
                if band_flag {
                    if set.cutoff_mode.is_some_and(|m| m != CutoffModeArg::Band) {
                        bail!(
                            "--passband-end, --stopband-start and --attenuation need \
                                 --cutoff-mode band"
                        );
                    }
                    match set.passband_end {
                        Some(PassbandEnd::Fraction(v)) => {
                            m.band.passband_end = v;
                            m.band.passband_end_hz = None;
                        }
                        Some(PassbandEnd::Hz(hz)) => m.band.passband_end_hz = Some(hz),
                        None => {}
                    }
                    if let Some(v) = set.stopband_start {
                        m.band.stopband_start = v;
                    }
                    if let Some(v) = set.attenuation {
                        m.band.attenuation_db = v;
                    }
                    m.cutoff_mode = CutoffMode::Band;
                }
                if let Some(window) = set.window {
                    m.window = window.into();
                }
                if let Some(taper) = set.taper {
                    m.taper = taper;
                    m.window = WindowKind::Tukey;
                }
                if let Some(preserve) = set.preserve_samples {
                    m.preserve_samples = preserve;
                }
                let next = m
                    .into_upsampler_config()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                upsampler.design = next.design;
                upsampler.preset = None;
                changed = true;
            }
            if !changed {
                bail!(
                    "nothing to change: give --ratio, --max-rate, --off, --preset, --design \
                         or a tuning flag, or `upsample response`"
                );
            }
            client.call(Call::SetUpsampler(upsampler.clone()))?;
            println!("{}", describe_upsampler(&upsampler));
        }
    }
    Ok(0)
}

pub(crate) fn design_dispatch(
    client: &mut Client,
    command: DesignCommand,
    json: bool,
) -> CtlResult<i32> {
    match command {
        DesignCommand::Resolve { preset } => {
            let value = client.call(Call::ResolveDesign { preset })?;
            print_json(&value)?;
        }
        DesignCommand::Check(args) => {
            let file = &args.file;
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                text
            } else {
                std::fs::read_to_string(file)
                    .with_context(|| format!("cannot read {}", file.display()))?
            };
            let design: audivane_protocol::StoredDesign = serde_json::from_str(&text)
                .with_context(|| format!("{} is not a valid design JSON", file.display()))?;
            let target = match (args.ratio, args.max_rate, args.max_rate_any, args.out_rate) {
                (Some(r), ..) => Some(RateTarget::Ratio(r)),
                (_, Some(m), ..) => Some(RateTarget::MaxRate(m)),
                (_, _, Some(m), _) => Some(RateTarget::MaxRateAny(m)),
                (.., Some(r)) => Some(RateTarget::Rate(r)),
                _ => None,
            };
            let value = client.call(Call::CheckDesign {
                design,
                target,
                source_rate: args.rate,
            })?;
            let check: audivane_protocol::ipc::DesignCheck = serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&check)?);
            } else {
                print_design_check(&check);
            }
            if !check.errors.is_empty() {
                return Ok(1);
            }
        }
    }
    Ok(0)
}

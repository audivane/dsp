//! A/B comparison.

use super::*;

/// A stage `ab stage` compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum AbStage {
    Crossfeed,
    Eq,
    Tilt,
    Conv,
    Dc,
    Pitch,
    Harmonics,
}

#[derive(Subcommand, Debug)]
pub enum AbCommand {
    /// Configure chain B from a profile.
    Set {
        #[arg(value_name = "PROFILE")]
        profile: PathBuf,
        /// Level matching: `analytic` (K-weighted), `analytic-a` (A-weighted),
        /// `off`, or a fixed offset in dB. Nothing is boosted: the louder side
        /// is cut.
        #[arg(long, default_value = "analytic", allow_hyphen_values = true)]
        level: String,
    },
    /// Compare chain A with one stage switched off (or on, when it is off
    /// in A). B follows every later edit to A.
    Stage {
        #[arg(value_enum)]
        stage: AbStage,
        /// Level matching, as for `ab set`.
        #[arg(long, default_value = "analytic", allow_hyphen_values = true)]
        level: String,
    },
    /// Compare chain A with another upsampling filter at the same ratio: a
    /// preset name or a design JSON file.
    Filter {
        #[arg(value_name = "PRESET|FILE")]
        filter: String,
        /// Level matching, as for `ab set`.
        #[arg(long, default_value = "analytic", allow_hyphen_values = true)]
        level: String,
    },
    /// Compare chain A with other output bits or dither (B runs its own
    /// quantizer; a switch is a hard cut between the two quantized streams,
    /// at the middle of the crossfade).
    Output {
        /// B's effective bits (16-32), capped to the device format.
        #[arg(long)]
        bits: Option<u32>,
        /// B's dither, as in the config (`tpdf`, `shaped`, `none`,
        /// `resonant5`, ...).
        #[arg(long)]
        dither: Option<String>,
        /// Level matching, as for `ab set`.
        #[arg(long, default_value = "analytic", allow_hyphen_values = true)]
        level: String,
    },
    /// Switch to side A.
    A {
        /// Crossfade length in milliseconds.
        #[arg(long, default_value_t = 10.0)]
        fade: f64,
    },
    /// Switch to side B.
    B {
        /// Crossfade length in milliseconds.
        #[arg(long, default_value_t = 10.0)]
        fade: f64,
    },
    /// Match B's level to A on the music playing ("Match to this track"):
    /// measure both sides, then lock the offset once it is stable.
    Measure {
        /// Lock at this many seconds of measured audio at the latest
        /// (10-300).
        #[arg(long, value_name = "N", conflicts_with_all = ["accept", "cancel"])]
        seconds: Option<f64>,
        /// Lock the running value now.
        #[arg(long, conflicts_with = "cancel")]
        accept: bool,
        /// Stop measuring and keep the current level.
        #[arg(long)]
        cancel: bool,
        /// Follow the measurement until it locks or stops.
        #[arg(long, conflicts_with_all = ["accept", "cancel"])]
        wait: bool,
    },
    /// Hide the playing side for a blind test (status reads `hidden`).
    /// The app runs blind tests; this sets only the mask.
    Blind {
        #[arg(value_enum)]
        state: OnOff,
    },
    /// Turn A/B off (chain A stays active).
    Off,
}

pub(crate) fn side_name(side: Option<AbSide>) -> &'static str {
    match side {
        Some(AbSide::A) => "A",
        Some(AbSide::B) => "B",
        None => "hidden",
    }
}

pub(crate) fn parse_level(text: &str) -> Result<LevelMatch> {
    match text.trim() {
        "analytic" | "auto" | "k" => Ok(LevelMatch::default()),
        "analytic-a" | "a" => Ok(LevelMatch::Analytic {
            weighting: LevelWeighting::A,
        }),
        "off" | "none" => Ok(LevelMatch::Off),
        other => {
            let offset_db: f64 = other.parse().with_context(|| {
                format!("--level must be analytic, analytic-a, off or dB, got {other:?}")
            })?;
            Ok(LevelMatch::Manual { offset_db })
        }
    }
}

/// The merge patch and label for `ab output`: B's own bits and dither.
pub(crate) fn output_patch(
    bits: Option<u32>,
    dither: Option<&str>,
) -> anyhow::Result<(Value, String)> {
    if bits.is_none() && dither.is_none() {
        anyhow::bail!("give --bits, --dither or both");
    }
    let mut output = serde_json::Map::new();
    let mut label = Vec::new();
    if let Some(bits) = bits {
        output.insert("bits".into(), bits.into());
        label.push(format!("{bits}-bit"));
    }
    if let Some(dither) = dither {
        let kind: audivane_protocol::DitherKind =
            serde_json::from_value(Value::String(dither.into()))
                .map_err(|_| anyhow::anyhow!("unknown dither `{dither}`"))?;
        output.insert("dither".into(), serde_json::to_value(kind)?);
        label.push(format!("{dither} dither"));
    }
    Ok((
        serde_json::json!({ "output": output }),
        format!("Output: {}", label.join(", ")),
    ))
}

/// `set_ab` with a patch B, printing the daemon's notes.
pub(crate) fn set_ab_patch(
    client: &mut Client,
    patch: Value,
    label: String,
    level: LevelMatch,
) -> CtlResult<()> {
    let ab = AbConfig {
        label: Some(label.clone()),
        level,
        ..AbConfig::new(AbB::Patch(patch))
    };
    let value = client.call(Call::SetAb(Some(ab)))?;
    for note in reply_notes(&value) {
        println!("note: {note}");
    }
    let status: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
    println!(
        "A/B enabled: side {}, B = {label} ({})",
        side_name(status.current),
        ab_levels(&status)
    );
    Ok(())
}

/// The merge patch and label for `ab stage`: the stage off when it is
/// active in chain A, on when A has it set up but switched off.
pub(crate) fn stage_patch(
    a: &ChainConfig,
    stage: AbStage,
) -> std::result::Result<(Value, String), String> {
    use serde_json::json;
    let toggle = |key: &str, name: &str, active: bool, can_enable: bool| {
        if active {
            Ok((json!({ key: {"enabled": false} }), format!("{name} off")))
        } else if can_enable {
            Ok((json!({ key: {"enabled": true} }), format!("{name} on")))
        } else {
            Err(format!(
                "{name} has no settings in chain A to compare; set it up first"
            ))
        }
    };
    match stage {
        AbStage::Crossfeed => {
            let active = a.crossfeed.as_ref().is_some_and(CrossfeedConfig::is_active);
            let cf = a.crossfeed.clone().unwrap_or_default();
            toggle(
                "crossfeed",
                "Crossfeed",
                active,
                CrossfeedConfig {
                    enabled: true,
                    ..cf
                }
                .is_active(),
            )
        }
        AbStage::Dc => {
            let active = a.dc_block.as_ref().is_some_and(DcBlockConfig::is_active);
            let dc = a.dc_block.unwrap_or_default();
            toggle(
                "dc_block",
                "DC block",
                active,
                DcBlockConfig {
                    enabled: true,
                    ..dc
                }
                .is_active(),
            )
        }
        AbStage::Harmonics => {
            let active = a.harmonics.as_ref().is_some_and(HarmonicsConfig::is_active);
            let h = a.harmonics.clone().unwrap_or_default();
            toggle(
                "harmonics",
                "Harmonics",
                active,
                HarmonicsConfig { enabled: true, ..h }.is_active(),
            )
        }
        AbStage::Pitch => toggle(
            "pitch",
            "Pitch",
            a.pitch.is_active(),
            PitchConfig {
                enabled: true,
                ..a.pitch.clone()
            }
            .is_active(),
        ),
        AbStage::Tilt => {
            // Both sections of a two-section tilt switch together.
            let sections: Vec<(&str, TiltConfig)> = a.eq.as_ref().map_or_else(Vec::new, |eq| {
                [("tilt", eq.tilt), ("tilt_high", eq.tilt_high)]
                    .into_iter()
                    .filter_map(|(k, t)| Some((k, t?)))
                    .collect()
            });
            let active = sections.iter().any(|(_, t)| t.is_active());
            let can = sections.iter().any(|(_, t)| {
                TiltConfig {
                    enabled: true,
                    ..*t
                }
                .is_active()
            });
            let patch = |on: bool| {
                let eq: serde_json::Map<String, serde_json::Value> = sections
                    .iter()
                    .map(|(k, _)| ((*k).to_string(), json!({"enabled": on})))
                    .collect();
                json!({ "eq": eq })
            };
            if active {
                // Off removes both sections from B, whatever shape A takes
                // later (an `enabled: false` merged onto a section A drops
                // would leave B a section without a slope).
                Ok((
                    json!({"eq": {"tilt": null, "tilt_high": null}}),
                    "Tilt off".into(),
                ))
            } else if can {
                Ok((patch(true), "Tilt on".into()))
            } else {
                Err("Tilt has no settings in chain A to compare; set it up first".into())
            }
        }
        AbStage::Eq => {
            // Bands, tone knobs and preamp off; the tilt (its own stage) stays.
            let active = a.eq.as_ref().is_some_and(|eq| {
                eq.preamp_db != 0.0
                    || (eq.linked_enabled && eq.bands.iter().any(|b| b.enabled))
                    || eq.left.as_ref().is_some_and(ChannelEq::is_active)
                    || eq.right.as_ref().is_some_and(ChannelEq::is_active)
                    || eq.tone.is_some_and(|t| t.is_active())
            });
            if !active {
                return Err("EQ is off in chain A; nothing to compare".into());
            }
            Ok((
                json!({"eq": {"preamp_db": 0.0, "bands": [], "left": null, "right": null, "tone": null}}),
                "EQ off".into(),
            ))
        }
        AbStage::Conv => {
            if !a.convolution.iter().any(|c| c.enabled) {
                return Err("convolution is off in chain A; nothing to compare".into());
            }
            Ok((json!({"convolution": []}), "Convolution off".into()))
        }
    }
}

pub(crate) fn print_ab(value: Value) -> CtlResult<()> {
    for note in reply_notes(&value) {
        println!("note: {note}");
    }
    let status: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
    println!(
        "A/B side {} ({})",
        side_name(status.current),
        ab_levels(&status)
    );
    Ok(())
}

/// The running measurement, or the level in force.
pub(crate) fn describe_measure(status: &audivane_protocol::ipc::AbStatus) -> String {
    if let Some(m) = &status.measuring {
        let offset = m.offset_db.map_or_else(
            || "waiting for music".to_string(),
            |o| format!("B {o:+.2} dB"),
        );
        return format!(
            "measuring {:.1} s of {:.0} · {offset} · {}",
            m.seconds,
            m.max_seconds,
            if m.stable { "stable" } else { "settling" }
        );
    }
    if let Some(error) = &status.measure_error {
        return format!("not locked: {error}");
    }
    match status.level {
        LevelMatch::Measured { offset_db, seconds } => {
            format!("locked: B {offset_db:+.2} dB (measured over {seconds:.1} s)")
        }
        _ => format!("not measuring ({})", ab_levels(status)),
    }
}

/// "B offset … · A … · B … · headroom … · overs A … B …".
pub(crate) fn ab_levels(status: &audivane_protocol::ipc::AbStatus) -> String {
    format!(
        "B offset {:+.2} dB · A {:+.2} dB · B {:+.2} dB · headroom {:.2} dB · overs A {:.0} B {:.0}",
        status.offset_db,
        status.gain_a_db,
        status.gain_b_db,
        status.headroom_db,
        status.overs.a,
        status.overs.b
    )
}

pub(crate) fn ab_dispatch(client: &mut Client, command: AbCommand) -> CtlResult<i32> {
    match command {
        AbCommand::Stage { stage, level } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let (patch, label) =
                stage_patch(&current.chain, stage).map_err(|e| anyhow::anyhow!(e))?;
            set_ab_patch(client, patch, label, parse_level(&level)?)?;
        }
        AbCommand::Filter { filter, level } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            if current.chain.upsampler.target == RateTarget::Off {
                bail!("upsampling is off in chain A; a filter compare runs at A's ratio");
            }
            let path = Path::new(&filter);
            let (upsampler, label) = if path.is_file() {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("read design file {}", path.display()))?;
                let design: audivane_protocol::StoredDesign = serde_json::from_str(&text)
                    .with_context(|| format!("parse design JSON {}", path.display()))?;
                let name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or(filter.clone());
                (
                    serde_json::json!({"preset": null, "design": design}),
                    format!("Filter: {name}"),
                )
            } else if filter == audivane_protocol::RECOMMENDED_PRESET
                || FilterPreset::from_name(&filter).is_some()
            {
                (
                    serde_json::json!({"preset": filter, "design": null}),
                    format!("Filter: {filter}"),
                )
            } else {
                bail!(
                    "`{filter}` is neither a design file nor a filter preset (run `avdsp \
                         ctl upsample --list-presets`)"
                );
            };
            set_ab_patch(
                client,
                serde_json::json!({ "upsampler": upsampler }),
                label,
                parse_level(&level)?,
            )?;
        }
        AbCommand::Output {
            bits,
            dither,
            level,
        } => {
            let (patch, label) = output_patch(bits, dither.as_deref())?;
            set_ab_patch(client, patch, label, parse_level(&level)?)?;
        }
        AbCommand::Set { profile, level } => {
            let profile = crate::profile::load(&profile)?;
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let label = (!profile.name.is_empty()).then(|| profile.name.clone());
            // A full chain B: its upsampler target, limiter and output
            // follow chain A; it starts with A's filter.
            let chain_b = ChainConfig {
                dc_block: None,
                crossfeed: None,
                eq: Some(profile),
                convolution: Vec::new(),
                pitch: Default::default(),
                upsampler: current.chain.upsampler.clone(),
                harmonics: None,
                output: current.chain.output,
                limiter: current.chain.limiter.clone(),
            };
            let ab = AbConfig {
                label,
                level: parse_level(&level)?,
                ..AbConfig::new(AbB::Chain(Box::new(chain_b)))
            };
            let value = client.call(Call::SetAb(Some(ab)))?;
            // Chain B is realigned with chain A when needed; say so.
            for note in reply_notes(&value) {
                println!("note: {note}");
            }
            let status: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
            println!(
                "A/B enabled: side {} ({})",
                side_name(status.current),
                ab_levels(&status)
            );
        }
        AbCommand::A { fade } => print_ab(client.call(Call::AbSelect {
            side: AbSide::A,
            crossfade_ms: fade,
        })?)?,
        AbCommand::B { fade } => print_ab(client.call(Call::AbSelect {
            side: AbSide::B,
            crossfade_ms: fade,
        })?)?,
        AbCommand::Measure {
            seconds,
            accept,
            cancel,
            wait,
        } => {
            let value = client.call(Call::AbMeasure {
                max_seconds: seconds,
                cancel,
                accept,
            })?;
            let mut status: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
            println!("{}", describe_measure(&status));
            while wait && status.measuring.is_some() {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
                let Some(ab) = st.ab else {
                    println!("A/B off");
                    break;
                };
                status = ab;
                println!("{}", describe_measure(&status));
            }
        }
        AbCommand::Blind { state } => print_ab(client.call(Call::AbBlind {
            enabled: state == OnOff::On,
        })?)?,
        AbCommand::Off => {
            let value = client.call(Call::SetAb(None))?;
            let _: audivane_protocol::ipc::AbStatus = serde_json::from_value(value)?;
            println!("A/B off");
        }
    }
    Ok(0)
}

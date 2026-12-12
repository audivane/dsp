//! Parametric EQ commands, formatting and tilt helpers.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum EqSectionArg {
    Linked,
    Left,
    Right,
}

impl EqSectionArg {
    fn label(self) -> &'static str {
        match self {
            Self::Linked => "L+R",
            Self::Left => "L",
            Self::Right => "R",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SectionActionArg {
    On,
    Off,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FilterKindArg {
    #[value(alias = "pk", alias = "peq")]
    Peaking,
    #[value(alias = "ls", alias = "lsc")]
    LowShelf,
    #[value(alias = "hs", alias = "hsc")]
    HighShelf,
    #[value(alias = "lp", alias = "lpq")]
    LowPass,
    #[value(alias = "hp", alias = "hpq")]
    HighPass,
    #[value(alias = "bp")]
    BandPass,
    #[value(alias = "no")]
    Notch,
    #[value(alias = "ap")]
    AllPass,
}

impl From<FilterKindArg> for FilterType {
    fn from(value: FilterKindArg) -> Self {
        match value {
            FilterKindArg::Peaking => Self::Peaking,
            FilterKindArg::LowShelf => Self::LowShelf,
            FilterKindArg::HighShelf => Self::HighShelf,
            FilterKindArg::LowPass => Self::LowPass,
            FilterKindArg::HighPass => Self::HighPass,
            FilterKindArg::BandPass => Self::BandPass,
            FilterKindArg::Notch => Self::Notch,
            FilterKindArg::AllPass => Self::AllPass,
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum EqCommand {
    /// Apply Equalizer APO/AutoEQ `.txt` or profile `.json` (whole profile, --section, --left/--right, or --off).
    Set {
        /// Profile file (replaces profile for --section linked, or loads into --section left/right).
        #[arg(value_name = "FILE", conflicts_with = "left")]
        file: Option<PathBuf>,
        /// Target section when loading a file (`linked`, `left`, or `right`).
        #[arg(long, value_enum, conflicts_with_all = ["left", "right", "off"])]
        section: Option<EqSectionArg>,
        /// Left-channel profile file (populates the L section).
        #[arg(long, value_name = "FILE")]
        left: Option<PathBuf>,
        /// Right-channel profile file (populates the R section).
        #[arg(long, value_name = "FILE")]
        right: Option<PathBuf>,
        /// Remove the EQ instead.
        #[arg(long)]
        off: bool,
    },
    /// Add a parametric band to an EQ section.
    Add {
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
        /// Filter kind (peaking, low-shelf, high-shelf, low-pass, high-pass, band-pass, notch, all-pass).
        #[arg(long = "kind", alias = "type", value_enum, default_value_t = FilterKindArg::Peaking)]
        kind: FilterKindArg,
        /// Center/corner frequency in Hz.
        #[arg(long)]
        freq: f64,
        /// Gain in dB.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        gain: f64,
        /// Quality factor Q.
        #[arg(long, default_value_t = std::f64::consts::FRAC_1_SQRT_2)]
        q: f64,
        /// Add the band disabled.
        #[arg(long)]
        disabled: bool,
    },
    /// Edit an existing band (0-based index within the selected section).
    Edit {
        /// 0-based band index within the selected section.
        index: usize,
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
        /// Filter kind.
        #[arg(long = "kind", alias = "type", value_enum)]
        kind: Option<FilterKindArg>,
        /// Center/corner frequency in Hz.
        #[arg(long)]
        freq: Option<f64>,
        /// Gain in dB.
        #[arg(long, allow_hyphen_values = true)]
        gain: Option<f64>,
        /// Quality factor Q.
        #[arg(long)]
        q: Option<f64>,
        /// Enable the band.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Disable the band.
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },
    /// Remove a band by 0-based index from a section.
    Remove {
        /// 0-based band index within the selected section.
        index: usize,
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
    },
    /// Enable a band by 0-based index in a section.
    Enable {
        /// 0-based band index within the selected section.
        index: usize,
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
    },
    /// Disable a band by 0-based index in a section.
    Disable {
        /// 0-based band index within the selected section.
        index: usize,
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
    },
    /// Set preamp for global/linked (`linked`) or a per-channel section (`left`/`right`), or `auto`.
    Preamp {
        /// Preamp in dB (or `auto` on `linked` to prevent clipping).
        #[arg(allow_hyphen_values = true)]
        db: String,
        /// Target section (`linked`, `left`, or `right`).
        #[arg(long, value_enum, default_value_t = EqSectionArg::Linked)]
        section: EqSectionArg,
    },
    /// Turn a layered EQ section on/off, or clear/remove it.
    Section {
        #[arg(value_enum)]
        section: EqSectionArg,
        #[arg(value_enum)]
        action: SectionActionArg,
    },
    /// Configure the linked tilt EQ: a constant dB/oct slope from --start to
    /// --end with sharp corners, flat (untouched) outside.
    Tilt {
        /// Slope in dB per octave (e.g. -0.7). Conflicts with --total.
        #[arg(long, allow_hyphen_values = true, conflicts_with = "total")]
        slope: Option<f64>,
        /// Total gain change across [start, end] in dB. Conflicts with --slope.
        #[arg(long, allow_hyphen_values = true, conflicts_with = "slope")]
        total: Option<f64>,
        /// Band start frequency in Hz (default 20).
        #[arg(long)]
        start: Option<f64>,
        /// Band end frequency in Hz (default 20000).
        #[arg(long)]
        end: Option<f64>,
        /// 0 dB pivot: `start` (bass below the start untouched), `end` (treble
        /// above the end untouched), `center` (geometric mean), or a frequency in Hz.
        #[arg(long)]
        pivot: Option<String>,
        /// Enable the tilt filter.
        #[arg(long, conflicts_with_all = ["disable", "off"])]
        enable: bool,
        /// Disable the tilt filter without clearing its parameters.
        #[arg(long, conflicts_with_all = ["enable", "off"])]
        disable: bool,
        /// Clear/remove the tilt filter.
        #[arg(long, conflicts_with_all = ["enable", "disable"])]
        off: bool,
        /// Edit the treble section of a two-section tilt (`tilt_high`, 0 dB
        /// below its start). It pivots at its start, and the bass section
        /// (the plain tilt) at its end, so the response is 0 dB between them.
        #[arg(long)]
        high: bool,
    },
    /// Set the bass and treble knobs: a low shelf at 140 Hz and a high
    /// shelf at 4.9 kHz on every channel, ±6 dB each (0 removes it).
    Tone {
        /// Bass in dB (below about 150 Hz).
        #[arg(long, allow_hyphen_values = true)]
        bass: Option<f64>,
        /// Treble in dB (above about 5 kHz).
        #[arg(long, allow_hyphen_values = true)]
        treble: Option<f64>,
        /// Set both knobs to 0 dB.
        #[arg(long, conflicts_with_all = ["bass", "treble"])]
        off: bool,
    },
    /// Print the current parametric EQ of chain A.
    Show,
}

pub(crate) fn eq_section_bands_mut(
    profile: &mut EqProfile,
    section: EqSectionArg,
    create_if_missing: bool,
) -> CtlResult<&mut Vec<audivane_protocol::Band>> {
    match section {
        EqSectionArg::Linked => Ok(&mut profile.bands),
        EqSectionArg::Left => {
            if create_if_missing {
                Ok(&mut profile.left.get_or_insert_with(ChannelEq::default).bands)
            } else {
                profile
                    .left
                    .as_mut()
                    .map(|c| &mut c.bands)
                    .ok_or_else(|| anyhow::anyhow!("L section is not present").into())
            }
        }
        EqSectionArg::Right => {
            if create_if_missing {
                Ok(&mut profile.right.get_or_insert_with(ChannelEq::default).bands)
            } else {
                profile
                    .right
                    .as_mut()
                    .map(|c| &mut c.bands)
                    .ok_or_else(|| anyhow::anyhow!("R section is not present").into())
            }
        }
    }
}

pub(crate) fn band_count(count: usize) -> String {
    format!("{count} band{}", if count == 1 { "" } else { "s" })
}

/// A section's bands for the status line: "22 bands" when all are on,
/// "0 of 22 bands on" when some are switched off.
pub(crate) fn bands_on(bands: &[Band]) -> String {
    let on = bands.iter().filter(|b| b.enabled).count();
    if on == bands.len() {
        band_count(bands.len())
    } else {
        format!("{on} of {}", band_count(bands.len())) + " on"
    }
}

pub(crate) fn summarize_eq(eq: Option<&EqProfile>) -> String {
    let Some(eq) = eq else {
        return "off".to_string();
    };
    let name = if eq.name.is_empty() {
        "unnamed"
    } else {
        eq.name.as_str()
    };
    let mut parts = Vec::new();
    if eq.linked_enabled {
        parts.push(format!("L+R: {}", bands_on(&eq.bands)));
    } else {
        parts.push("L+R: off".to_string());
    }
    if let Some(left) = &eq.left {
        if left.enabled {
            parts.push(format!("L: {}", bands_on(&left.bands)));
        } else {
            parts.push("L: off".to_string());
        }
    }
    if let Some(right) = &eq.right {
        if right.enabled {
            parts.push(format!("R: {}", bands_on(&right.bands)));
        } else {
            parts.push("R: off".to_string());
        }
    }
    let preamp = if eq.preamp_db == 0.0 {
        0.0
    } else {
        eq.preamp_db
    };
    parts.push(format!("preamp {preamp:.1} dB"));
    if let Some(tilt) = &eq.tilt
        && tilt.is_active()
    {
        parts.push(format!("tilt {}", format_tilt_short(tilt)));
    }
    if let Some(high) = &eq.tilt_high
        && high.is_active()
    {
        parts.push(format!("treble tilt {}", format_tilt_short(high)));
    }
    format!("{name} ({})", parts.join(", "))
}

pub(crate) fn parse_tilt_pivot(s: &str) -> std::result::Result<TiltPivot, CtlError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "start" => Ok(TiltPivot::Start),
        "end" => Ok(TiltPivot::End),
        "center" | "centre" => Ok(TiltPivot::Center),
        other => {
            let hz: f64 = other.parse().map_err(|_| {
                CtlError::Other(anyhow::anyhow!(
                    "bad --pivot {s:?}: expected start, end, center, or Hz"
                ))
            })?;
            if !hz.is_finite() || hz <= 0.0 {
                bail!("--pivot frequency must be positive (got {hz})");
            }
            Ok(TiltPivot::Hz(hz))
        }
    }
}

pub(crate) fn format_tilt_pivot(p: TiltPivot) -> String {
    match p {
        TiltPivot::Start => "start".into(),
        TiltPivot::End => "end".into(),
        TiltPivot::Center => "center".into(),
        TiltPivot::Hz(hz) => format!("{hz:.1} Hz"),
    }
}

pub(crate) fn format_tilt_short(t: &TiltConfig) -> String {
    if let Some(s) = t.slope_db_per_oct {
        format!("{s:+.2} dB/oct")
    } else if let Some(tot) = t.total_db {
        format!("{tot:+.2} dB")
    } else {
        "invalid".into()
    }
}

pub(crate) fn format_tilt(t: &TiltConfig) -> String {
    let state = if t.enabled { "on" } else { "off" };
    let amount = if let Some(s) = t.slope_db_per_oct {
        format!("{s:+.2} dB/oct")
    } else if let Some(tot) = t.total_db {
        format!("{tot:+.2} dB total")
    } else {
        "invalid".into()
    };
    format!(
        "{state}, {amount}, {:.1}–{:.1} Hz, pivot {}",
        t.start_hz,
        t.end_hz,
        format_tilt_pivot(t.pivot)
    )
}

pub(crate) fn print_band_list(bands: &[audivane_protocol::Band]) {
    for (i, b) in bands.iter().enumerate() {
        println!(
            "    [{i}] {} {:?} {:.1} Hz {:+.2} dB Q {:.3}",
            if b.enabled { "on " } else { "off" },
            b.kind,
            b.freq_hz,
            b.gain_db,
            b.q
        );
    }
}

pub(crate) fn format_tone(tone: &audivane_protocol::ToneConfig) -> String {
    format!(
        "bass {:+.1} dB, treble {:+.1} dB",
        tone.bass_db, tone.treble_db
    )
}

pub(crate) fn print_eq(eq: Option<&EqProfile>) {
    let Some(eq) = eq else {
        println!("eq: off");
        return;
    };
    let name = if eq.name.is_empty() {
        "(unnamed)"
    } else {
        eq.name.as_str()
    };
    let preamp = if eq.preamp_db == 0.0 {
        0.0
    } else {
        eq.preamp_db
    };
    println!("eq: {name} (preamp {preamp:+.2} dB)");
    println!(
        "  L+R: {} ({})",
        if eq.linked_enabled { "on" } else { "off" },
        band_count(eq.bands.len())
    );
    print_band_list(&eq.bands);
    if let Some(left) = &eq.left {
        let l_pre = if left.preamp_db == 0.0 {
            0.0
        } else {
            left.preamp_db
        };
        println!(
            "  L:   {} (preamp {l_pre:+.2} dB, {})",
            if left.enabled { "on" } else { "off" },
            band_count(left.bands.len())
        );
        print_band_list(&left.bands);
    }
    if let Some(right) = &eq.right {
        let r_pre = if right.preamp_db == 0.0 {
            0.0
        } else {
            right.preamp_db
        };
        println!(
            "  R:   {} (preamp {r_pre:+.2} dB, {})",
            if right.enabled { "on" } else { "off" },
            band_count(right.bands.len())
        );
        print_band_list(&right.bands);
    }
    if let Some(tilt) = &eq.tilt {
        println!("  tilt: {}", format_tilt(tilt));
    }
    if let Some(tone) = eq.tone.as_ref().filter(|t| t.is_active()) {
        println!("  tone: {}", format_tone(tone));
    }
    if let Some(high) = &eq.tilt_high {
        println!("  treble tilt: {}", format_tilt(high));
    }
}

pub(crate) fn eq_dispatch(client: &mut Client, command: EqCommand, json: bool) -> CtlResult<i32> {
    match command {
        EqCommand::Set {
            file,
            section,
            left,
            right,
            off,
        } => {
            if off {
                if file.is_some() || left.is_some() || right.is_some() {
                    bail!("give profile files or --off, not both");
                }
                client.call(Call::SetEq(None))?;
                println!("EQ cleared");
            } else if let Some(sec) = section {
                let Some(path) = file else {
                    bail!("give a profile file with --section");
                };
                let loaded = crate::profile::load(&path)?;
                match sec {
                    EqSectionArg::Linked => {
                        let current: EngineConfig =
                            serde_json::from_value(client.call(Call::GetConfig)?)?;
                        let mut profile = loaded;
                        if profile.left.is_none()
                            && profile.right.is_none()
                            && let Some(prev) = current.chain.eq
                        {
                            profile.left = prev.left;
                            profile.right = prev.right;
                        }
                        client.call(Call::SetEq(Some(profile)))?;
                    }
                    EqSectionArg::Left => {
                        let current: EngineConfig =
                            serde_json::from_value(client.call(Call::GetConfig)?)?;
                        let mut profile = current.chain.eq.unwrap_or_default();
                        profile.left = Some(ChannelEq {
                            enabled: true,
                            preamp_db: loaded.preamp_db,
                            bands: loaded.bands,
                        });
                        client.call(Call::SetEq(Some(profile)))?;
                    }
                    EqSectionArg::Right => {
                        let current: EngineConfig =
                            serde_json::from_value(client.call(Call::GetConfig)?)?;
                        let mut profile = current.chain.eq.unwrap_or_default();
                        profile.right = Some(ChannelEq {
                            enabled: true,
                            preamp_db: loaded.preamp_db,
                            bands: loaded.bands,
                        });
                        client.call(Call::SetEq(Some(profile)))?;
                    }
                }
                println!("EQ {} section set from {}", sec.label(), path.display());
            } else {
                match (file, left, right) {
                    (None, None, None) => {
                        bail!("give a profile file, --left/--right, or --off");
                    }
                    (Some(path), None, None) => {
                        let profile = crate::profile::load(&path)?;
                        client.call(Call::SetEq(Some(profile)))?;
                        println!("EQ set from {}", path.display());
                    }
                    (None, Some(lpath), Some(rpath)) => {
                        let lprof = crate::profile::load(&lpath)?;
                        let rprof = crate::profile::load(&rpath)?;
                        let profile = EqProfile {
                            name: if !lprof.name.is_empty() {
                                lprof.name
                            } else {
                                rprof.name
                            },
                            left: Some(ChannelEq {
                                enabled: true,
                                preamp_db: lprof.preamp_db,
                                bands: lprof.bands,
                            }),
                            right: Some(ChannelEq {
                                enabled: true,
                                preamp_db: rprof.preamp_db,
                                bands: rprof.bands,
                            }),
                            ..Default::default()
                        };
                        client.call(Call::SetEq(Some(profile)))?;
                        println!(
                            "EQ set (L/R) from {} / {}",
                            lpath.display(),
                            rpath.display()
                        );
                    }
                    (None, Some(lpath), None) => {
                        let lprof = crate::profile::load(&lpath)?;
                        let current: EngineConfig =
                            serde_json::from_value(client.call(Call::GetConfig)?)?;
                        let mut profile = current.chain.eq.unwrap_or_default();
                        profile.left = Some(ChannelEq {
                            enabled: true,
                            preamp_db: lprof.preamp_db,
                            bands: lprof.bands,
                        });
                        client.call(Call::SetEq(Some(profile)))?;
                        println!("EQ L section set from {}", lpath.display());
                    }
                    (Some(lpath), None, Some(rpath)) => {
                        let mut profile = crate::profile::load(&lpath)?;
                        let rprof = crate::profile::load(&rpath)?;
                        profile.right = Some(ChannelEq {
                            enabled: true,
                            preamp_db: rprof.preamp_db,
                            bands: rprof.bands,
                        });
                        client.call(Call::SetEq(Some(profile)))?;
                        println!(
                            "EQ set (L+R/R) from {} / {}",
                            lpath.display(),
                            rpath.display()
                        );
                    }
                    (None, None, Some(rpath)) => {
                        let rprof = crate::profile::load(&rpath)?;
                        let current: EngineConfig =
                            serde_json::from_value(client.call(Call::GetConfig)?)?;
                        let mut profile = current.chain.eq.unwrap_or_default();
                        profile.right = Some(ChannelEq {
                            enabled: true,
                            preamp_db: rprof.preamp_db,
                            bands: rprof.bands,
                        });
                        client.call(Call::SetEq(Some(profile)))?;
                        println!("EQ R section set from {}", rpath.display());
                    }
                    (Some(_), Some(_), _) => unreachable!("clap conflicts_with"),
                }
            }
        }
        EqCommand::Add {
            section,
            kind,
            freq,
            gain,
            q,
            disabled,
        } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current.chain.eq.unwrap_or_default();
            let bands = eq_section_bands_mut(&mut profile, section, true)?;
            bands.push(Band {
                kind: kind.into(),
                freq_hz: freq,
                gain_db: gain,
                q,
                enabled: !disabled,
            });
            let idx = bands.len() - 1;
            client.call(Call::SetEq(Some(profile)))?;
            println!(
                "added {} band [{idx}] {:.1} Hz {:+.2} dB Q {:.3}",
                section.label(),
                freq,
                gain,
                q
            );
        }
        EqCommand::Edit {
            index,
            section,
            kind,
            freq,
            gain,
            q,
            enable,
            disable,
        } => {
            if kind.is_none()
                && freq.is_none()
                && gain.is_none()
                && q.is_none()
                && !enable
                && !disable
            {
                bail!(
                    "nothing to change: give --kind, --freq, --gain, --q, --enable, or --disable"
                );
            }
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current
                .chain
                .eq
                .ok_or_else(|| anyhow::anyhow!("EQ is off"))?;
            let bands = eq_section_bands_mut(&mut profile, section, false)?;
            let len = bands.len();
            let band = bands.get_mut(index).ok_or_else(|| {
                anyhow::anyhow!(
                    "{} band index {index} out of range (have {len} bands)",
                    section.label(),
                )
            })?;
            if let Some(k) = kind {
                band.kind = k.into();
            }
            if let Some(f) = freq {
                band.freq_hz = f;
            }
            if let Some(g) = gain {
                band.gain_db = g;
            }
            if let Some(qv) = q {
                band.q = qv;
            }
            if enable {
                band.enabled = true;
            } else if disable {
                band.enabled = false;
            }
            let updated = band.clone();
            client.call(Call::SetEq(Some(profile)))?;
            println!(
                "updated {} band [{index}] ({} {:?} {:.1} Hz {:+.2} dB Q {:.3})",
                section.label(),
                if updated.enabled { "on" } else { "off" },
                updated.kind,
                updated.freq_hz,
                updated.gain_db,
                updated.q
            );
        }
        EqCommand::Remove { index, section } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current
                .chain
                .eq
                .ok_or_else(|| anyhow::anyhow!("EQ is off"))?;
            let bands = eq_section_bands_mut(&mut profile, section, false)?;
            if index >= bands.len() {
                bail!(
                    "{} band index {index} out of range (have {} bands)",
                    section.label(),
                    bands.len()
                );
            }
            bands.remove(index);
            client.call(Call::SetEq(Some(profile)))?;
            println!("removed {} band [{index}]", section.label());
        }
        EqCommand::Enable { index, section } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current
                .chain
                .eq
                .ok_or_else(|| anyhow::anyhow!("EQ is off"))?;
            let bands = eq_section_bands_mut(&mut profile, section, false)?;
            let len = bands.len();
            let band = bands.get_mut(index).ok_or_else(|| {
                anyhow::anyhow!(
                    "{} band index {index} out of range (have {len} bands)",
                    section.label(),
                )
            })?;
            band.enabled = true;
            client.call(Call::SetEq(Some(profile)))?;
            println!("enabled {} band [{index}]", section.label());
        }
        EqCommand::Disable { index, section } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current
                .chain
                .eq
                .ok_or_else(|| anyhow::anyhow!("EQ is off"))?;
            let bands = eq_section_bands_mut(&mut profile, section, false)?;
            let len = bands.len();
            let band = bands.get_mut(index).ok_or_else(|| {
                anyhow::anyhow!(
                    "{} band index {index} out of range (have {len} bands)",
                    section.label(),
                )
            })?;
            band.enabled = false;
            client.call(Call::SetEq(Some(profile)))?;
            println!("disabled {} band [{index}]", section.label());
        }
        EqCommand::Preamp { db, section } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current.chain.eq.unwrap_or_default();
            let value = if db.trim().eq_ignore_ascii_case("auto") {
                if section != EqSectionArg::Linked {
                    bail!("auto preamp applies to the global/linked preamp (omit --section)");
                }
                let rate = serde_json::from_value::<audivane_protocol::ipc::Status>(
                    client.call(Call::Status)?,
                )
                .ok()
                .map(|s| s.graph_rate)
                .filter(|&r| r > 0)
                .unwrap_or(current.rate.default_rate);
                // Crossfeed applies its own headroom inside the stage, so
                // the EQ preamp covers the EQ alone.
                audivane_dsp_core::eq::biquad::Eq::auto_preamp_db(&profile, f64::from(rate))
                    .map_err(anyhow::Error::msg)?
            } else {
                db.trim()
                    .parse::<f64>()
                    .with_context(|| format!("invalid preamp {db:?}: expected dB or `auto`"))?
            };
            match section {
                EqSectionArg::Linked => profile.preamp_db = value,
                EqSectionArg::Left => {
                    profile
                        .left
                        .get_or_insert_with(ChannelEq::default)
                        .preamp_db = value;
                }
                EqSectionArg::Right => {
                    profile
                        .right
                        .get_or_insert_with(ChannelEq::default)
                        .preamp_db = value;
                }
            }
            client.call(Call::SetEq(Some(profile)))?;
            println!("{} preamp set to {:.2} dB", section.label(), value);
        }
        EqCommand::Section { section, action } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current.chain.eq.unwrap_or_default();
            match (section, action) {
                (EqSectionArg::Linked, SectionActionArg::On) => {
                    profile.linked_enabled = true;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ L+R section on");
                }
                (EqSectionArg::Linked, SectionActionArg::Off) => {
                    profile.linked_enabled = false;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ L+R section off");
                }
                (EqSectionArg::Linked, SectionActionArg::Clear) => {
                    profile.bands.clear();
                    profile.preamp_db = 0.0;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ L+R section cleared");
                }
                (EqSectionArg::Left, SectionActionArg::On) => {
                    profile.left.get_or_insert_with(ChannelEq::default).enabled = true;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ L section on");
                }
                (EqSectionArg::Left, SectionActionArg::Off) => {
                    if let Some(left) = &mut profile.left {
                        left.enabled = false;
                        client.call(Call::SetEq(Some(profile)))?;
                    }
                    println!("EQ L section off");
                }
                (EqSectionArg::Left, SectionActionArg::Clear) => {
                    profile.left = None;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ L section cleared");
                }
                (EqSectionArg::Right, SectionActionArg::On) => {
                    profile.right.get_or_insert_with(ChannelEq::default).enabled = true;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ R section on");
                }
                (EqSectionArg::Right, SectionActionArg::Off) => {
                    if let Some(right) = &mut profile.right {
                        right.enabled = false;
                        client.call(Call::SetEq(Some(profile)))?;
                    }
                    println!("EQ R section off");
                }
                (EqSectionArg::Right, SectionActionArg::Clear) => {
                    profile.right = None;
                    client.call(Call::SetEq(Some(profile)))?;
                    println!("EQ R section cleared");
                }
            }
        }
        EqCommand::Tilt {
            slope,
            total,
            start,
            end,
            pivot,
            enable,
            disable,
            off,
            high,
        } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current.chain.eq.unwrap_or_default();
            let (label, existing) = if high {
                ("treble tilt", profile.tilt_high)
            } else {
                ("tilt", profile.tilt)
            };
            if high && profile.tilt.is_none() {
                bail!(
                    "no bass tilt: a treble tilt alone is a single tilt (`eq tilt --start <hz> --pivot start`)"
                );
            }
            if off {
                if high {
                    profile.tilt_high = None;
                } else {
                    // The treble section, if any, becomes the single tilt.
                    profile.tilt = profile.tilt_high.take();
                }
                client.call(Call::SetEq(Some(profile)))?;
                println!("EQ {label} cleared");
            } else {
                let mut tilt = existing.unwrap_or(TiltConfig {
                    enabled: true,
                    pivot: if high {
                        TiltPivot::Start
                    } else {
                        TiltPivot::Center
                    },
                    ..Default::default()
                });
                if let Some(s) = slope {
                    tilt.slope_db_per_oct = Some(s);
                    tilt.total_db = None;
                }
                if let Some(t) = total {
                    tilt.total_db = Some(t);
                    tilt.slope_db_per_oct = None;
                }
                if let Some(s_hz) = start {
                    tilt.start_hz = s_hz;
                }
                if let Some(e_hz) = end {
                    tilt.end_hz = e_hz;
                }
                if let Some(p) = pivot {
                    tilt.pivot = parse_tilt_pivot(&p)?;
                }
                if enable {
                    tilt.enabled = true;
                } else if disable {
                    tilt.enabled = false;
                } else if slope.is_some()
                    || total.is_some()
                    || start.is_some()
                    || end.is_some()
                    || existing.is_none()
                {
                    tilt.enabled = true;
                }
                if high {
                    // Two sections: the bass one ends in 0 dB.
                    if let Some(low) = profile.tilt.as_mut()
                        && low.pivot != TiltPivot::End
                    {
                        low.pivot = TiltPivot::End;
                        println!("note: bass tilt pivot set to end");
                    }
                    profile.tilt_high = Some(tilt);
                } else {
                    profile.tilt = Some(tilt);
                }
                client.call(Call::SetEq(Some(profile)))?;
                println!("EQ {label}: {}", format_tilt(&tilt));
                if tilt.enabled
                    && let Ok(val) = client.call(Call::Status)
                    && let Ok(status) = serde_json::from_value::<Status>(val)
                {
                    let rate = status.graph_rate;
                    let max_end = 0.45 * f64::from(rate);
                    if rate > 0 && tilt.end_hz > max_end {
                        println!(
                            "note: end_hz ({:.1} Hz) is clamped to {max_end:.1} Hz at {rate} Hz",
                            tilt.end_hz
                        );
                    }
                }
            }
        }
        EqCommand::Tone { bass, treble, off } => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            let mut profile = current.chain.eq.unwrap_or_default();
            let mut tone = profile.tone.unwrap_or_default();
            if off {
                tone = Default::default();
            }
            if let Some(db) = bass {
                tone.bass_db = db;
            }
            if let Some(db) = treble {
                tone.treble_db = db;
            }
            profile.tone = tone.is_active().then_some(tone);
            client.call(Call::SetEq(Some(profile)))?;
            println!("EQ tone: {}", format_tone(&tone));
        }
        EqCommand::Show => {
            let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
            if json {
                print_json(&serde_json::to_value(&current.chain.eq)?)?;
            } else {
                print_eq(current.chain.eq.as_ref());
            }
        }
    }
    Ok(0)
}

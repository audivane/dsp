//! Stored presets.

use super::*;

#[derive(Subcommand, Debug)]
pub enum PresetCommand {
    /// List presets (sorted by name).
    List,
    /// Print one preset as JSON.
    Show {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Save chain A (or, with --part, that part of it) as a preset and make
    /// it active.
    Save {
        #[arg(value_name = "NAME")]
        name: String,
        /// Replace an existing preset of the same name.
        #[arg(long)]
        overwrite: bool,
        /// A global preset holding only these parts (comma-separated;
        /// default: every part).
        #[arg(long, value_delimiter = ',', value_parser = parse_preset_part, conflicts_with = "part")]
        parts: Option<Vec<PresetPart>>,
    },
    /// Apply a preset's parts to chain A (the others stay) and make it active.
    Load {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Reset that part (needs --part) to its defaults, with no preset
    /// active: `save NAME` then saves it as a new one.
    Blank,
    /// Delete a preset.
    Delete {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Rename a preset.
    Rename {
        #[arg(value_name = "FROM")]
        from: String,
        #[arg(value_name = "TO")]
        to: String,
    },
    /// Import an Equalizer APO / AutoEQ file as an EQ preset (not loaded).
    Import {
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Preset name (default: the file name without extension).
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
}

pub(crate) fn print_presets(
    presets: &[audivane_protocol::ipc::PresetInfo],
    active: Option<&str>,
) -> CtlResult<()> {
    if presets.is_empty() {
        println!("no presets");
        return Ok(());
    }
    for preset in presets {
        println!(
            "{}{}",
            preset_line(preset),
            if active == Some(preset.name.as_str()) {
                "  (active)"
            } else {
                ""
            }
        );
    }
    Ok(())
}

pub(crate) fn preset_line(preset: &audivane_protocol::ipc::PresetInfo) -> String {
    format!(
        "{:<32} {:<10} {}",
        truncate(&preset.name, 32),
        preset_summary(preset),
        date(preset.modified_unix)
    )
}

pub(crate) fn parse_preset_part(text: &str) -> Result<PresetPart, String> {
    PresetPart::from_name(text).ok_or_else(|| {
        let names: Vec<&str> = PresetPart::ALL.iter().map(|part| part.name()).collect();
        format!("unknown part `{text}` (one of {})", names.join(", "))
    })
}

pub(crate) fn preset_summary(preset: &audivane_protocol::ipc::PresetInfo) -> String {
    let mut parts = Vec::new();
    // A global preset holding some parts only names them.
    if preset.part.is_none() && preset.parts.len() < PresetPart::ALL.len() {
        let names: Vec<&str> = preset.parts.iter().map(|part| part.name()).collect();
        parts.push(names.join("+"));
    }
    if preset.bands > 0 {
        parts.push(format!(
            "{} band{}",
            preset.bands,
            if preset.bands == 1 { "" } else { "s" }
        ));
    }
    if preset.convolution > 0 {
        parts.push(format!(
            "{} IR{}",
            preset.convolution,
            if preset.convolution == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        "flat".to_string()
    } else {
        parts.join(", ")
    }
}

/// Unix seconds → `YYYY-MM-DD HH:MM` (UTC), without a date library.
pub(crate) fn date(unix: u64) -> String {
    let secs = unix as i64;
    let days = secs.div_euclid(86_400);
    let time = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        time / 3600,
        (time % 3600) / 60
    )
}

pub(crate) fn preset_dispatch(
    client: &mut Client,
    part: Option<PresetPart>,
    command: PresetCommand,
    json: bool,
) -> CtlResult<i32> {
    match command {
        PresetCommand::List => {
            let value = client.call(Call::ListPresets)?;
            let presets: Vec<audivane_protocol::ipc::PresetInfo> = serde_json::from_value(value)?;
            let presets: Vec<_> = presets.into_iter().filter(|p| p.part == part).collect();
            if json {
                print_json(&serde_json::to_value(&presets)?)?;
            } else {
                let status = serde_json::from_value::<audivane_protocol::ipc::Status>(
                    client.call(Call::Status)?,
                )
                .ok();
                let active: Option<String> = status.and_then(|status| match part {
                    None => status.preset.map(|preset| preset.name),
                    Some(part) => status
                        .part_presets
                        .into_iter()
                        .find(|state| state.part == part)
                        .map(|state| state.name),
                });
                print_presets(&presets, active.as_deref())?;
            }
        }
        PresetCommand::Show { name } => {
            let value = client.call(Call::GetPreset { name, part })?;
            print_json(&value)?;
        }
        PresetCommand::Save {
            name,
            overwrite,
            parts,
        } => {
            let value = client.call(Call::SavePreset {
                name,
                overwrite,
                part,
                parts,
            })?;
            let info: audivane_protocol::ipc::PresetInfo = serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&info)?);
            } else {
                println!("saved preset {:?} ({})", info.name, preset_summary(&info));
            }
        }
        PresetCommand::Load { name } => {
            client.call(Call::LoadPreset {
                name: name.clone(),
                part,
            })?;
            println!("loaded preset {name:?}");
        }
        PresetCommand::Blank => {
            let Some(part) = part else {
                bail!(
                    "preset blank needs --part (eq, convolution, stereo, harmonics, upsampling or output)"
                );
            };
            client.call(Call::BlankPreset { part })?;
            println!("{} reset to defaults, no preset active", part.name());
        }
        PresetCommand::Delete { name } => {
            client.call(Call::DeletePreset {
                name: name.clone(),
                part,
            })?;
            println!("deleted preset {name:?}");
        }
        PresetCommand::Rename { from, to } => {
            let value = client.call(Call::RenamePreset {
                from: from.clone(),
                to: to.clone(),
                part,
            })?;
            let info: audivane_protocol::ipc::PresetInfo = serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&info)?);
            } else {
                println!("renamed preset {from:?} to {:?}", info.name);
            }
        }
        PresetCommand::Import { file, name } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let name = match name {
                Some(name) => name,
                None => file
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        anyhow::anyhow!("{} has no usable file name; pass --name", file.display())
                    })?,
            };
            let value = client.call(Call::ImportApo {
                name: name.clone(),
                text,
            })?;
            let info: audivane_protocol::ipc::PresetInfo = serde_json::from_value(value)?;
            if json {
                println!("{}", serde_json::to_string(&info)?);
            } else {
                println!(
                    "imported preset {:?} ({})",
                    info.name,
                    preset_summary(&info)
                );
            }
        }
    }
    Ok(0)
}

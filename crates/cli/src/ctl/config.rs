//! Whole-configuration get and set.

use super::*;

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    /// Print the current configuration as JSON.
    Get,
    /// Replace the configuration from a JSON file (`-` reads stdin). The
    /// level (volume, balance, mute) is kept: set it with `volume`.
    Set {
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },
}

pub(crate) fn config_line(config: &audivane_protocol::ipc::EngineConfig) -> String {
    let mut text = format!(
        "config: device {}, dsp {}",
        config.device,
        if config.dsp_enabled { "on" } else { "off" }
    );
    text.push_str(&format!(
        ", {}",
        describe_upsampler(&config.chain.upsampler)
    ));
    match &config.active_preset {
        Some(name) => text.push_str(&format!(", preset {name:?}")),
        None => text.push_str(", no preset"),
    }
    text
}

pub(crate) fn config_dispatch(client: &mut Client, command: ConfigCommand) -> CtlResult<i32> {
    match command {
        ConfigCommand::Get => {
            let value = client.call(Call::GetConfig)?;
            print_json(&value)?;
        }
        ConfigCommand::Set { file } => {
            let text = if file.as_os_str() == "-" {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                text
            } else {
                std::fs::read_to_string(&file)
                    .with_context(|| format!("cannot read {}", file.display()))?
            };
            let config: EngineConfig = serde_json::from_str(&text)
                .with_context(|| format!("{} is not a valid config JSON", file.display()))?;
            client.call(Call::SetConfig(config))?;
            println!("configuration applied");
        }
    }
    Ok(0)
}

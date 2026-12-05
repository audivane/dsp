//! ALSA device listing and channel assignment.

use super::*;

/// An `--output-channels` value: `L,R`, two device channels from 0.
pub(crate) fn parse_output_channels(arg: &str) -> Result<OutputChannels, String> {
    let (l, r) = arg
        .split_once(',')
        .ok_or_else(|| format!("{arg:?}: give two channels as L,R (e.g. 2,3)"))?;
    let channel = |s: &str| {
        s.trim()
            .parse::<u32>()
            .map_err(|_| format!("{s:?} is not a channel number (from 0)"))
    };
    let pair = OutputChannels([channel(l)?, channel(r)?]);
    match pair.error() {
        Some(e) => Err(e),
        None => Ok(pair),
    }
}

#[derive(Debug, Subcommand)]
pub enum DevicesCommand {
    /// Say which card each output is, when identical DACs moved USB ports
    /// (`status` lists the outputs held): OUTPUT DEVICE pairs, OUTPUT being
    /// `master` or a follower's device as configured, e.g.
    /// `assign master hw:CARD=USB,DEV=0 hw:CARD=USB,DEV=0 hw:CARD=USB_1,DEV=0`.
    Assign {
        #[arg(value_name = "OUTPUT DEVICE", num_args = 2.., required = true)]
        pairs: Vec<String>,
    },
}

pub(crate) fn print_devices(devices: &[audivane_protocol::ipc::DeviceInfo]) -> CtlResult<()> {
    if devices.is_empty() {
        println!("no ALSA playback devices (see /proc/asound/pcm)");
        return Ok(());
    }
    println!(
        "{:<28} {:<10} {:<28} {:<9} {:<9} ACTIVE",
        "DEVICE", "CARD", "NAME", "KIND", "CHANNELS"
    );
    for device in devices {
        let name = match &device.suffix {
            Some(suffix) => format!("{} ({suffix})", device.name),
            None => device.name.clone(),
        };
        let channels: Vec<String> = device.channels.iter().map(u32::to_string).collect();
        println!(
            "{:<28} {:<10} {:<28} {:<9} {:<9} {}",
            device.id,
            truncate(&device.card, 10),
            truncate(&name, 28),
            if device.hdmi {
                "hdmi"
            } else if device.loopback {
                "loopback"
            } else {
                "analog"
            },
            if channels.is_empty() {
                "-".to_string()
            } else {
                channels.join(",")
            },
            if device.active { "yes" } else { "" }
        );
    }
    Ok(())
}

/// `device hw:CARD=USB,DEV=0, opens at 8 channels (takes 8), left/right on 2/3`.
pub(crate) fn device_line(
    config: &EngineConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> String {
    let pair = config.output_channels.unwrap_or(OutputChannels::DEFAULT);
    let mut s = format!("device {}", config.device);
    if let Some(c) = caps.filter(|c| c.device == config.device) {
        let takes = if c.channels_min == c.channels_max {
            c.channels_min.to_string()
        } else {
            format!("{}-{}", c.channels_min, c.channels_max)
        };
        s += &format!(", opens at {} channels (takes {takes})", c.channels);
    }
    s += &format!(", left/right on {pair}");
    s
}

pub(crate) fn devices_assign(
    client: &mut Client,
    pairs: Vec<String>,
    json: bool,
) -> CtlResult<i32> {
    if !pairs.len().is_multiple_of(2) {
        return Err(anyhow::anyhow!("assign takes OUTPUT DEVICE pairs").into());
    }
    let assignments = pairs
        .chunks(2)
        .map(|p| audivane_protocol::ipc::DeviceAssignment {
            output: p[0].clone(),
            device: p[1].clone(),
        })
        .collect();
    client.call(Call::AssignDevices { assignments })?;
    if !json {
        println!("outputs assigned");
    }
    Ok(0)
}

pub(crate) fn device_set(
    client: &mut Client,
    device: Option<String>,
    output_channels: Option<OutputChannels>,
    json: bool,
) -> CtlResult<i32> {
    if device.is_some() || output_channels.is_some() {
        let device = match device {
            Some(d) => d,
            None => {
                let c: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
                c.device
            }
        };
        client.call(Call::SetDevice {
            device,
            output_channels,
        })?;
    }
    let config: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let st: Status = serde_json::from_value(client.call(Call::Status)?)?;
    if json {
        print_json(&serde_json::json!({
            "device": config.device,
            "output_channels": config.output_channels.unwrap_or(OutputChannels::DEFAULT),
            "device_caps": st.device_caps,
        }))?;
    } else {
        println!("{}", device_line(&config, st.device_caps.as_ref()));
    }
    Ok(0)
}

pub(crate) fn devices_list(client: &mut Client, json: bool) -> CtlResult<i32> {
    let value = client.call(Call::ListDevices)?;
    if json {
        print_json(&value)?;
    } else {
        let devices: Vec<audivane_protocol::ipc::DeviceInfo> = serde_json::from_value(value)?;
        print_devices(&devices)?;
    }
    Ok(0)
}

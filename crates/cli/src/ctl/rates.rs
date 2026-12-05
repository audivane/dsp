//! Graph sample rates and bypass resampling.

use super::*;

#[derive(Args, Debug)]
pub struct RatesArgs {
    /// Allow these rates in Hz (e.g. 352800 384000).
    #[arg(long, value_name = "HZ", num_args = 1..)]
    pub enable: Vec<u32>,
    /// Stop allowing these rates; a disabled default moves to the nearest
    /// allowed rate (same family first).
    #[arg(long, value_name = "HZ", num_args = 1..)]
    pub disable: Vec<u32>,
    /// Make this (allowed) rate the default.
    #[arg(long, value_name = "HZ")]
    pub default: Option<u32>,
    /// Who converts the rate for Direct and DSP off when the DAC does not
    /// play the source rate: the engine (stays at the source rate, a fixed
    /// filter to the DAC's native rate; the default) or PipeWire (moves the
    /// graph and resamples the stream). A native rate is always bit-perfect.
    #[arg(long, value_enum, value_name = "WHO")]
    pub bypass_resampler: Option<BypassResamplerArg>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BypassResamplerArg {
    Engine,
    Pipewire,
}

impl From<BypassResamplerArg> for audivane_protocol::ipc::BypassResampler {
    fn from(a: BypassResamplerArg) -> Self {
        match a {
            BypassResamplerArg::Engine => Self::Engine,
            BypassResamplerArg::Pipewire => Self::Pipewire,
        }
    }
}

pub(crate) fn rates_dispatch(client: &mut Client, args: RatesArgs, json: bool) -> CtlResult<i32> {
    let mut current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    let changing = !args.enable.is_empty()
        || !args.disable.is_empty()
        || args.default.is_some()
        || args.bypass_resampler.is_some();
    if changing {
        let rate = &mut current.rate;
        if let Some(who) = args.bypass_resampler {
            rate.bypass_resampler = who.into();
        }
        for r in &args.enable {
            if !audivane_protocol::ALLOWED_RATES.contains(r) {
                bail!(
                    "{r} Hz is not a rate the engine runs at ({})",
                    audivane_protocol::ALLOWED_RATES
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            if !rate.allowed_rates.contains(r) {
                rate.allowed_rates.push(*r);
            }
        }
        rate.allowed_rates.retain(|r| !args.disable.contains(r));
        if rate.allowed_rates.is_empty() {
            bail!("at least one rate must stay allowed");
        }
        if let Some(d) = args.default {
            if !rate.allowed_rates.contains(&d) {
                bail!("{d} Hz is not allowed; add it with --enable {d}");
            }
            rate.default_rate = d;
        }
        // The daemon sorts the list and moves a disabled default.
        client.call(Call::SetConfig(current))?;
        current = serde_json::from_value(client.call(Call::GetConfig)?)?;
    }
    if json {
        print_json(&serde_json::to_value(&current.rate)?)?;
    } else {
        let list: Vec<String> = current
            .rate
            .allowed_rates
            .iter()
            .map(|&r| {
                if r == current.rate.default_rate {
                    format!("{r}*")
                } else {
                    r.to_string()
                }
            })
            .collect();
        println!("allowed rates: {} Hz (* default)", list.join(", "));
        println!(
            "bypass resampler: {} (Direct and DSP off at a rate the DAC lacks)",
            match current.rate.bypass_resampler {
                audivane_protocol::ipc::BypassResampler::Engine => "engine",
                audivane_protocol::ipc::BypassResampler::Pipewire => "pipewire",
            }
        );
    }
    Ok(0)
}

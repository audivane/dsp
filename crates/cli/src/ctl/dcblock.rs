//! DC-blocking high-pass command.

use super::*;

pub(crate) fn summarize_dc_block(dc: Option<&DcBlockConfig>) -> String {
    let Some(dc) = dc else {
        return "off".to_string();
    };
    if dc.enabled {
        format!("on ({} Hz)", dc.cutoff_hz)
    } else {
        format!("off ({} Hz)", dc.cutoff_hz)
    }
}

pub(crate) fn dcblock_dispatch(
    client: &mut Client,
    state: Option<OnOff>,
    cutoff: Option<f64>,
    json: bool,
) -> CtlResult<i32> {
    let current: EngineConfig = serde_json::from_value(client.call(Call::GetConfig)?)?;
    match (state, cutoff) {
        (None, None) => {
            if json {
                print_json(&serde_json::to_value(current.chain.dc_block)?)?;
            } else {
                println!(
                    "dc-block: {}",
                    summarize_dc_block(current.chain.dc_block.as_ref())
                );
            }
        }
        (state, cutoff) => {
            let prev = current.chain.dc_block;
            let enabled = match state {
                Some(OnOff::On) => true,
                Some(OnOff::Off) => false,
                None => prev.is_some_and(|c| c.enabled),
            };
            let cutoff_hz = cutoff.unwrap_or_else(|| prev.map_or(5.0, |c| c.cutoff_hz));
            let cfg = DcBlockConfig { enabled, cutoff_hz };
            client.call(Call::SetDcBlock(Some(cfg)))?;
            if json {
                print_json(&serde_json::to_value(cfg)?)?;
            } else {
                println!("dc-block set: {}", summarize_dc_block(Some(&cfg)));
            }
        }
    }
    Ok(0)
}

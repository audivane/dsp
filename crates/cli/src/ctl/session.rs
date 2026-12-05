//! Daemon lifecycle and self-test commands.

use super::*;

pub(crate) fn dsp(client: &mut Client, state: OnOff) -> CtlResult<i32> {
    let enabled = state == OnOff::On;
    client.call(Call::SetDspEnabled { enabled })?;
    println!(
        "DSP {}",
        if enabled {
            "on"
        } else {
            "off (bit-perfect path)"
        }
    );
    Ok(0)
}

pub(crate) fn selftest(client: &mut Client, json: bool) -> CtlResult<i32> {
    let value = client.call(Call::SelfTest)?;
    let result: audivane_protocol::ipc::SelfTestResult = serde_json::from_value(value)?;
    if json {
        println!("{}", serde_json::to_string(&result)?);
    } else {
        println!(
            "self-test: {} ({} frames at {} Hz)",
            if result.passed { "PASS" } else { "FAIL" },
            result.frames,
            result.rate
        );
        println!("expected: {}", result.expected_hash);
        println!("actual:   {}", result.actual_hash);
        if !result.detail.is_empty() {
            println!("detail:   {}", result.detail);
        }
    }
    if !result.passed {
        return Ok(1);
    }
    Ok(0)
}

pub(crate) fn release(client: &mut Client) -> CtlResult<i32> {
    client.call(Call::ReleaseDevice)?;
    println!("device released");
    Ok(0)
}

pub(crate) fn acquire(client: &mut Client) -> CtlResult<i32> {
    client.call(Call::AcquireDevice)?;
    println!("device acquired");
    Ok(0)
}

pub(crate) fn shutdown(client: &mut Client) -> CtlResult<i32> {
    client.call(Call::Shutdown)?;
    println!("audivane-dsp stopping");
    Ok(0)
}

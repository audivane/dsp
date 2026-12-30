//! Measure a custom deck without installing a circuit or starting playback.
//! Usage: harmonics_quick_fit [deck.txt] [load-ohm]
use audivane_dsp_core::harmonics::circuit::custom::import::quick_draft;
use audivane_protocol::LoadRef;
use std::sync::atomic::AtomicBool;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let deck = match args.next() {
        Some(path) => std::fs::read_to_string(path)?,
        None => {
            include_str!("../../protocol/catalog/circuits/complementary-headphone.txt").to_owned()
        }
    };
    let ohm = args.next().map(|v| v.parse()).transpose()?.unwrap_or(300.0);
    let reply = quick_draft(
        &deck,
        |_| LoadRef::Resistor { ohm },
        &AtomicBool::new(false),
    );
    println!("{}", serde_json::to_string_pretty(&reply)?);
    if reply.quick_fit.is_none() {
        return Err("no usable approximation".into());
    }
    Ok(())
}

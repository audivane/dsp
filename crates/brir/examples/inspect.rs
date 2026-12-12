//! Inspect a SOFA or HeSuVi/Impulcifer WAV the way the `binaural` crossfeed
//! mode loads it: the chosen positions, their angular distance, the rate,
//! the length and the level rule's constant.
//!
//! `cargo run -p audivane-dsp-brir --example inspect -- <file> [azimuth]
//! [elevation]`
//!
//! With `--dump <dir>` it also writes the four selected responses at the
//! file's rate as raw little-endian f64 (`ll`, `lr`, `rl`, `rr`) plus
//! `meta.txt`, for comparing against a reference reader.

use audivane_dsp_brir::{Angles, load};
use audivane_dsp_core::stereo::binaural::{Binaural, BinauralSet};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = PathBuf::from(args.first().expect("a SOFA or WAV path"));
    let mut angles = Angles::default();
    let mut dump: Option<PathBuf> = None;
    let mut numbers = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--dump" {
            dump = args.get(i + 1).map(PathBuf::from);
            i += 2;
            continue;
        }
        if let Ok(v) = args[i].parse::<f64>() {
            numbers.push(v);
        }
        i += 1;
    }
    if let Some(&az) = numbers.first() {
        angles.azimuth_deg = az;
    }
    if let Some(&el) = numbers.get(1) {
        angles.elevation_deg = el;
    }
    let set = load(&path, angles).expect("load");
    report(&set, angles);
    if let Some(dir) = dump {
        dump_raw(&set, &dir);
    }
}

fn report(set: &BinauralSet, angles: Angles) {
    println!("file: {}", set.source);
    println!("rate: {} Hz", set.sample_rate);
    println!("length: {} taps", set.irs[0].len());
    for (name, p) in [("left", &set.left), ("right", &set.right)] {
        println!(
            "{name}: {:.1}° azimuth, {:.1}° elevation, {:.2} m, within {:.2}° of {:+.1}°/{:+.1}°",
            p.azimuth_deg,
            p.elevation_deg,
            p.distance_m,
            p.distance_deg,
            p.requested_azimuth_deg,
            p.requested_elevation_deg
        );
    }
    if let Some(note) = &set.note {
        println!("note: {note}");
    }
    // The engine's constant, at the file's own rate.
    match Binaural::try_new(set, f64::from(set.sample_rate), 1024) {
        Ok(b) => {
            println!(
                "level: {:+.2} dB, worst-case peak {:+.2} dB",
                b.level_db(),
                audivane_dsp_core::math::db::lin_to_db(b.peak_gain_bound())
            );
            let gains = audivane_dsp_core::convolution::safety::row_gains(
                &b.conv_irs(),
                f64::from(set.sample_rate),
                2,
                20.0,
            );
            for g in gains {
                println!(
                    "row {}: sine peak {:+.2} dB, below 20 Hz {:+.2} dB at {:.1} Hz",
                    if g.output == 0 { "L" } else { "R" },
                    g.peak_db,
                    g.low_db,
                    g.low_hz
                );
            }
        }
        Err(e) => println!("level: not built: {e}"),
    }
    println!(
        "requested: ±{:.1}° azimuth, {:.1}° elevation",
        angles.azimuth_deg, angles.elevation_deg
    );
    let cfg = audivane_protocol::CrossfeedConfig {
        enabled: true,
        mode: audivane_protocol::CrossfeedMode::Binaural,
        ..Default::default()
    };
    match audivane_dsp_core::stereo::crossfeed::Crossfeed::try_new_with(
        &cfg,
        f64::from(set.sample_rate),
        2,
        1024,
        Some(set),
    ) {
        Ok(cf) => println!(
            "loudness change: mono {:+.2} dB, stereo (rho 0.5) {:+.2} dB",
            cf.loudness_change_db(1.0),
            cf.loudness_change_db(0.5)
        ),
        Err(e) => println!("loudness change: not built: {e}"),
    }
}

fn dump_raw(set: &BinauralSet, dir: &std::path::Path) {
    std::fs::create_dir_all(dir).expect("dump dir");
    for (name, ir) in ["ll", "lr", "rl", "rr"].iter().zip(&set.irs) {
        let mut bytes = Vec::with_capacity(ir.len() * 8);
        for x in ir {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
        std::fs::write(dir.join(name), bytes).expect("write ir");
    }
    let meta = format!(
        "source={}\nrate={}\nlen={}\nleft_az={}\nleft_el={}\nleft_dist={}\nright_az={}\nright_el={}\nright_dist={}\n",
        set.source,
        set.sample_rate,
        set.irs[0].len(),
        set.left.azimuth_deg,
        set.left.elevation_deg,
        set.left.distance_deg,
        set.right.azimuth_deg,
        set.right.elevation_deg,
        set.right.distance_deg,
    );
    std::fs::write(dir.join("meta.txt"), meta).expect("write meta");
    println!("wrote {}", dir.display());
}

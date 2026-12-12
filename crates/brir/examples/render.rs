//! Render one file through the binaural crossfeed stage and dump the signal
//! and the stage's (resampled, level-scaled) responses, for comparing with a
//! reference convolution.
//!
//! `cargo run -p audivane-dsp-brir --example render -- <file> <rate> <kind>
//! <dir>`, kind one of `impulse`, `sweep`, `noise`.

use audivane_dsp_brir::{Angles, load};
use audivane_dsp_core::Stage;
use audivane_dsp_core::stereo::crossfeed::Crossfeed;
use audivane_protocol::{CrossfeedConfig, CrossfeedMode};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = PathBuf::from(&args[0]);
    let rate: u32 = args[1].parse().unwrap();
    let kind = &args[2];
    let dir = PathBuf::from(&args[3]);

    let set = load(&path, Angles::default()).expect("load");
    let cfg = CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        ..CrossfeedConfig::default()
    };
    let max_block = 64;
    let mut cf =
        Crossfeed::try_new_with(&cfg, f64::from(rate), 2, max_block, Some(&set)).expect("build");
    let latency = cf.latency_frames();
    let n = 8192 + latency;
    let mut l = vec![0.0; n];
    let mut r = vec![0.0; n];
    match kind.as_str() {
        "impulse" => {
            l[0] = 1.0;
            r[100] = 1.0;
        }
        "sweep" => {
            for i in 0..n {
                let t = i as f64 / f64::from(rate);
                let f = 20.0 * (1000f64).powf(t / 2.0);
                l[i] = 0.5 * (2.0 * std::f64::consts::PI * f * t).sin();
                r[i] = 0.4 * (2.0 * std::f64::consts::PI * f * 0.9 * t).cos();
            }
        }
        _ => {
            let mut s: u64 = 0x5EED_1234;
            for i in 0..n {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                l[i] = ((s >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 0.6;
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                r[i] = ((s >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 0.6;
            }
        }
    }
    let in_l = l.clone();
    let in_r = r.clone();
    let mut pos = 0;
    while pos < n {
        let e = (pos + max_block).min(n);
        cf.process(&mut [&mut l[pos..e], &mut r[pos..e]]);
        pos = e;
    }

    std::fs::create_dir_all(&dir).expect("dir");
    let dump = |name: &str, v: &[f64]| {
        let mut bytes = Vec::with_capacity(v.len() * 8);
        for x in v {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
        std::fs::write(dir.join(name), bytes).expect("write");
    };
    dump("in_l", &in_l);
    dump("in_r", &in_r);
    dump("out_l", &l);
    dump("out_r", &r);
    let paths = cf.binaural_paths().expect("binaural");
    for (name, ir) in ["ll", "lr", "rl", "rr"].iter().zip(paths) {
        dump(name, ir);
    }
    let meta = format!(
        "rate={rate}\nkind={kind}\nlatency={latency}\nlevel_db={}\nleft_az={}\nleft_dist={}\nright_az={}\nright_dist={}\n",
        cf.level_db(),
        set.left.azimuth_deg,
        set.left.distance_deg,
        set.right.azimuth_deg,
        set.right.distance_deg,
    );
    std::fs::write(dir.join("meta.txt"), meta).expect("write meta");
    println!(
        "{} {} Hz {}: latency {latency}, level {:+.2} dB, L {:.1}° ({:.2}° off), R {:.1}° ({:.2}° off)",
        path.display(),
        rate,
        kind,
        cf.level_db(),
        set.left.azimuth_deg,
        set.left.distance_deg,
        set.right.azimuth_deg,
        set.right.distance_deg
    );
}

//! Compare a Roomcal SimpleFreeFieldHRIR export with its selected four-path WAV.
//! Arguments: SOFA WAV AZIMUTH_DEG [ELEVATION_DEG]. No playback device is used.
use audivane_dsp_brir::{Angles, load};
use std::error::Error;
use std::path::Path;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(3..=4).contains(&args.len()) {
        return Err("expected SOFA WAV AZIMUTH_DEG [ELEVATION_DEG]".into());
    }
    let set = load(
        Path::new(&args[0]),
        Angles {
            azimuth_deg: args[2].parse()?,
            elevation_deg: args.get(3).map_or(Ok(0.), |x| x.parse())?,
        },
    )?;
    let mut wav = hound::WavReader::open(&args[1])?;
    let spec = wav.spec();
    if spec.channels != 4
        || spec.sample_rate != set.sample_rate
        || set.irs.iter().any(|ir| ir.len() != wav.duration() as usize)
    {
        return Err("rate, channels or length mismatch".into());
    }
    let mut error = [0.; 4];
    let mut power = [0.; 4];
    for (k, sample) in wav.samples::<f32>().enumerate() {
        let ch = k % 4;
        let y = set.irs[ch][k / 4];
        error[ch] += (f64::from(sample?) - y).powi(2);
        power[ch] += y * y;
    }
    for (i, path) in ["LL", "LR", "RL", "RR"].iter().enumerate() {
        let ratio = if error[i] == 0. {
            0.
        } else {
            (error[i] / power[i]).sqrt()
        };
        println!("{path} relative RMS {ratio:e}");
        if !ratio.is_finite() || ratio > 1e-6 {
            return Err("SOFA and WAV disagree".into());
        }
    }
    Ok(())
}

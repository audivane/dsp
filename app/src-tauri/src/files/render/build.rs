//! The offline file chain shared by the desktop and WASI player.
//! Uploaded fits have no saved compensation metadata. Resolve it from
//! the exact bytes used to render. Desktop profiles keep the saved check.
use super::check_cancel;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::convolution::conv::MAX_COMBINED_IR_TAPS;
use audivane_dsp_core::convolution::matrix::{
    LoadedConv, LoadedTap, check_item_shape, combine_conv,
};
use audivane_dsp_core::coupled_fit::{
    CoupledFit, MAX_PROFILE_BYTES,
    physical::{PhysicalDesign, PhysicalProfile, PhysicalSpeaker},
};
use audivane_dsp_core::harmonics::at_wiring_volume;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_dsp_core::upsampling::{design, resample::resample_ir};
use audivane_protocol::{
    ChainConfig, ConvolutionConfig, CrossfeedMode, DitherKind, LimiterMode, MAX_INTEGER_RATIO,
    MAX_OUTPUT_RATE, RateTarget, chain_max_block,
    ipc::{MAX_QUANTUM, MIN_QUANTUM, VOLUME_MAX_DB, VOLUME_MIN_DB, VolumeConfig},
    is_output_rate, resolve_rate_ratio,
};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
pub struct SpeakerInput {
    pub uploaded: bool,
    pub profile: Option<PhysicalProfile>,
    pub design: Option<PhysicalDesign>,
}

enum Model {
    Fit(Box<CoupledFit>),
    Physical(Box<PhysicalSpeaker>),
}

#[derive(serde::Deserialize)]
struct Header {
    version: String,
}

fn load_speaker(
    config: &mut ChainConfig,
    input: SpeakerInput,
    rate: u32,
    destination: bool,
    cancel: &AtomicBool,
) -> Result<Option<Model>, String> {
    let Some(speaker) = config.speaker.as_mut().filter(|s| s.enabled) else {
        if input.design.is_some() {
            return Err("Physical edits require an enabled physical design.".into());
        }
        return Ok(None);
    };
    speaker.validate()?;
    if rate != 48_000 {
        return Err("Speaker Lab requires a 48 kHz source file.".into());
    }
    let path = Path::new(&speaker.path);
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        return Err("Select a Speaker Lab .json profile.".into());
    }
    check_cancel(cancel)?;
    let verify = |compensated: bool| -> Result<(), String> {
        if compensated && !destination {
            return Err("This Speaker Lab profile includes Roomcal. Choose DSP + Roomcal for comparison or DSP + destination for export.".into());
        }
        if compensated
            && config
                .convolution
                .iter()
                .any(|c| c.enabled && c.calibration)
        {
            return Err("This Speaker Lab profile already includes Roomcal. Disable the separate calibration.".into());
        }
        Ok(())
    };
    let invalid = |e| format!("Invalid Speaker Lab profile: {e}");
    if let Some(profile) = input.profile {
        verify(profile.has_destination())?;
        speaker.compensated = profile.has_destination();
        let full = profile.build(input.design, cancel).map_err(invalid)?;
        return Ok(Some(Model::Physical(Box::new(full))));
    }
    let mut options = File::options();
    options.read(true);
    // A profile replaced with a FIFO must not block cancellation.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let read_error = |e| format!("Cannot read Speaker Lab profile: {e}");
    let file = options.open(path).map_err(read_error)?;
    let meta = file.metadata().map_err(read_error)?;
    if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES as u64 {
        return Err(format!(
            "Speaker Lab requires a regular file of at most {MAX_PROFILE_BYTES} bytes."
        ));
    }
    let mut source = BufReader::new(file);
    // Speaker Lab emits the version first. Avoid a full second pass over
    // room samples. Reordered JSON still uses the strict model parsers.
    let prefix = source.fill_buf().map_err(read_error)?;
    let physical = if prefix.starts_with(br#"{"version":"speaker-physical-1""#) {
        true
    } else if prefix.starts_with(br#"{"version":"coupled-fit-1""#) {
        false
    } else {
        let header: Header =
            serde_json::from_reader((&mut source).take(MAX_PROFILE_BYTES as u64 + 1))
                .map_err(|e| invalid(e.to_string()))?;
        source.rewind().map_err(read_error)?;
        header.version == "speaker-physical-1"
    };
    check_cancel(cancel)?;
    let model = if physical {
        let profile = PhysicalProfile::read(source, cancel).map_err(invalid)?;
        verify(profile.has_destination())?;
        let full = profile.build(input.design, cancel).map_err(invalid)?;
        speaker.compensated = full.has_destination();
        Model::Physical(Box::new(full))
    } else {
        if input.design.is_some() {
            return Err("Physical edits cannot be applied to a fitted model.".into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        source
            .take(MAX_PROFILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(read_error)?;
        check_cancel(cancel)?;
        let fit = CoupledFit::from_json(&bytes).map_err(invalid)?;
        if input.uploaded {
            speaker.compensated = fit.has_destination();
        }
        verify(speaker.compensated)?;
        Model::Fit(Box::new(fit))
    };
    check_cancel(cancel)?;
    Ok(Some(model))
}

fn read_ir(
    item: &ConvolutionConfig,
    path: &Path,
    rate: u32,
    cancel: &AtomicBool,
) -> Result<Vec<Vec<f64>>, String> {
    check_cancel(cancel)?;
    let mut reader = hound::WavReader::open(path).map_err(|e| e.to_string())?;
    let spec = reader.spec();
    let frames = u64::from(reader.duration());
    let channels = usize::from(spec.channels);
    if frames == 0
        || !(8_000..=MAX_OUTPUT_RATE).contains(&spec.sample_rate)
        || !(1..=32).contains(&spec.bits_per_sample)
        || frames * channels as u64 > 8 * MAX_COMBINED_IR_TAPS as u64
        || (frames * u64::from(rate)).div_ceil(u64::from(spec.sample_rate)) * channels as u64
            > 8 * MAX_COMBINED_IR_TAPS as u64
        || (frames * u64::from(rate)).div_ceil(u64::from(spec.sample_rate))
            > MAX_COMBINED_IR_TAPS as u64
    {
        return Err("Empty, unsupported or oversized impulse response".into());
    }
    let mut ir = vec![Vec::new(); channels];
    let mut push = |index: usize, sample: Result<f64, hound::Error>| -> Result<(), String> {
        if index.is_multiple_of(8192) {
            check_cancel(cancel)?;
        }
        let sample = sample.map_err(|e| e.to_string())?;
        if !sample.is_finite() {
            return Err("Non-finite impulse response".into());
        }
        ir[index % channels].push(sample);
        Ok(())
    };
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for (i, x) in reader.samples::<f32>().enumerate() {
                push(i, x.map(f64::from))?;
            }
        }
        hound::SampleFormat::Int => {
            let scale = f64::from(1u32 << (spec.bits_per_sample - 1));
            for (i, x) in reader.samples::<i32>().enumerate() {
                push(i, x.map(|v| f64::from(v) / scale))?;
            }
        }
    }
    // As in the daemon, authenticate the native channel-major f64 samples
    // before advancing the calibration IR, then resample the cropped IR.
    let start = if let Some(lead) = item.ir_lead.filter(|_| item.calibration) {
        let start = lead
            .frames_exact(spec.sample_rate)
            .filter(|&n| (n as u64) < frames)
            .ok_or("Invalid calibration IR lead")?;
        if start > 0 {
            let mut hash = Sha256::new();
            hash.update(spec.sample_rate.to_le_bytes());
            hash.update(spec.channels.to_le_bytes());
            for ch in &ir {
                hash.update((ch.len() as u64).to_le_bytes());
                for chunk in ch.chunks(8192) {
                    check_cancel(cancel)?;
                    for x in chunk {
                        hash.update(x.to_le_bytes());
                    }
                }
            }
            let digest = format!("{:x}", hash.finalize());
            let mut entries = item
                .matrix
                .iter()
                .flatten()
                .filter(|e| e.ir_path == path)
                .peekable();
            if entries.peek().is_none() || entries.any(|e| e.ir_digest.as_deref() != Some(&digest))
            {
                return Err("Calibration IR source changed, reload the bundle".into());
            }
        }
        start
    } else {
        0
    };
    for ch in &mut ir {
        check_cancel(cancel)?;
        if ch.len() as u64 != frames {
            return Err("Truncated impulse response".into());
        }
        ch.drain(..start);
        if spec.sample_rate != rate {
            *ch = resample_ir(ch, spec.sample_rate, rate);
            if ch.is_empty() {
                return Err("Impulse response is empty after resampling".into());
            }
        }
    }
    Ok(ir)
}

fn load_item(
    item: &ConvolutionConfig,
    rate: u32,
    cancel: &AtomicBool,
) -> Result<LoadedConv, String> {
    check_item_shape(item, 2).map_err(|e| format!("convolution{e}"))?;
    let gain_db = item.gain_db;
    if !gain_db.is_finite() || (!item.calibration && item.ir_lead.is_some()) {
        return Err("Invalid convolution gain or calibration lead".into());
    }
    let Some(entries) = &item.matrix else {
        return Ok(LoadedConv::Channels {
            irs: read_ir(item, &item.ir_path, rate, cancel)?,
            gain_db,
        });
    };
    // A stereo matrix has at most four routes. Decode each WAV once per
    // item so leads and digest checks never carry over to another item.
    let mut taps = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let path = &entry.ir_path;
        if entries[..i].iter().any(|e| e.ir_path == *path) {
            continue;
        }
        let mut irs = read_ir(item, path, rate, cancel)?;
        for (j, e) in entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.ir_path == *path)
        {
            let channel = match e.channel {
                Some(c) if c < irs.len() => c,
                None if irs.len() == 1 => 0,
                _ => return Err(format!("Invalid IR channel for matrix entry {j}")),
            };
            let reused = entries[j + 1..]
                .iter()
                .any(|other| other.ir_path == *path && other.channel.unwrap_or(0) == channel);
            taps.push(LoadedTap {
                input: e.input,
                output: e.output,
                ir: if reused {
                    irs[channel].clone()
                } else {
                    std::mem::take(&mut irs[channel])
                },
                gain_db: e.gain_db,
            });
        }
    }
    Ok(LoadedConv::Matrix { taps, gain_db })
}

pub(super) fn build(
    mut config: ChainConfig,
    rate: u32,
    quantum: u32,
    destination: bool,
    volume: &VolumeConfig,
    input: SpeakerInput,
    cancel: &AtomicBool,
) -> Result<(Chain, StereoGainRamp), String> {
    // Mirror the daemon's target_db and at_master_volume. The wiring's
    // initial knob position is skipped by IPC and affects drive from frame one.
    let requested = volume.volume_db.clamp(VOLUME_MIN_DB, VOLUME_MAX_DB);
    let knob = volume.max_volume_db.map_or(requested, |c| requested.min(c));
    if let Some(h) = &mut config.harmonics {
        *h = at_wiring_volume(h, knob);
    }
    if !(8_000..=768_000).contains(&rate)
        || !quantum.is_power_of_two()
        || !(MIN_QUANTUM..=MAX_QUANTUM).contains(&quantum)
        || !(16..=32).contains(&config.output.bits)
    {
        return Err("Unsupported source rate, quantum or output bit depth".into());
    }
    config.limiter.validate()?;
    // AutoHeadroom couples the live limiter to a learned, persistent DAC
    // cut. Keep only an explicitly requested Limit on the floating file tap.
    if config.limiter.mode == LimiterMode::AutoHeadroom {
        config.limiter.mode = LimiterMode::Off;
    }
    // The integer output is discarded. Delivery handles final dither.
    config.output.dither = DitherKind::None;
    let pitch = &config.pitch;
    if pitch.enabled
        && (pitch.reference_hz.is_some() != pitch.target_hz.is_some()
            || [pitch.reference_hz, pitch.target_hz]
                .into_iter()
                .flatten()
                .any(|hz| !hz.is_finite() || hz <= 0.)
            || usize::from(pitch.cents != 0.)
                + usize::from(pitch.semitones.is_some())
                + usize::from(pitch.reference_hz.is_some())
                > 1
            || !(-1200.0..=1200.0).contains(&pitch.effective_cents()))
    {
        return Err("Invalid pitch settings".into());
    }
    let target = config.upsampler.target;
    let valid = match target {
        RateTarget::Off => true,
        RateTarget::Ratio(r) => (1..=MAX_INTEGER_RATIO).contains(&r),
        RateTarget::Rate(r) => is_output_rate(r),
        RateTarget::MaxRate(r) | RateTarget::MaxRateAny(r) => {
            (44_100..=MAX_OUTPUT_RATE).contains(&r)
        }
    };
    if !valid {
        return Err("Invalid upsampler target".into());
    }
    let ratio = resolve_rate_ratio(target, rate);
    if (ratio.is_integer() && ratio.up > MAX_INTEGER_RATIO)
        || ratio.output_rate(rate).is_none_or(|r| r > MAX_OUTPUT_RATE)
        || (!ratio.is_integer() && !audivane_protocol::ratio::rational_geometry(rate, ratio))
    {
        return Err("Unsupported output rate".into());
    }
    if target != RateTarget::Off {
        let named = design::Named::of(&config.upsampler).map_err(|e| e.to_string())?;
        if named.preset.is_none() {
            design::check::check(&named.design).map_err(|e| e.to_string())?;
        }
    }
    let speaker = load_speaker(&mut config, input, rate, destination, cancel)?;
    if !destination {
        config.convolution.retain(|c| !c.calibration);
        if let Some(cf) = &mut config.crossfeed
            && cf.wants_binaural()
        {
            cf.mode = CrossfeedMode::None;
        }
    }
    let loaded = config
        .convolution
        .iter()
        .filter(|item| item.enabled)
        .map(|item| load_item(item, rate, cancel))
        .collect::<Result<Vec<_>, _>>()?;
    let irs = if loaded.is_empty() {
        None
    } else {
        let items: Vec<_> = loaded.iter().map(LoadedConv::as_item).collect();
        Some(combine_conv(&items, 2).map_err(|e| e.to_string())?)
    };
    drop(loaded);
    check_cancel(cancel)?;
    let brir = config
        .crossfeed
        .as_ref()
        .filter(|cf| cf.wants_binaural())
        .map(|cf| {
            let (native, frames) =
                audivane_dsp_brir::taps(&cf.binaural_path).map_err(|e| e.message)?;
            if !(8_000..=MAX_OUTPUT_RATE).contains(&native)
                || frames == 0
                || frames > MAX_COMBINED_IR_TAPS
                || (frames as u64 * u64::from(rate)).div_ceil(u64::from(native))
                    > MAX_COMBINED_IR_TAPS as u64
            {
                return Err("Empty, unsupported or oversized binaural response".to_string());
            }
            audivane_dsp_brir::load(
                &cf.binaural_path,
                audivane_dsp_brir::Angles {
                    azimuth_deg: cf.speaker_azimuth_deg,
                    elevation_deg: cf.speaker_elevation_deg,
                },
            )
            .map_err(|e| e.message)
        })
        .transpose()?;
    check_cancel(cancel)?;
    let physical = matches!(speaker, Some(Model::Physical(_)));
    let spec = ChainSpec {
        config,
        sample_rate: rate,
        channels: 2,
        // Bound cancellation latency on expensive circuit solves.
        max_block: if physical {
            chain_max_block(quantum, rate).min(64)
        } else {
            chain_max_block(quantum, rate)
        },
        irs,
    };
    let mut chain = match speaker {
        Some(Model::Physical(model)) => Chain::try_new_with_physical(spec, brir, model),
        Some(Model::Fit(model)) => Chain::try_new_with_speaker(spec, brir, Some(*model)),
        None => Chain::try_new_with_speaker(spec, brir, None),
    }
    .map_err(|e| e.to_string())?;
    chain.prepare_file_codec();
    let mut gain = StereoGainRamp::unity(chain.output_rate());
    // Core divides the in-stage knob out of this gain at the chain's end.
    // Post-amp master volume, balance and mute are monitor controls. Leave
    // them at unity for files while retaining the amp's own post_gain_db.
    if chain.volume_in_harmonics() {
        gain.set_volume_targets(knob, 0.0, false, false, false, false);
    }
    Ok((chain, gain))
}

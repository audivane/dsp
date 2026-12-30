//! Offline stereo rendering. Only the IRs and native chain state scale with
//! the filter lengths. Music and the end-of-stream flush use the same block.
use super::check as check_cancel;
use audivane_protocol::{ChainConfig, ipc::VolumeConfig};
use build::build;
mod build;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[cfg(test)]
mod tests;

const FRAME_BYTES: u64 = 8;
// Leave space for the WAV header in a classic 32-bit RIFF container.
const MAX_FRAMES: u64 = (u32::MAX as u64 - 128) / FRAME_BYTES;

#[derive(Default)]
pub(super) struct Scope {
    pub window: Option<(u64, u64)>,
    pub speaker: build::SpeakerInput,
}

/// A window retains [first, end) in whole seconds. Replay from frame zero
/// for DSP state, then flush at the exclusive end or EOF, whichever is first.
#[allow(clippy::too_many_arguments)]
pub(super) fn render(
    input: &Path,
    output: &Path,
    rate: u32,
    config: ChainConfig,
    quantum: u32,
    destination: bool,
    tail: bool,
    volume: &VolumeConfig,
    scope: Scope,
    cancel: &AtomicBool,
) -> Result<u32, String> {
    check_cancel(cancel)?;
    let mut source = File::open(input).map_err(|e| e.to_string())?;
    let meta = source.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 || !meta.len().is_multiple_of(FRAME_BYTES) {
        return Err("Expected complete stereo f32le frames".into());
    }
    let Scope { window, speaker } = scope;
    let (mut chain, mut gain) = build(config, rate, quantum, destination, volume, speaker, cancel)?;
    let (first, end) = window.unwrap_or((0, u64::MAX));
    let mut left = (meta.len() / FRAME_BYTES).min(end.saturating_mul(u64::from(rate)));
    if first.saturating_mul(u64::from(rate)) >= left {
        return Err("Empty render window".into());
    }
    let latency = chain.latency_out_frames();
    let extra = if tail && window.is_none() {
        chain
            .tail_out_frames()
            .checked_sub(latency)
            .ok_or("Invalid chain tail")?
    } else {
        0
    };
    // Keep the wide result until after the size check, even for sparse input files.
    let ratio = chain.ratio();
    let prefix = u128::from(first) * u128::from(chain.output_rate());
    let mut skip = latency as u128 + prefix;
    let total = (u128::from(left) * u128::from(ratio.up)).div_ceil(u128::from(ratio.down)) - prefix
        + extra as u128;
    if total > u128::from(MAX_FRAMES) {
        return Err("Rendered audio is too large".into());
    }
    let mut remaining = total as u64;
    let block = chain.max_block();
    let mut samples = vec![0f32; 2 * block];
    let mut tap = vec![0f32; 2 * chain.max_output_frames()];
    let mut quantized = vec![0i32; tap.len()];
    let mut bytes = vec![0u8; 4 * samples.len().max(tap.len())];
    check_cancel(cancel)?;
    let mut sink = File::create_new(output).map_err(|e| e.to_string())?;
    let result = (|| -> Result<u32, String> {
        while left != 0 || remaining != 0 {
            check_cancel(cancel)?;
            let frames = if left == 0 {
                samples.fill(0.0);
                block
            } else {
                let n = left.min(block as u64) as usize;
                source
                    .read_exact(&mut bytes[..8 * n])
                    .map_err(|e| e.to_string())?;
                for (x, b) in samples
                    .iter_mut()
                    .zip(bytes[..8 * n].as_chunks::<4>().0.iter())
                {
                    *x = f32::from_le_bytes(*b);
                    if !x.is_finite() {
                        return Err("Non-finite input sample".into());
                    }
                }
                left -= n as u64;
                n
            };
            let produced = chain.output_frames(frames);
            let start = skip.min(produced as u128) as usize;
            skip -= start as u128;
            chain.process_f32_with_gain_tapped(
                &samples[..frames * 2],
                &mut quantized[..produced * 2],
                &mut gain,
                (start < produced).then_some(&mut tap[..produced * 2]),
            );
            // A latched fault produces finite silence, including during
            // preroll and flushing. Never publish it as a successful render.
            if chain.codec_fault() {
                return Err("Codec processing failed.".into());
            }
            if let Some(fault) = chain.speaker_fault() {
                return Err(format!("Speaker Lab render failed: {fault:?}"));
            }
            if start == produced {
                continue;
            }
            let keep = (produced - start).min(remaining as usize);
            for (b, x) in bytes
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(&tap[2 * start..2 * (start + keep)])
            {
                if !x.is_finite() {
                    return Err("Non-finite rendered sample".into());
                }
                b.copy_from_slice(&x.to_le_bytes());
            }
            sink.write_all(&bytes[..8 * keep])
                .map_err(|e| e.to_string())?;
            remaining -= keep as u64;
        }
        check_cancel(cancel)?;
        sink.flush().map_err(|e| e.to_string())?;
        Ok(chain.output_rate())
    })();
    drop(sink);
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

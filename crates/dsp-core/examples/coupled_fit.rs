//! Streaming reference client. Each record is a little-endian f64 L/R pair.
//! Use "-" for stdin or stdout. Output includes 128 frames of latency.
//! Append --drain to finish a finite input without exciting the filters
//! beyond EOF. The default emits one frame per frame received.

use audivane_dsp_core::Stage;
use audivane_dsp_core::coupled_fit::{CoupledFit, MAX_PROFILE_BYTES};
use std::fs::File;
use std::io::{self, Read, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let drain = args.last().is_some_and(|arg| arg == "--drain");
    if drain {
        args.pop();
    }
    if !(3..=4).contains(&args.len()) {
        return Err(
            "usage: coupled_fit PROFILE.json INPUT.f64le OUTPUT.f64le [block[,block...]] [--drain]"
                .into(),
        );
    }
    let mut profile = Vec::new();
    File::open(&args[0])?
        .take(MAX_PROFILE_BYTES as u64 + 1)
        .read_to_end(&mut profile)?;
    let mut stage = CoupledFit::from_json(&profile)?;
    let blocks: Vec<_> = args
        .get(3)
        .map_or("128", String::as_str)
        .split(',')
        .map(str::parse::<usize>)
        .collect::<Result<_, _>>()?;
    if blocks.iter().any(|&n| !(1..=65536).contains(&n)) {
        return Err("block sizes must be in 1..=65536".into());
    }
    let mut input: Box<dyn Read> = if args[1] == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(&args[1])?)
    };
    let mut output: Box<dyn Write> = if args[2] == "-" {
        Box::new(io::stdout().lock())
    } else {
        Box::new(File::create_new(&args[2])?)
    };
    let capacity = *blocks.iter().max().unwrap();
    let mut bytes = vec![0; 16 * capacity.max(stage.latency_frames())];
    let mut left = vec![0.0; capacity];
    let mut right = vec![0.0; capacity];
    for frames in blocks.into_iter().cycle() {
        let mut used = 0;
        while used < frames * 16 {
            match input.read(&mut bytes[used..frames * 16]) {
                Ok(0) => break,
                Ok(n) => used += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let (frames, remainder) = bytes[..used].as_chunks_mut::<16>();
        if !remainder.is_empty() {
            return Err("truncated stereo frame".into());
        }
        let eof = used == 0;
        let mut pending = [[0.0; 128]; 2];
        let (l, r): (&[f64], &[f64]) = if eof {
            if !drain {
                break;
            }
            stage.drain(&mut pending);
            (&pending[0], &pending[1])
        } else {
            let n = frames.len();
            for (k, pair) in frames.iter().enumerate() {
                left[k] = f64::from_le_bytes(pair[..8].try_into()?);
                right[k] = f64::from_le_bytes(pair[8..].try_into()?);
            }
            stage.process(&mut [&mut left[..n], &mut right[..n]]);
            (&left[..n], &right[..n])
        };
        if let Some(fault) = stage.fault() {
            return Err(format!("coupled-fit fault: {fault:?}").into());
        }
        let out = &mut bytes[..16 * l.len()];
        for (k, pair) in out.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            pair[..8].copy_from_slice(&l[k].to_le_bytes());
            pair[8..].copy_from_slice(&r[k].to_le_bytes());
        }
        output.write_all(out)?;
        output.flush()?;
        if eof {
            break;
        }
    }
    Ok(())
}

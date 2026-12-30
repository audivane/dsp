//! Stateful, in-process stereo round trips. Each DSP side owns its own
//! codec history. Constructors run on the control thread.

pub mod aptx;
pub mod lc3;
pub mod ldac;
pub mod sbc;
#[cfg(target_os = "linux")]
pub mod worker;

use std::ffi::{c_int, c_void};

const FRAMES: usize = 240;
const LOOKAHEAD: usize = 120;
const CHANNELS: c_int = 2;
const SAMPLES: usize = FRAMES * CHANNELS as usize;
const MAX_PACKET: usize = 1275;

unsafe extern "C" {
    fn opus_encoder_get_size(channels: c_int) -> c_int;
    fn opus_decoder_get_size(channels: c_int) -> c_int;
    fn audivane_opus_init(encoder: *mut c_void, decoder: *mut c_void, bps: i32) -> c_int;
    fn opus_encode_float(
        encoder: *mut c_void,
        pcm: *const f32,
        frames: c_int,
        packet: *mut u8,
        capacity: i32,
    ) -> i32;
    fn opus_decode_float(
        decoder: *mut c_void,
        packet: *const u8,
        bytes: i32,
        pcm: *mut f32,
        frames: c_int,
        fec: c_int,
    ) -> c_int;
}

/// Owned, aligned storage for the opaque libopus state. Both states support
/// in-place initialization and require no destructor. Only construction
/// allocates. The library's optional malloc-based API is disabled at build time.
fn storage(bytes: c_int) -> Result<Box<[u128]>, String> {
    if bytes <= 0 {
        return Err("Opus state size unavailable".into());
    }
    Ok(vec![0; (bytes as usize).div_ceil(size_of::<u128>())].into_boxed_slice())
}

pub struct Opus {
    encoder: Box<[u128]>,
    decoder: Box<[u128]>,
    bps: i32,
    packet: [u8; MAX_PACKET],
    // Each consumed slot is immediately reused for the next encoder input.
    pcm: [f32; SAMPLES],
    cursor: usize,
    failed: bool,
}

impl Opus {
    /// Construct on the control thread. The bitrate is the total stereo rate.
    pub fn new(kbps: u32) -> Result<Self, String> {
        if !(32..=256).contains(&kbps) {
            return Err("Opus requires 32 to 256 kbps".into());
        }
        // SAFETY: The library accepts one or two channels for each query.
        let (enc, dec) = unsafe {
            (
                opus_encoder_get_size(CHANNELS),
                opus_decoder_get_size(CHANNELS),
            )
        };
        let mut codec = Self {
            encoder: storage(enc)?,
            decoder: storage(dec)?,
            bps: (kbps * 1000) as i32,
            packet: [0; MAX_PACKET],
            pcm: [0.; SAMPLES],
            cursor: 0,
            failed: false,
        };
        codec.reset();
        if codec.failed {
            return Err("Could not initialize 5 ms low-delay Opus".into());
        }
        Ok(codec)
    }

    /// One queued packet plus CELT analysis overlap (7.5 ms at 48 kHz).
    pub fn latency_frames(&self) -> usize {
        FRAMES + LOOKAHEAD
    }

    /// Cold reset including bitrate, predictor and overlap state.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.pcm.fill(0.);
        // SAFETY: Both allocations hold at least the queried stereo size,
        // have alignment sufficient for scalar Opus and are exclusively owned.
        // The C wrapper initializes both in place and retains no Rust pointers.
        let delay = unsafe {
            audivane_opus_init(
                self.encoder.as_mut_ptr().cast(),
                self.decoder.as_mut_ptr().cast(),
                self.bps,
            )
        };
        self.failed = delay != LOOKAHEAD as c_int;
    }

    fn round_trip(&mut self) -> bool {
        // SAFETY: reset initialized the stereo states. pcm holds exactly one
        // interleaved frame. The packet buffer is disjoint and its bound is
        // passed to the encoder. Decode consumes only the returned prefix.
        let decoded = unsafe {
            let bytes = opus_encode_float(
                self.encoder.as_mut_ptr().cast(),
                self.pcm.as_ptr(),
                FRAMES as c_int,
                self.packet.as_mut_ptr(),
                MAX_PACKET as i32,
            );
            if !(1..=MAX_PACKET as i32).contains(&bytes) {
                return false;
            }
            opus_decode_float(
                self.decoder.as_mut_ptr().cast(),
                self.packet.as_ptr(),
                bytes,
                self.pcm.as_mut_ptr(),
                FRAMES as c_int,
                0,
            )
        };
        decoded == FRAMES as c_int && self.pcm.iter().all(|s| s.is_finite())
    }

    /// Process equal-length planar channels in place. A malformed input or a
    /// failed packet mutes this block and all subsequent blocks until reset.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        self.failed |= left.len() != right.len();
        if !self.failed {
            for (l, r) in left.iter_mut().zip(&mut *right) {
                if !l.is_finite() || !r.is_finite() {
                    self.failed = true;
                    break;
                }
                let i = self.cursor;
                let next_l = l.clamp(-1., 1.) as f32;
                let next_r = r.clamp(-1., 1.) as f32;
                *l = f64::from(self.pcm[i]);
                *r = f64::from(self.pcm[i + 1]);
                self.pcm[i] = next_l;
                self.pcm[i + 1] = next_r;
                self.cursor += 2;
                if self.cursor == SAMPLES {
                    self.cursor = 0;
                    if !self.round_trip() {
                        self.failed = true;
                        break;
                    }
                }
            }
        }
        if self.failed {
            left.fill(0.);
            right.fill(0.);
        }
        !self.failed
    }
}

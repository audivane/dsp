//! Stereo LC3 at 48 kHz, with one independent 10 ms stream per channel.

use std::ffi::{c_int, c_void};

const FRAMES: usize = 480;
const LOOKAHEAD: usize = 120;

unsafe extern "C" {
    fn audivane_lc3_size() -> usize;
    fn audivane_lc3_init(state: *mut c_void, bps: c_int, frames: c_int) -> c_int;
    fn audivane_lc3_round_trip(state: *mut c_void, left: *mut f32, right: *mut f32) -> c_int;
}

pub struct Lc3 {
    state: Box<[u128]>,
    bps: c_int,
    // A slot holds decoded output until the next encoder input replaces it.
    pcm: [[f32; FRAMES]; 2],
    cursor: usize,
    failed: bool,
}

impl Lc3 {
    /// Construct on the control thread. The bitrate is the total stereo rate.
    pub fn new(kbps: u32) -> Result<Self, String> {
        if !matches!(kbps, 32 | 48 | 64 | 96 | 128 | 160 | 192 | 256 | 320) {
            return Err("Unsupported LC3 stereo bitrate".into());
        }
        // SAFETY: The size query has no preconditions.
        let bytes = unsafe { audivane_lc3_size() };
        let mut codec = Self {
            state: vec![0; bytes.div_ceil(size_of::<u128>())].into_boxed_slice(),
            bps: (kbps * 1000) as c_int,
            pcm: [[0.; FRAMES]; 2],
            cursor: 0,
            failed: false,
        };
        codec.reset();
        if codec.failed {
            return Err("Could not initialize 10 ms LC3".into());
        }
        Ok(codec)
    }

    /// One queued packet plus the transform overlap (12.5 ms at 48 kHz).
    pub fn latency_frames(&self) -> usize {
        FRAMES + LOOKAHEAD
    }

    /// Discard any partial packet and reset both channels' codec history.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.pcm.fill([0.; FRAMES]);
        // SAFETY: The aligned allocation holds the entire C stereo state.
        // Setup initializes it in place and retains no pointers into Self.
        let delay =
            unsafe { audivane_lc3_init(self.state.as_mut_ptr().cast(), self.bps, FRAMES as c_int) };
        self.failed = delay != LOOKAHEAD as c_int;
    }

    fn round_trip(&mut self) -> bool {
        let [left, right] = &mut self.pcm;
        // SAFETY: Setup verified the frame length. The initialized state and
        // the two complete planar frames are disjoint and exclusively owned.
        let status = unsafe {
            audivane_lc3_round_trip(
                self.state.as_mut_ptr().cast(),
                left.as_mut_ptr(),
                right.as_mut_ptr(),
            )
        };
        status == 0 && self.pcm.iter().flatten().all(|s| s.is_finite())
    }

    /// A malformed input or failed packet mutes the entire block and latches
    /// the fault until reset.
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
                *l = f64::from(self.pcm[0][i]);
                *r = f64::from(self.pcm[1][i]);
                self.pcm[0][i] = next_l;
                self.pcm[1][i] = next_r;
                self.cursor += 1;
                if self.cursor == FRAMES {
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

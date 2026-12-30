//! In-process 48 kHz stereo SBC with eight subbands and sixteen blocks.

use std::ffi::{c_int, c_void};

const FRAMES: usize = 128;
const FILTER_DELAY: usize = 73;
const PCM_SCALE: f64 = 32768.;

unsafe extern "C" {
    fn audivane_sbc_size() -> usize;
    fn audivane_sbc_init(state: *mut c_void, kbps: c_int, frames: c_int) -> c_int;
    fn audivane_sbc_round_trip(state: *mut c_void, left: *mut i16, right: *mut i16);
}

pub struct Sbc {
    state: Box<[u128]>,
    kbps: c_int,
    pcm: [[i16; FRAMES]; 2],
    cursor: usize,
    failed: bool,
}

impl Sbc {
    /// Construct on the control thread. The target bitrate covers both channels.
    pub fn new(kbps: u32) -> Result<Self, String> {
        if !matches!(kbps, 96 | 128 | 160 | 192 | 256 | 320) {
            return Err("Unsupported SBC stereo bitrate".into());
        }
        // SAFETY: The state size query has no preconditions.
        let bytes = unsafe { audivane_sbc_size() };
        let mut codec = Self {
            state: vec![0; bytes.div_ceil(size_of::<u128>())].into_boxed_slice(),
            kbps: kbps as c_int,
            pcm: [[0; FRAMES]; 2],
            cursor: 0,
            failed: false,
        };
        codec.reset();
        if codec.failed {
            return Err("Could not initialize stereo SBC".into());
        }
        Ok(codec)
    }

    /// One queued frame plus the analysis and synthesis filter delay.
    pub fn latency_frames(&self) -> usize {
        FRAMES + FILTER_DELAY
    }

    /// Discard the partial frame and clear both filter banks.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.pcm.fill([0; FRAMES]);
        // SAFETY: The aligned allocation holds the entire scalar C state.
        // Initialization writes it in place and retains no pointers.
        self.failed = unsafe {
            audivane_sbc_init(self.state.as_mut_ptr().cast(), self.kbps, FRAMES as c_int) != 0
        };
    }

    /// Process equal-length planar channels in place. A malformed block mutes
    /// both channels and latches the fault until reset.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        self.failed |= left.len() != right.len();
        if !self.failed {
            for (l, r) in left.iter_mut().zip(&mut *right) {
                if !l.is_finite() || !r.is_finite() {
                    self.failed = true;
                    break;
                }
                // Each consumed output slot becomes the next input slot.
                // Casts saturate +1.0 to signed PCM's positive endpoint.
                let [a, b] = &mut self.pcm;
                let next_l = (l.clamp(-1., 1.) * PCM_SCALE).round_ties_even() as i16;
                let next_r = (r.clamp(-1., 1.) * PCM_SCALE).round_ties_even() as i16;
                *l = f64::from(a[self.cursor]) / PCM_SCALE;
                *r = f64::from(b[self.cursor]) / PCM_SCALE;
                a[self.cursor] = next_l;
                b[self.cursor] = next_r;
                self.cursor += 1;
                if self.cursor == FRAMES {
                    self.cursor = 0;
                    // SAFETY: Initialization verified the frame length. The
                    // state and complete planar frames are disjoint and owned.
                    unsafe {
                        audivane_sbc_round_trip(
                            self.state.as_mut_ptr().cast(),
                            a.as_mut_ptr(),
                            b.as_mut_ptr(),
                        );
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

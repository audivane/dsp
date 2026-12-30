//! One 48 kHz stereo LDAC stream, with a single transport frame in flight.

use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::sync::Once;

const FRAMES: usize = 128;
static TABLES: Once = Once::new();

unsafe extern "C" {
    fn audivane_ldac_tables();
    fn audivane_ldac_size() -> usize;
    fn audivane_ldac_init(state: *mut c_void, kbps: c_int, frames: c_int) -> c_int;
    fn audivane_ldac_round_trip(state: *mut c_void, left: *mut i16, right: *mut i16) -> c_int;
}

pub struct Ldac {
    // Never resize or borrow the contents as a Rust slice. Vec::as_mut_ptr
    // preserves the C state's internal pointers between calls and moves.
    state: Vec<MaybeUninit<u128>>,
    kbps: c_int,
    // Each output slot becomes the next input as soon as it is read.
    pcm: [[i16; FRAMES]; 2],
    cursor: usize,
    failed: bool,
}

impl Ldac {
    /// Construct on the control thread. The bitrate is the total stereo rate.
    pub fn new(kbps: u32) -> Result<Self, String> {
        if !matches!(kbps, 330 | 660 | 990) {
            return Err("LDAC requires 330, 660 or 990 kbps".into());
        }
        // SAFETY: Only this initializer writes the shared transform and
        // Huffman tables. Every stream waits for it before becoming usable.
        TABLES.call_once(|| unsafe { audivane_ldac_tables() });
        // SAFETY: The size query has no preconditions.
        let bytes = unsafe { audivane_ldac_size() };
        let mut codec = Self {
            state: vec![MaybeUninit::uninit(); bytes.div_ceil(size_of::<u128>())],
            kbps: kbps as c_int,
            pcm: [[0; FRAMES]; 2],
            cursor: 0,
            failed: false,
        };
        codec.reset();
        if codec.failed {
            return Err("Could not initialize stereo LDAC".into());
        }
        Ok(codec)
    }

    /// One queued frame plus one frame of transform overlap.
    pub fn latency_frames(&self) -> usize {
        2 * FRAMES
    }

    /// Clear the partial packet, encoder history and decoder overlap.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.pcm.fill([0; FRAMES]);
        // SAFETY: The allocation is aligned and sized for the full C state.
        // All retained pointers refer to the same stable allocation or tables.
        self.failed = unsafe {
            audivane_ldac_init(self.state.as_mut_ptr().cast(), self.kbps, FRAMES as c_int) != 0
        };
    }

    fn round_trip(&mut self) -> bool {
        let [left, right] = &mut self.pcm;
        // SAFETY: The initialized state and two full, disjoint S16 channels
        // are exclusively borrowed. The bridge verifies the frame size at init.
        unsafe {
            audivane_ldac_round_trip(
                self.state.as_mut_ptr().cast(),
                left.as_mut_ptr(),
                right.as_mut_ptr(),
            ) == 0
        }
    }

    /// Process equal-length planar channels in place. A malformed input or
    /// failed packet mutes the entire block and latches the fault until reset.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        self.failed |= left.len() != right.len();
        if !self.failed {
            for (l, r) in left.iter_mut().zip(&mut *right) {
                if !l.is_finite() || !r.is_finite() {
                    self.failed = true;
                    break;
                }
                let i = self.cursor;
                // Match the S16 path used for the browser's LDAC material.
                let next_l = (l.clamp(-1., 1.) * 32768.).round() as i16;
                let next_r = (r.clamp(-1., 1.) * 32768.).round() as i16;
                *l = f64::from(self.pcm[0][i]) / 32768.;
                *r = f64::from(self.pcm[1][i]) / 32768.;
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

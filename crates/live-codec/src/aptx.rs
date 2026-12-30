//! In-process stereo aptX and aptX HD at 48 kHz.

use std::ffi::{c_int, c_void};

const FRAMES: usize = 4;
const FILTER_DELAY: usize = 90;
const PCM_SCALE: f64 = 8_388_608.;

unsafe extern "C" {
    fn audivane_aptx_size() -> usize;
    fn audivane_aptx_init(state: *mut c_void, hd: c_int);
    fn audivane_aptx_round_trip(state: *mut c_void, pcm: *mut [i32; FRAMES]) -> c_int;
}

// Match the reference encoder's signed 32-bit PCM input and top 24 bits.
// The saturating cast also handles positive full scale.
fn to_pcm(sample: f64) -> i32 {
    (sample.clamp(-1., 1.) * 2_147_483_648.).round_ties_even() as i32 >> 8
}

pub struct Aptx {
    state: Box<[u128]>,
    hd: bool,
    // Consume a decoded sample before replacing it with the next encoder input.
    pcm: [[i32; FRAMES]; 2],
    cursor: usize,
    failed: bool,
}

impl Aptx {
    /// Construct on the control thread for 384 kbps (aptX) or 576 kbps (HD).
    pub fn new(kbps: u32) -> Result<Self, String> {
        let hd = match kbps {
            384 => false,
            576 => true,
            _ => return Err("48 kHz stereo aptX requires 384 or 576 kbps".into()),
        };
        // SAFETY: This returns sizeof the two fixed, pointer-free contexts.
        let bytes = unsafe { audivane_aptx_size() };
        let mut codec = Self {
            state: vec![0; bytes.div_ceil(size_of::<u128>())].into_boxed_slice(),
            hd,
            pcm: [[0; FRAMES]; 2],
            cursor: 0,
            failed: false,
        };
        codec.reset();
        Ok(codec)
    }

    /// Four queued frames plus the analysis and synthesis filter delay.
    pub fn latency_frames(&self) -> usize {
        FRAMES + FILTER_DELAY
    }

    /// Clear queued samples, filter history, predictors and sync counters.
    pub fn reset(&mut self) {
        // SAFETY: The aligned allocation holds both contexts, which consist
        // entirely of 32-bit integers. Initialization retains no pointers.
        unsafe { audivane_aptx_init(self.state.as_mut_ptr().cast(), self.hd.into()) };
        self.pcm.fill([0; FRAMES]);
        self.cursor = 0;
        self.failed = false;
    }

    /// A malformed input or sync fault mutes this entire block and all
    /// subsequent blocks until reset.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) -> bool {
        self.failed |= left.len() != right.len();
        if !self.failed {
            for (l, r) in left.iter_mut().zip(&mut *right) {
                if !l.is_finite() || !r.is_finite() {
                    self.failed = true;
                    break;
                }
                let i = self.cursor;
                let next_l = to_pcm(*l);
                let next_r = to_pcm(*r);
                *l = f64::from(self.pcm[0][i]) / PCM_SCALE;
                *r = f64::from(self.pcm[1][i]) / PCM_SCALE;
                self.pcm[0][i] = next_l;
                self.pcm[1][i] = next_r;
                self.cursor += 1;
                if self.cursor == FRAMES {
                    self.cursor = 0;
                    // SAFETY: The initialized contexts and both complete
                    // four-sample planes are disjoint and exclusively owned.
                    let status = unsafe {
                        audivane_aptx_round_trip(
                            self.state.as_mut_ptr().cast(),
                            self.pcm.as_mut_ptr(),
                        )
                    };
                    if status != 0 {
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

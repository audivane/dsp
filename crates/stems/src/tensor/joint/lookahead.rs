//! R48B delays the carrier and its strict-past read by seven hops.
use super::super::{Frame, LOOKAHEAD, Weights, spectral::STEREO_BINS};
use super::{BANDS, STEMS};
use realfft::num_complex::Complex32;
use std::mem::swap;

struct Pending {
    h: Vec<f32>,
    past: Vec<f32>,
    presence: [f32; STEMS],
    spectrum: Vec<Complex32>,
}

pub(super) struct Lookahead {
    a: Vec<f32>,
    b: Vec<f32>,
    ring: [Pending; LOOKAHEAD],
    cursor: usize,
    read_cursor: usize,
    pub(super) causal: Vec<f32>,
}

impl Lookahead {
    pub(super) fn new(w: &mut Weights, width: usize, read: usize) -> Result<Self, String> {
        Ok(Self {
            a: w.take("a", &[width])?,
            b: w.take("b", &[width])?,
            ring: std::array::from_fn(|_| Pending {
                h: vec![0.; BANDS * width],
                past: vec![0.; read],
                presence: [0.; STEMS],
                spectrum: vec![Complex32::default(); STEREO_BINS],
            }),
            cursor: 0,
            read_cursor: 0,
            causal: vec![0.; super::super::BATCH * BANDS * width],
        })
    }

    pub(super) fn reset(&mut self) {
        self.cursor = 0;
        self.read_cursor = 0;
        for slot in &mut self.ring {
            slot.h.fill(0.);
            slot.past.fill(0.);
            slot.presence.fill(0.);
            slot.spectrum.fill(Complex32::default());
        }
    }

    // Memory advances after projection. Its cursor catches up with the
    // carrier cursor once per batch, including batches longer than the ring.
    pub(super) fn exchange_past(&mut self, past: &mut Vec<f32>) {
        swap(&mut self.ring[self.read_cursor].past, past);
        self.read_cursor = (self.read_cursor + 1) % LOOKAHEAD;
    }

    pub(super) fn exchange(&mut self, h: &mut [f32], frame: &mut Frame) {
        let oldest = &mut self.ring[self.cursor];
        oldest.h.swap_with_slice(h);
        swap(&mut oldest.presence, &mut frame.presence);
        swap(&mut oldest.spectrum, &mut frame.spectrum);
        self.cursor = (self.cursor + 1) % LOOKAHEAD;

        // The ring now holds exactly the next seven unmodified hops.
        let [h1, h2, h3, h4, h5, h6, h7] =
            std::array::from_fn(|i| &self.ring[(self.cursor + i) % LOOKAHEAD].h);
        let width = self.a.len();
        let [h1, h2, h3, h4, h5, h6, h7] = [h1, h2, h3, h4, h5, h6, h7].map(|row| &row[..h.len()]);
        for (band, row) in h.chunks_exact_mut(width).enumerate() {
            for (j, x) in row.iter_mut().enumerate() {
                let i = band * width + j;
                let near = (h1[i] + h2[i] + h3[i]) / 3.;
                let far = (h4[i] + h5[i] + h6[i] + h7[i]) / 4.;
                *x = *x + self.a[j] * near + self.b[j] * far;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn future_windows_and_delayed_reads_stay_aligned_through_wrap_and_reset() {
        // Separate channels isolate the nearest three and furthest four hops.
        let payload: Vec<_> = [3., 0., 0., 4.]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let directory = json!({"version":2,"architecture":"R48B",
            "tensors":[{"name":"a","shape":[2]},{"name":"b","shape":[2]}],
            "sha256":format!("{:x}",Sha256::digest(&payload))});
        let (_, mut weights) = Weights::parse(directory.to_string().as_bytes(), &payload).unwrap();
        let mut delay = Lookahead::new(&mut weights, 2, 1).unwrap();
        let mut frame = Frame {
            spectrum: vec![Complex32::default(); STEREO_BINS],
            main: [0.; 32 * 19],
            onset: [0.; 32],
            low: [0.; 12 * 8],
            logits: Vec::new(),
            presence: [0.; STEMS],
        };
        for _ in 0..2 {
            for now in 1i32..=18 {
                let mut h = [now as f32; BANDS * 2];
                let mut past = vec![2. * now as f32];
                frame.presence.fill(3. * now as f32);
                frame.spectrum[0].re = 4. * now as f32;
                delay.exchange(&mut h, &mut frame);
                delay.exchange_past(&mut past);
                let value = |offset: i32| (now - 7 + offset).max(0) as f32;
                let delayed = value(0);
                assert_eq!(past, [2. * delayed]);
                assert_eq!(frame.presence, [3. * delayed; STEMS]);
                assert_eq!(frame.spectrum[0].re, 4. * delayed);
                let near = (1..=3).map(value).sum::<f32>();
                let far = (4..=7).map(value).sum::<f32>();
                for &row in h.as_chunks::<2>().0 {
                    assert_eq!(row, [delayed + near, delayed + far]);
                }
            }
            delay.reset();
        }
    }
}

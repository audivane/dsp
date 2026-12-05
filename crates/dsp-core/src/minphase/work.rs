//! The real-FFT work buffer shared by every path of the design.

use realfft::RealFftPlanner;
use rustfft::num_complex::Complex64;

pub(super) struct Work {
    pub(super) fft_len: usize,
    fwd: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
    inv: std::sync::Arc<dyn realfft::ComplexToReal<f64>>,
    pub(super) time: Vec<f64>,
    pub(super) spec: Vec<Complex64>,
    scratch: Vec<Complex64>,
}

impl Work {
    pub(super) fn new(fft_len: usize) -> Self {
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(fft_len);
        let inv = planner.plan_fft_inverse(fft_len);
        let scratch_len = fwd.get_scratch_len().max(inv.get_scratch_len());
        Self {
            fft_len,
            fwd,
            inv,
            time: vec![0.0; fft_len],
            spec: vec![Complex64::new(0.0, 0.0); fft_len / 2 + 1],
            scratch: vec![Complex64::new(0.0, 0.0); scratch_len],
        }
    }

    /// `spec <- FFT(time)` (`time` is clobbered).
    pub(super) fn forward(&mut self) {
        self.fwd
            .process_with_scratch(&mut self.time, &mut self.spec, &mut self.scratch)
            .expect("minimum-phase forward FFT");
    }

    /// `time <- IFFT(spec) / L` (`spec` is clobbered).
    pub(super) fn inverse(&mut self) {
        let last = self.spec.len() - 1;
        self.spec[0].im = 0.0;
        self.spec[last].im = 0.0;
        self.inv
            .process_with_scratch(&mut self.spec, &mut self.time, &mut self.scratch)
            .expect("minimum-phase inverse FFT");
        let inv_n = 1.0 / self.fft_len as f64;
        for v in &mut self.time {
            *v *= inv_n;
        }
    }

    /// From a real cepstrum-domain sequence in `time` that is already causal,
    /// compute `time <- IFFT(exp(FFT(time)))`.
    pub(super) fn exponentiate(&mut self) {
        self.forward();
        for c in &mut self.spec {
            *c = Complex64::from_polar(c.re.exp(), c.im);
        }
        self.inverse();
    }
}

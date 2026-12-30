//! Shared 4x intersample peak estimate for speaker matching and final delivery.
pub(crate) const TAPS: usize = 24;
pub(crate) struct Meter {
    pub(crate) peak: f64,
    pub(crate) interpolated: f64,
    history: [[f64; 2 * TAPS]; 2],
    cursor: usize,
    channel: usize,
    pub(crate) phases: [[f64; TAPS]; 3],
}

impl Meter {
    pub(crate) fn new() -> Self {
        // Three fractional phases plus the original samples give a 4x
        // estimate. Normalize each Hann-windowed sinc for unity DC gain.
        let phases = std::array::from_fn(|p| {
            let mut taps: [f64; TAPS] = std::array::from_fn(|i| {
                let x = i as f64 - (TAPS / 2 - 1) as f64 - (p + 1) as f64 / 4.0;
                let angle = std::f64::consts::PI * x;
                angle.sin() / angle * (1.0 + (angle / (TAPS / 2) as f64).cos()) * 0.5
            });
            let sum = taps.iter().sum::<f64>();
            for tap in &mut taps {
                *tap /= sum;
            }
            taps
        });
        Self {
            peak: 0.0,
            interpolated: 0.0,
            history: [[0.0; 2 * TAPS]; 2],
            cursor: 0,
            channel: 0,
            phases,
        }
    }

    pub(crate) fn push(&mut self, x: f64) {
        self.peak = self.peak.max(x.abs());
        let history = &mut self.history[self.channel];
        // Mirror each write to keep the oldest-to-newest dot product contiguous.
        let i = self.cursor;
        history[i] = x;
        history[i + TAPS] = x;
        self.channel ^= 1;
        if self.channel == 0 {
            self.cursor = (i + 1) % TAPS;
        }
        let history = &history[i + 1..][..TAPS];
        for phase in &self.phases {
            let y = history.iter().zip(phase).map(|(x, h)| x * h).sum::<f64>();
            self.interpolated = self.interpolated.max(y.abs());
        }
    }

    pub(crate) fn finish(mut self) -> f64 {
        // Flush both zero-padded channels through the interpolation tail.
        for _ in 0..2 * (TAPS - 1) {
            self.push(0.0);
        }
        self.peak.max(self.interpolated)
    }
}

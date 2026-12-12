/// Margin below the amp's clip point that protection keeps, dB (rail sag
/// under load, overs the probe's steady sine does not show).
pub const AMP_PROTECTION_MARGIN_DB: f64 = 1.0;
/// Compression of the amp's fundamental that counts as its rails, dB.
pub const AMP_CLIP_COMPRESSION_DB: f64 = 0.5;
/// The protection limiter's look-ahead, s (its latency).
pub const AMP_LIMITER_LOOKAHEAD_S: f64 = 0.002;
/// The protection limiter's release time constant, s.
pub const AMP_LIMITER_RELEASE_S: f64 = 0.050;

/// Amp protection at the volume point (`HarmonicsConfig::amp_protection`):
/// a look-ahead peak limiter after the knob at the clip level.
#[derive(Clone, Debug, PartialEq)]
pub struct AmpProtect(pub PeakLimiter);

impl AmpProtect {
    /// The knob level from which protection acts, dB.
    pub fn from_db(&self) -> f64 {
        self.0.from_db
    }

    pub fn latency_frames(&self) -> usize {
        self.0.lookahead
    }

    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.0.process(chans);
    }

    pub(crate) fn reset(&mut self) {
        self.0.reset();
    }

    /// The same protection for `channels` channels (a stage split into
    /// lanes: each lane limits its own).
    pub(crate) fn for_channels(&self, channels: usize) -> Self {
        let l = &self.0;
        Self(PeakLimiter::new(
            l.ceiling,
            l.from_db,
            l.lookahead,
            l.release,
            channels,
        ))
    }
}

/// A linked look-ahead peak limiter: every channel's output stays at or
/// below `ceiling`. The gain is the minimum of what the next `lookahead`
/// frames need, averaged over `lookahead` frames (each value in the average
/// covers the frame it applies to, so the average does too, and it reaches
/// a new minimum over the look-ahead: no step), then released slowly. All
/// memory is allocated at construction.
#[derive(Clone, Debug, PartialEq)]
pub struct PeakLimiter {
    ceiling: f64,
    from_db: f64,
    lookahead: usize,
    release: f64,
    delay: Vec<Vec<f64>>,
    pos: usize,
    /// Monotonic deque of `(frame, needed gain)`, a ring.
    queue: Vec<(u64, f64)>,
    head: usize,
    len: usize,
    /// The last `lookahead` minima and their sum.
    boxed: Vec<f64>,
    box_sum: f64,
    box_pos: usize,
    frame: u64,
    gain: f64,
    /// Smallest gain since the last [`Self::take_reduction_db`].
    least: f64,
}

impl PeakLimiter {
    pub fn new(
        ceiling: f64,
        from_db: f64,
        lookahead: usize,
        release: f64,
        channels: usize,
    ) -> Self {
        let lookahead = lookahead.max(1);
        Self {
            ceiling,
            from_db,
            lookahead,
            release,
            delay: vec![vec![0.0; lookahead]; channels],
            pos: 0,
            queue: vec![(0, 1.0); lookahead + 2],
            head: 0,
            len: 0,
            boxed: vec![1.0; lookahead],
            box_sum: lookahead as f64,
            box_pos: 0,
            frame: 0,
            gain: 1.0,
            least: 1.0,
        }
    }

    /// For a stage at `rate`: look-ahead and release from the constants.
    pub fn at_rate(ceiling: f64, from_db: f64, rate: f64, channels: usize) -> Self {
        let lookahead = (rate * AMP_LIMITER_LOOKAHEAD_S).ceil() as usize;
        let release = 1.0 - (-1.0 / (rate * AMP_LIMITER_RELEASE_S)).exp();
        Self::new(ceiling, from_db, lookahead, release, channels)
    }

    pub fn reset(&mut self) {
        for d in &mut self.delay {
            d.fill(0.0);
        }
        self.pos = 0;
        self.head = 0;
        self.len = 0;
        self.boxed.fill(1.0);
        self.box_sum = self.lookahead as f64;
        self.box_pos = 0;
        self.frame = 0;
        self.gain = 1.0;
    }

    /// The largest gain reduction since the last call, dB.
    pub fn take_reduction_db(&mut self) -> f64 {
        let r = -20.0 * self.least.max(1e-12).log10();
        self.least = self.gain;
        r
    }

    fn push_need(&mut self, need: f64) {
        let cap = self.queue.len();
        while self.len > 0 {
            let back = (self.head + self.len - 1) % cap;
            if self.queue[back].1 >= need {
                self.len -= 1;
            } else {
                break;
            }
        }
        let at = (self.head + self.len) % cap;
        self.queue[at] = (self.frame, need);
        self.len += 1;
        // Keep the window `frame - lookahead ..= frame`.
        let oldest = self.frame.saturating_sub(self.lookahead as u64);
        while self.len > 0 && self.queue[self.head].0 < oldest {
            self.head = (self.head + 1) % cap;
            self.len -= 1;
        }
    }

    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]]) {
        let frames = chans.iter().map(|c| c.len()).min().unwrap_or(0);
        for i in 0..frames {
            let mut peak = 0.0f64;
            for c in chans.iter() {
                let v = c[i];
                if v.is_finite() {
                    peak = peak.max(v.abs());
                }
            }
            let need = if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            };
            self.push_need(need);
            let min = self.queue[self.head].1;
            self.box_sum += min - self.boxed[self.box_pos];
            self.boxed[self.box_pos] = min;
            self.box_pos = (self.box_pos + 1) % self.lookahead;
            // Every minimum in the box covers the frame leaving the delay
            // now (each window spans it), so their average does: the
            // output stays at the ceiling, and a new minimum is reached
            // over the look-ahead (a ramp, never a step).
            let target = (self.box_sum / self.lookahead as f64).clamp(0.0, 1.0);
            self.gain = if target < self.gain {
                target
            } else {
                self.gain + (target - self.gain) * self.release
            };
            self.least = self.least.min(self.gain);
            for (c, d) in chans.iter_mut().zip(&mut self.delay) {
                let x = c[i];
                c[i] = d[self.pos] * self.gain;
                d[self.pos] = if x.is_finite() { x } else { 0.0 };
            }
            self.pos = (self.pos + 1) % self.lookahead;
            self.frame += 1;
        }
    }
}

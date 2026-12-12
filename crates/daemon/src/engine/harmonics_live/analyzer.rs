use super::reference::{Probe, QuietReference, response_frames};
use super::span::{Projection, SpanFit, SpanRead, peak_ratio, span_read};
use super::spectral::{LowBand, Spectral};
use super::{
    AVERAGE_S, BASE_INTERVAL, DB_FLOOR, DC_MARKS, FAST_SHARE, IDLE_AFTER, MAX_INTERVAL, Rx,
    SAMPLE_RING, SILENT_DBFS, SLOW_SHARE, TapFrame, empty_frame, fft_size,
};
use audivane_dsp_core::harmonics::LiveLayer;
use audivane_dsp_core::harmonics::live::{
    AGREE_DB, LiveCurve, LiveScratch, LiveSplit, wiring_live_curve,
};
use audivane_protocol::ChainConfig;
use audivane_protocol::ipc::{
    HarmonicsLive, HarmonicsLiveLayer, HarmonicsLivePart, HarmonicsLiveSplit, HarmonicsLiveState,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The analysis thread's state while watched.
pub(super) struct Analyzer {
    started: Instant,
    pub(super) rate: u32,
    epoch: u32,
    side: u8,
    channels: u8,
    /// Newest FFT window and the preceding history for quiet convolution.
    hist: Vec<TapFrame>,
    pos: usize,
    pub(super) filled: usize,
    /// Stream position just past the newest frame in `hist`.
    hist_end: u64,
    /// The stage's blocker state at block ends within the window
    /// (position just past the block, channels 0 and 1), oldest first.
    dcs: VecDeque<(u64, [f64; 2])>,
    pub(super) last_header: Option<Instant>,
    active: bool,
    linear_gain: f64,
    /// The stage's drive offset at the newest block (the follow on).
    drive_offset_db: Option<f64>,
    config: Option<Arc<ChainConfig>>,
    pub(super) reference: Option<ReferenceState>,
    pub(super) reference_volume_db: Option<f64>,
    /// The Source cut the reference is (to be) built at, dB.
    reference_cut_db: f64,
    stable_offset_db: Option<f64>,
    /// The load calibration of the stable run, linear.
    stable_load_gain: Option<f64>,
    /// A level ramp moved at the end of the last block.
    was_ramping: bool,
    stable_frames: usize,
    /// The load calibration at the newest block, linear: the quiet
    /// prediction's scale.
    load_gain: f64,
    /// The tapped drive against the readout sweeps', dB
    /// ([`HarmonicsLive::drive_vs_sweep_db`]).
    drive_vs_sweep_db: f64,
    layers: Vec<LiveLayer>,
    interval: Duration,
    pub(super) due: Instant,
    seq: u64,
    spec: Option<Spectral>,
    /// The mono sum's input and output, decimated, for the spectra's low
    /// band.
    low: LowBand,
    /// The last frame's log bins per resolution (linear): the window's for
    /// the music and the added content, then the long span's.
    #[cfg(test)]
    probe: Option<[Vec<f64>; 4]>,
    #[cfg(test)]
    test_fixed_gain: bool,
    curve: Option<CurveCache>,
    /// The recent windows' sums behind the parts ([`AVERAGE_S`]).
    recent: VecDeque<WindowSums>,
    /// Every frame's sums over the newest [`AVERAGE_S`], for the headline.
    span: SpanFit,
    /// Working buffers of the split, kept across frames.
    scratch: LiveScratch,
    parts: Vec<Vec<f64>>,
    right: Vec<Vec<f64>>,
    even: Vec<f64>,
}

struct CurveCache {
    /// The drive offset it is built at.
    offset: Option<f64>,
    curve: Result<LiveCurve, String>,
}

pub(super) enum ReferenceState {
    Measuring(Box<Probe>),
    Ready(Box<QuietReference>),
    /// None could be built (since then): retried after
    /// [`REFERENCE_RETRY`].
    Unavailable(Instant),
}

/// How long a quiet reference that could not be built waits before the
/// next try (the stage may have settled, or a new build may fit).
pub(super) const REFERENCE_RETRY: Duration = Duration::from_secs(2);

/// Drive offsets closer than this share a live curve, dB.
const CURVE_OFFSET_DB: f64 = 0.01;

impl Analyzer {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            started: now,
            rate: 0,
            epoch: 0,
            side: 0,
            channels: 0,
            hist: Vec::new(),
            pos: 0,
            filled: 0,
            hist_end: 0,
            dcs: VecDeque::with_capacity(DC_MARKS),
            last_header: None,
            active: false,
            linear_gain: 1.0,
            drive_offset_db: None,
            config: None,
            reference: None,
            reference_volume_db: None,
            reference_cut_db: 0.0,
            stable_offset_db: None,
            stable_load_gain: None,
            was_ramping: false,
            stable_frames: 0,
            load_gain: 1.0,
            drive_vs_sweep_db: 0.0,
            layers: Vec::new(),
            interval: BASE_INTERVAL,
            due: now,
            seq: 0,
            spec: None,
            low: LowBand::new(0),
            #[cfg(test)]
            probe: None,
            #[cfg(test)]
            test_fixed_gain: false,
            curve: None,
            recent: VecDeque::new(),
            span: SpanFit::new(0),
            scratch: LiveScratch::default(),
            parts: Vec::new(),
            right: Vec::new(),
            even: Vec::new(),
        }
    }

    pub(super) fn drain(&mut self, rx: &mut Rx, now: Instant) {
        while let Ok(h) = rx.headers.pop() {
            self.last_header = Some(now);
            let frames = u64::from(h.frames);
            // In step with the sample stream? Frames queued under headers
            // that were discarded come first: skip them. A header whose
            // frames are (partly) gone: skip what is left of them.
            let mut lost = false;
            if h.start > rx.consumed {
                rx.skip(h.start - rx.consumed);
                lost = true;
            }
            if h.start < rx.consumed {
                let done = rx.consumed - h.start;
                rx.skip(frames.saturating_sub(done));
                self.restart();
                continue;
            }
            let config_changed = h.frames > 0
                && match (&self.config, &h.config) {
                    (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                    (a, b) => a.is_some() != b.is_some(),
                };
            if h.rate != self.rate || config_changed {
                self.reference = None;
                self.curve = None;
            }
            if config_changed {
                self.config = h.config;
            }
            let changed = config_changed
                || h.rate != self.rate
                || h.epoch != self.epoch
                || h.active != self.active
                || (h.frames > 0 && (h.side != self.side || h.channels != self.channels));
            if changed || lost {
                if h.rate != self.rate {
                    self.rate = h.rate;
                    let n = fft_size(h.rate);
                    self.hist = vec![[0.0; 4]; n + response_frames(h.rate) - 1];
                    self.low = LowBand::new(h.rate);
                    self.span = SpanFit::new(h.rate);
                    self.spec = None;
                }
                self.epoch = h.epoch;
                if h.frames > 0 {
                    self.side = h.side;
                    self.channels = h.channels;
                }
                self.restart();
            }
            self.active = h.active;
            if h.frames > 0 {
                // The knob sits inside the stage: the curve and the
                // reference are the stage's at the volume now.
                let volume = (h.master_volume_db.is_finite()
                    && self.config.as_ref().is_some_and(|c| c.harmonics.is_some()))
                .then_some(h.master_volume_db);
                let volume_changed = self.reference_volume_db != volume;
                let had_residual = self.stable_frames >= fft_size(self.rate)
                    && matches!(self.reference, Some(ReferenceState::Ready(_)));
                // The learned Source cut sits before the devices: the
                // reference is built at it.
                let cut_changed = (self.reference_cut_db - h.source_cut_db).abs() > 0.001;
                if volume_changed || cut_changed {
                    self.reference_volume_db = volume;
                    self.reference_cut_db = h.source_cut_db;
                    self.reference = None;
                }
                let offset_changed = match (self.stable_offset_db, h.drive_offset_db) {
                    (Some(a), Some(b)) => (a - b).abs() > 0.001,
                    (a, b) => a.is_some() != b.is_some(),
                };
                // The load calibration scales the prediction: a new value
                // needs a window wholly after it.
                let load_changed = self
                    .stable_load_gain
                    .is_none_or(|g| (h.load_gain - g).abs() > 1e-9 * g.abs().max(1e-9));
                // A ramp moving at this block's start or end.
                let ramping = h.ramping || self.was_ramping;
                self.was_ramping = h.ramping;
                if offset_changed || volume_changed || cut_changed || load_changed || ramping {
                    self.stable_offset_db = h.drive_offset_db;
                    self.stable_load_gain = Some(h.load_gain);
                    self.stable_frames = 0;
                    if had_residual {
                        self.due = now;
                    }
                } else {
                    self.stable_frames = self.stable_frames.saturating_add(frames as usize);
                }
                self.linear_gain = h.linear_gain;
                self.drive_offset_db = h.drive_offset_db;
                self.load_gain = h.load_gain;
                // The readout sweeps drive the path at the master knob
                // when it sits inside the path, at 0 dB when it plays after
                // Harmonics: an A/B side's offset in the stage and the
                // Source cut are not in them.
                let knob_inside = self
                    .config
                    .as_ref()
                    .and_then(|c| c.harmonics.as_ref())
                    .is_none_or(|c| c.volume_inside());
                let sweep_db = if knob_inside { h.knob_db } else { 0.0 };
                let side_offset = if h.master_volume_db.is_finite() && sweep_db.is_finite() {
                    h.master_volume_db - sweep_db
                } else {
                    0.0
                };
                self.drive_vs_sweep_db = side_offset - h.source_cut_db;
                self.layers.clear();
                self.layers
                    .extend_from_slice(&h.layers[..usize::from(h.n_layers)]);
            }
            // The rail's sag now (the deepest), a regressor of the span's fit
            // (a sagging rail compresses the curve on loud passages).
            let sag = self
                .layers
                .iter()
                .fold(0.0_f64, |m, l| m.max(l.sag_db))
                .max(0.0);
            let sag_gain = 10f64.powf(-sag / 20.0);
            let want = frames as usize;
            let Ok(chunk) = rx.samples.read_chunk(want.min(rx.samples.slots())) else {
                continue;
            };
            let (a, b) = chunk.as_slices();
            let got = a.len() + b.len();
            let capacity = self.hist.len();
            let n = fft_size(self.rate);
            if capacity > 0 {
                for &p in a.iter().chain(b) {
                    self.hist[self.pos] = p;
                    self.pos = (self.pos + 1) % capacity;
                    let (x, y) = (f64::from(p[0]), f64::from(p[1]));
                    self.low.push(x, y);
                    self.span.push(x, y, sag_gain);
                }
                self.filled = (self.filled + got).min(n);
            }
            chunk.commit_all();
            rx.consumed += got as u64;
            self.hist_end = rx.consumed;
            if got < want {
                // Not queued yet (cannot happen: frames go before their
                // header); the window would join across the hole.
                self.restart();
            } else if let Some(d) = h.dc
                && got > 0
            {
                let start = self.hist_end.saturating_sub(n as u64);
                while self
                    .dcs
                    .front()
                    .is_some_and(|&(p, _)| p < start || self.dcs.len() >= DC_MARKS)
                {
                    self.dcs.pop_front();
                }
                self.dcs.push_back((self.hist_end, d));
            }
        }
        self.resync_stale(rx);
    }

    /// Frames queued with no header after them, more than one block's
    /// worth: their headers were lost (or never came), and the producer
    /// would drop every call into the full ring. Discard them; the next
    /// header resyncs by count.
    fn resync_stale(&mut self, rx: &mut Rx) {
        if rx.headers.slots() == 0 && rx.samples.slots() > SAMPLE_RING / 2 {
            rx.skip(u64::MAX);
            self.restart();
        }
    }

    /// Start the window afresh.
    fn restart(&mut self) {
        self.pos = 0;
        self.filled = 0;
        self.stable_frames = 0;
        self.dcs.clear();
        self.low.reset();
        self.recent.clear();
        self.span.reset();
    }

    /// The blocker's state at the first block end in the window: its
    /// offset in the window and the state on channels 0 and 1.
    pub(super) fn dc_seed(&self) -> Option<(usize, [f64; 2])> {
        let n = fft_size(self.rate) as u64;
        let start = self.hist_end.checked_sub(n)?;
        self.dcs
            .iter()
            .find(|&&(p, _)| p >= start)
            .map(|&(p, d)| ((p - start) as usize, d))
    }

    pub(super) fn advance_reference(&mut self) {
        let n = fft_size(self.rate);
        if !self.active || self.stable_frames < n {
            return;
        }
        if let Some(ReferenceState::Unavailable(since)) = self.reference
            && since.elapsed() >= REFERENCE_RETRY
        {
            self.reference = None;
        }
        if self.reference.is_none() {
            self.reference = Some(
                self.config
                    .as_ref()
                    .and_then(|c| c.harmonics.as_ref())
                    .and_then(|config| {
                        Probe::new(
                            config,
                            self.rate,
                            self.reference_volume_db,
                            self.reference_cut_db,
                        )
                    })
                    .map_or(ReferenceState::Unavailable(Instant::now()), |p| {
                        ReferenceState::Measuring(Box::new(p))
                    }),
            );
        }
        if let Some(ReferenceState::Measuring(p)) = &mut self.reference
            && let Some(result) = p.advance(n)
        {
            self.reference = Some(
                result.map_or(ReferenceState::Unavailable(Instant::now()), |response| {
                    ReferenceState::Ready(Box::new(response))
                }),
            );
        }
    }

    pub(super) fn step(&mut self, now: Instant) -> Option<HarmonicsLive> {
        let quiet = match self.last_header {
            Some(t) => now.duration_since(t) > IDLE_AFTER,
            None => now.duration_since(self.started) > IDLE_AFTER,
        };
        if quiet {
            return Some(empty_frame(HarmonicsLiveState::Idle, self.seq, self.rate));
        }
        self.last_header?;
        if !self.active {
            return Some(empty_frame(HarmonicsLiveState::Off, self.seq, self.rate));
        }
        if self.filled < fft_size(self.rate) || self.hist.is_empty() {
            return Some(empty_frame(
                HarmonicsLiveState::Waiting,
                self.seq,
                self.rate,
            ));
        }
        if now < self.due {
            return None;
        }
        let t0 = Instant::now();
        self.refresh_curve();
        let mut frame = self.analyse();
        let cost = t0.elapsed();
        frame.analysis_ms = cost.as_secs_f64() * 1e3;
        // The load guard: relative to the interval, never absolute.
        let share = cost.as_secs_f64() / self.interval.as_secs_f64();
        if share > SLOW_SHARE {
            self.interval = (self.interval * 2).min(MAX_INTERVAL);
        } else if share < FAST_SHARE && self.interval > BASE_INTERVAL {
            self.interval = (self.interval / 2).max(BASE_INTERVAL);
        }
        frame.interval_ms = self.interval.as_secs_f64() * 1e3;
        self.due = now + self.interval;
        self.seq += 1;
        frame.seq = self.seq;
        Some(frame)
    }

    fn refresh_curve(&mut self) {
        let config = self.config.as_ref().and_then(|c| c.harmonics.as_ref());
        // The curve the stage runs at the volume now (the knob sits
        // inside it).
        let offset = self.reference_volume_db;
        let fresh = self
            .curve
            .as_ref()
            .is_some_and(|c| match (c.offset, offset) {
                (Some(a), Some(b)) => (a - b).abs() < CURVE_OFFSET_DB,
                (a, b) => a.is_none() && b.is_none(),
            });
        if fresh {
            return;
        }
        let curve = match config {
            Some(c) => match offset {
                Some(v) => wiring_live_curve(
                    &audivane_dsp_core::harmonics::at_wiring_volume(c, v),
                    f64::from(self.rate),
                ),
                None => wiring_live_curve(c, f64::from(self.rate)),
            },
            None => Err("no harmonics stage".into()),
        };
        self.curve = Some(CurveCache { offset, curve });
    }

    /// The newest window, oldest first: the mono sum's input and output,
    /// and the input of channels 0 and 1.
    pub(super) fn window(&self) -> [Vec<f64>; 4] {
        let n = fft_size(self.rate);
        let mut out: [Vec<f64>; 4] = std::array::from_fn(|_| Vec::with_capacity(n));
        let start = self.pos + self.hist.len() - n;
        for i in start..start + n {
            let f = self.hist[i % self.hist.len()];
            for (o, v) in out.iter_mut().zip(f) {
                o.push(f64::from(v));
            }
        }
        out
    }

    /// Tests only: the added content is `y − g x` with the stage's linear
    /// gain as `g`, no fit (the truth for a stage at full drive without
    /// sag; the headline's [`SpanFit`] also turns it down by the sag, as
    /// the stage does).
    fn fixed_gain(&self) -> bool {
        #[cfg(test)]
        return self.test_fixed_gain;
        #[cfg(not(test))]
        false
    }

    fn analyse(&mut self) -> HarmonicsLive {
        let rate = self.rate;
        let n = fft_size(rate);
        let [x, y, x0, x1] = self.window();
        let low = self.low.window();
        let fixed = self.fixed_gain();
        let spec = self.spec.get_or_insert_with(|| Spectral::new(n, rate));
        let mut frame = empty_frame(HarmonicsLiveState::Playing, self.seq, rate);
        frame.window_ms = n as f64 / f64::from(rate.max(1)) * 1e3;
        frame.linear_gain_db = db(self.linear_gain.abs());
        frame.layers = self
            .layers
            .iter()
            .map(|l| HarmonicsLiveLayer {
                layer: l.layer as u32,
                sag_db: round(l.sag_db, 1e3),
                bias: round(l.bias, 1e4),
            })
            .collect();

        let sum_x2: f64 = x.iter().map(|v| v * v).sum();
        let rms = (sum_x2 / n as f64).sqrt();
        let peak = x.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
        frame.music_rms_dbfs = round(db(rms), 100.0);
        frame.music_level_dbfs = round((db(rms) + 3.0103).max(DB_FLOOR), 100.0);
        frame.music_peak_dbfs = round(db(peak), 100.0);
        if db(rms) < SILENT_DBFS {
            frame.state = HarmonicsLiveState::Silent;
            return frame;
        }

        let w = spec.window();
        let w = &w[..];
        let mut level = None;
        if let Some(ReferenceState::Ready(reference)) = &mut self.reference
            && match (reference.drive_offset_db, self.drive_offset_db) {
                (Some(a), Some(b)) => (a - b).abs() < 0.002,
                (a, b) => a.is_some() == b.is_some(),
            }
        {
            let needed = reference.needed(n);
            if self.stable_frames >= needed {
                let capacity = self.hist.len();
                let start = self.pos + capacity - needed;
                let samples = (start..start + needed).map(|i| self.hist[i % capacity]);
                if let Some(r) = reference.measure_residual(samples, w, self.load_gain) {
                    frame.nonlinear_db = Some(round(r.level_db, 100.0));
                    let power = spec.power(r.residual);
                    frame.nonlinear_spectrum = Some(spec.bins(&power, None));
                    level = Some(r.gains);
                }
            }
        }
        let sxx: f64 = w.iter().zip(&x).map(|(w, x)| w * x * x).sum();
        let proj = Projection::new(w, &x);
        let g = match proj.of(&y) {
            Some(g) if !fixed => g,
            _ => self.linear_gain,
        };
        // Subtract the gain-matched input, then remove the residual's DC.
        // A scalar fit leaves any frequency-dependent gain or phase shift.
        let mut added: Vec<f64> = x.iter().zip(&y).map(|(a, b)| b - g * a).collect();
        let sw: f64 = w.iter().sum();
        let dc = added.iter().zip(w).map(|(a, w)| a * w).sum::<f64>() / sw;
        for a in &mut added {
            *a -= dc;
        }
        let music_out = g * g * sxx;
        let saa: f64 = added.iter().zip(w).map(|(a, w)| w * a * a).sum();
        let mut sums = WindowSums {
            start: self.span.pushed().saturating_sub(n as u64),
            end: self.span.pushed(),
            added: saa,
            music_out,
            sxx,
            peak: peak_ratio(&x, &added, g),
            level,
            split: SplitSums::None,
        };

        let music = spec.power(&x);
        frame.centroid_hz = round(spec.centroid(&music), 10.0);
        let a_pow = spec.power(&added);
        let long = low.and_then(|(xl, yl)| spec.long_powers(&xl, &yl, g, fixed));
        let (music_long, added_long) = match &long {
            Some((m, a)) => (Some(&m[..]), Some(&a[..])),
            None => (None, None),
        };
        frame.music = spec.bins(&music, music_long);
        frame.added = spec.bins(&a_pow, added_long);
        #[cfg(test)]
        {
            self.probe = Some(spec.probe(&music, &a_pow, music_long, added_long));
        }

        match self.curve.as_ref().map(|c| &c.curve) {
            Some(Ok(_)) if self.channels > 2 => {
                frame.split_note = Some(
                    "the split is evaluated per channel and is shown for up to two channels".into(),
                );
            }
            Some(Ok(curve)) if gains_match(curve.linear_gain(), self.linear_gain) => {
                // The stage's curve acts on each channel: the parts of the
                // mono sum are the mean of each channel's.
                let seed = self.dc_seed();
                let parts = &mut self.parts;
                let orders = curve.split() == LiveSplit::Orders;
                let mut fit =
                    curve.eval_with(&x0, parts, &mut self.scratch, seed.map(|(i, d)| (i, d[0])));
                let even = &mut self.even;
                even.clear();
                even.extend_from_slice(self.scratch.even_total());
                if self.channels == 2 {
                    let right = &mut self.right;
                    let f = curve.eval_with(
                        &x1,
                        right,
                        &mut self.scratch,
                        seed.map(|(i, d)| (i, d[1])),
                    );
                    fit.exact &= f.exact;
                    fit.agrees &= f.agrees;
                    for (p, r) in parts.iter_mut().zip(right.iter()) {
                        for (a, b) in p.iter_mut().zip(r) {
                            *a = 0.5 * (*a + b);
                        }
                    }
                    for (a, b) in even.iter_mut().zip(self.scratch.even_total()) {
                        *a = 0.5 * (*a + b);
                    }
                }
                // Each part's DC (the stage's blockers) and what correlates
                // with the music (the level change, fitted as for the
                // total) out; its power and peak.
                let finish = |p: &mut [f64]| -> Part {
                    let c = proj.of(p).unwrap_or(0.0);
                    for (v, xi) in p.iter_mut().zip(&x) {
                        *v -= c * xi;
                    }
                    let mean: f64 = p.iter().zip(w).map(|(v, w)| v * w).sum::<f64>() / sw;
                    for v in p.iter_mut() {
                        *v -= mean;
                    }
                    Part {
                        power: p.iter().zip(w).map(|(v, w)| w * v * v).sum(),
                        peak: peak_ratio(&x, p, g),
                    }
                };
                let levels: Vec<Part> = parts.iter_mut().map(|p| finish(p)).collect();
                sums.split = if orders {
                    let even = finish(even);
                    let ks = curve.orders().to_vec();
                    // The odd orders' sum, for the even/odd fallback.
                    let odd = &mut self.right;
                    odd.truncate(1);
                    odd.resize_with(1, Vec::new);
                    odd[0].clear();
                    odd[0].resize(n, 0.0);
                    for (p, &k) in parts.iter().zip(&ks) {
                        if k % 2 == 1 {
                            for (a, b) in odd[0].iter_mut().zip(p) {
                                *a += b;
                            }
                        }
                    }
                    let odd = finish(&mut odd[0]);
                    SplitSums::Orders {
                        ks,
                        orders: levels,
                        even,
                        odd,
                        agrees: fit.agrees,
                    }
                } else {
                    let mut it = levels.into_iter();
                    let (even, odd) =
                        (it.next().unwrap_or_default(), it.next().unwrap_or_default());
                    SplitSums::EvenOdd { even, odd }
                };
            }
            Some(Ok(_)) => {
                frame.split_note = Some("the stage is changing".into());
            }
            Some(Err(why)) => frame.split_note = Some(why.clone()),
            None => {}
        }
        // The newest window joins the recent ones; the headline is their
        // power average.
        let span = (AVERAGE_S * f64::from(rate)) as u64;
        let from = self.span.pushed().saturating_sub(span);
        self.recent.push_back(sums);
        while self.recent.front().is_some_and(|e| e.start < from) {
            self.recent.pop_front();
        }
        self.average(&mut frame, fixed);
        frame
    }

    /// The headline numbers of `frame` from the span's fit
    /// ([`SpanFit`]): the added level is its added power over its music
    /// power, the peak its loudest segment, the level change its
    /// power-weighted gain. Each part is the headline times the part's
    /// share of the added content in the recent windows split alike (each
    /// window's own split, weighted by what the span's fit reads there);
    /// its peak the window's, scaled as the span's fit reads that window.
    fn average(&self, frame: &mut HarmonicsLive, fixed: bool) {
        let Some(newest) = self.recent.back() else {
            return;
        };
        let segs = self.span.fit(self.linear_gain, fixed);
        let own = |e: &WindowSums| SpanRead {
            added: e.added,
            music: e.music_out,
            sxx: e.sxx,
            peak: e.peak,
        };
        // The headline: the whole span, or (before its first group, which
        // cannot happen: a window is a group) the windows' own fits.
        let total = match &segs {
            Some(segs) => span_read(0, u64::MAX, segs),
            None => None,
        };
        let total = total.unwrap_or_else(|| {
            self.recent.iter().map(own).fold(
                SpanRead {
                    added: 0.0,
                    music: 0.0,
                    sxx: 0.0,
                    peak: 0.0,
                },
                |a, r| SpanRead {
                    added: a.added + r.added,
                    music: a.music + r.music,
                    sxx: a.sxx + r.sxx,
                    peak: a.peak.max(r.peak),
                },
            )
        });
        let ratio = if total.music > 0.0 {
            total.added / total.music
        } else {
            0.0
        };
        frame.added_db = round(db(ratio.sqrt()), 100.0);
        frame.added_pct = round(100.0 * ratio.sqrt(), 1e4);
        frame.added_peak_db = round(db(total.peak.sqrt()), 100.0);
        // The output's fitted gain over the quiet prediction's, fitted
        // alike, in the recent windows that have a prediction (the newest
        // must): 0 dB for a linear path at any volume.
        frame.level_change_db = newest.level.and_then(|_| {
            let [out, quiet] = self
                .recent
                .iter()
                .filter_map(|e| e.level)
                .fold([0.0, 0.0], |[a, b], [x, y]| [a + x, b + y]);
            let ratio = (out / quiet).abs();
            (ratio.is_finite() && ratio > 0.0).then(|| round(db(ratio), 1e4))
        });
        frame.drive_vs_sweep_db = round(self.drive_vs_sweep_db, 1e3);

        // The newest windows split alike, each as the span's fit reads it.
        let run: Vec<(&WindowSums, SpanRead)> = self
            .recent
            .iter()
            .rev()
            .take_while(|e| e.split.alike(&newest.split))
            .filter_map(|e| match segs.as_deref() {
                // A window the span no longer holds counts no more.
                Some(s) => span_read(e.start, e.end, s).map(|r| (e, r)),
                None => Some((e, own(e))),
            })
            .collect();
        let weight: f64 = run.iter().map(|(_, r)| r.added).sum();
        let part = |key: &str, order: Option<u32>, pick: &dyn Fn(&SplitSums) -> Part| {
            let (mut share, mut peak) = (0.0, 0.0_f64);
            for (e, r) in &run {
                if e.added <= 0.0 {
                    continue;
                }
                let p = pick(&e.split);
                share += p.power / e.added * r.added;
                if r.music > 0.0 {
                    peak = peak.max(p.peak * (r.added / r.music) / (e.added / e.music_out));
                }
            }
            let share = if weight > 0.0 { share / weight } else { 0.0 };
            HarmonicsLivePart {
                key: key.into(),
                order,
                level_db: round(db((ratio * share).sqrt()), 100.0),
                peak_db: round(db(peak.sqrt()), 100.0),
            }
        };
        match &newest.split {
            SplitSums::None => {}
            SplitSums::EvenOdd { .. } => {
                frame.split = HarmonicsLiveSplit::EvenOdd;
                frame.parts = vec![
                    part("even", None, &|s| s.even()),
                    part("odd", None, &|s| s.odd()),
                ];
            }
            SplitSums::Orders { ks, .. } => {
                let orders: Vec<HarmonicsLivePart> = ks
                    .iter()
                    .enumerate()
                    .map(|(i, &k)| {
                        part(&format!("h{k}"), Some(k as u32), &|s| match s {
                            SplitSums::Orders { orders, .. } => orders[i],
                            _ => Part::default(),
                        })
                    })
                    .collect();
                let even = part("even", None, &|s| s.even());
                let agrees = run
                    .iter()
                    .all(|(e, _)| matches!(e.split, SplitSums::Orders { agrees, .. } if agrees))
                    && orders.iter().all(|p| {
                        p.order.is_some_and(|k| k % 2 == 1)
                            || p.level_db <= even.level_db + AGREE_DB
                    });
                if agrees {
                    frame.split = HarmonicsLiveSplit::Orders;
                    frame.parts = orders;
                } else {
                    // The even orders' terms cancel each other here: their
                    // lines would mislead, their total does not.
                    frame.split = HarmonicsLiveSplit::EvenOdd;
                    frame.parts = vec![even, part("odd", None, &|s| s.odd())];
                    frame.split_note = Some(
                        "the even orders' terms cancel each other at this level, so they are shown as one even total".into(),
                    );
                }
            }
        }
    }
}

/// One window's sums behind the headline: powers are Hann-weighted sums
/// over the window, peaks power ratios against the music out.
struct WindowSums {
    /// Where the window starts and ends ([`SpanFit`]'s frames pushed).
    start: u64,
    end: u64,
    /// The added content's power.
    added: f64,
    /// The music out's power (`g² Σ w x²`).
    music_out: f64,
    /// The music in's power (`Σ w x²`).
    sxx: f64,
    peak: f64,
    /// The covariances of the input with the output and with the quiet
    /// prediction ([`reference::Reading::gains`](super::reference::Reading::gains); `None`: no prediction).
    level: Option<[f64; 2]>,
    split: SplitSums,
}

/// One part's power and peak in a window.
#[derive(Clone, Copy, Default)]
struct Part {
    power: f64,
    peak: f64,
}

/// One window's split of the added content.
enum SplitSums {
    None,
    /// By order (`ks`), with the even total and the odd orders' sum for
    /// the fallback when the even orders cancel; `agrees`: the curve's
    /// evaluation agrees with itself.
    Orders {
        ks: Vec<usize>,
        orders: Vec<Part>,
        even: Part,
        odd: Part,
        agrees: bool,
    },
    EvenOdd {
        even: Part,
        odd: Part,
    },
}

impl SplitSums {
    /// Split the same way (averaged together).
    fn alike(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Orders { ks: a, .. }, Self::Orders { ks: b, .. }) => a == b,
            (Self::EvenOdd { .. }, Self::EvenOdd { .. }) => true,
            _ => false,
        }
    }

    fn even(&self) -> Part {
        match self {
            Self::Orders { even, .. } | Self::EvenOdd { even, .. } => *even,
            Self::None => Part::default(),
        }
    }

    fn odd(&self) -> Part {
        match self {
            Self::Orders { odd, .. } | Self::EvenOdd { odd, .. } => *odd,
            Self::None => Part::default(),
        }
    }
}

/// The running stage is the curve's (its linear gain, to rounding).
fn gains_match(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1e-12)
}

pub(super) fn db(lin: f64) -> f64 {
    if lin > 0.0 && lin.is_finite() {
        (20.0 * lin.log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    }
}

fn round(v: f64, k: f64) -> f64 {
    (v * k).round() / k
}

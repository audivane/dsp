use super::Knob;

/// Capacitance of the interconnect after a pot, F.
pub const INTERCONNECT_F: f64 = 100e-12;
/// A solid-state or unknown input's own capacitance, F.
pub const SOLID_STATE_INPUT_F: f64 = 100e-12;

/// A real pot's treble loss ([`audivane_protocol::HarmonicsPot`]): its
/// output resistance at the attenuation it plays, into the next device's
/// input capacitance, as a one-pole low-pass. The wiper sits where the
/// divider, loaded by the next device's input resistance, gives exactly
/// that attenuation, so the level is the knob's (or the trim's) and only
/// the treble moves: fully open or fully down the pot passes the signal
/// untouched. The coefficient follows the attenuation frame by frame while
/// the knob moves.
#[derive(Clone, Debug, PartialEq)]
pub struct RealPot {
    track: f64,
    /// The next device's input resistance, Ω (infinite: none).
    load: f64,
    /// Input and interconnect capacitance, F.
    cap: f64,
    rate: f64,
    /// A fixed attenuation (a trim); `None`: the knob's.
    fixed: Option<f64>,
    state: Vec<f64>,
}

impl RealPot {
    pub fn new(track: f64, load: f64, cap: f64, rate: f64, channels: usize) -> Self {
        Self {
            track,
            load,
            cap,
            rate,
            fixed: None,
            state: vec![0.0; channels.max(1)],
        }
    }

    /// The same pot held at attenuation `gain` (linear).
    pub fn fixed_at(mut self, gain: f64) -> Self {
        self.fixed = Some(gain);
        self
    }

    /// The pot's output resistance at attenuation `a` (linear, 0 to 1),
    /// Ω: the upper part of the track in parallel with the lower part and
    /// the load, which for the loaded divider at `a` is `a` times the
    /// upper part.
    pub fn output_ohm(&self, a: f64) -> f64 {
        if !(a > 0.0 && a < 1.0) {
            return 0.0;
        }
        let r = self.track;
        let upper = if self.load.is_finite() {
            // a u^2 - (a R + L) u + L R (1 - a) = 0, the root in [0, R].
            let b = a * r + self.load;
            let disc = (b * b - 4.0 * a * self.load * r * (1.0 - a)).max(0.0);
            2.0 * self.load * r * (1.0 - a) / (b + disc.sqrt())
        } else {
            r * (1.0 - a)
        };
        a * upper
    }

    /// The corner frequency at attenuation `a`, Hz (infinite: none).
    pub fn corner_hz(&self, a: f64) -> f64 {
        let ohm = self.output_ohm(a);
        if ohm > 0.0 {
            1.0 / (std::f64::consts::TAU * ohm * self.cap)
        } else {
            f64::INFINITY
        }
    }

    /// Filter `chans` in place behind the knob `ramp` as the block starts
    /// (before it plays the block): while it moves, the coefficient follows
    /// it frame by frame, as the gain does, so the treble never steps at a
    /// block boundary. Real-time safe.
    pub(crate) fn process_knob(&mut self, chans: &mut [&mut [f64]], mut ramp: Knob) {
        if self.fixed.is_some() || !ramp.is_ramping() {
            self.process(chans, ramp.current());
            return;
        }
        let frames = chans.iter().map(|c| c.len()).max().unwrap_or(0);
        let rc = self.cap * self.rate;
        for i in 0..frames {
            let ohm = self.output_ohm(ramp.step());
            let coef = if ohm > 0.0 {
                -(-1.0 / (ohm * rc)).exp_m1()
            } else {
                1.0
            };
            for (chan, state) in chans.iter_mut().zip(&mut self.state) {
                if let Some(x) = chan.get_mut(i) {
                    if x.is_finite() {
                        *state += coef * (*x - *state);
                    }
                    *x = *state;
                }
            }
        }
    }

    /// Filter `chans` in place at the knob's attenuation `knob` (linear)
    /// or the fixed one. Real-time safe.
    pub(crate) fn process(&mut self, chans: &mut [&mut [f64]], knob: f64) {
        let a = self.fixed.unwrap_or(knob);
        let ohm = self.output_ohm(a);
        if ohm <= 0.0 {
            // Fully open or down: no resistance, nothing to filter; the
            // state follows the signal so a later move starts clean.
            for (chan, state) in chans.iter().zip(&mut self.state) {
                if let Some(&last) = chan.last() {
                    *state = if last.is_finite() { last } else { 0.0 };
                }
            }
            return;
        }
        let coef = -(-1.0 / (ohm * self.cap * self.rate)).exp_m1();
        for (chan, state) in chans.iter_mut().zip(&mut self.state) {
            let mut y = *state;
            for x in chan.iter_mut() {
                if x.is_finite() {
                    y += coef * (*x - y);
                }
                *x = y;
            }
            *state = y;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.state.fill(0.0);
    }

    /// The same pot for `channels` channels (a stage split into lanes).
    pub(crate) fn for_channels(&self, channels: usize) -> Self {
        let mut p = self.clone();
        p.state = vec![0.0; channels.max(1)];
        p
    }
}

/// The input capacitance a pot works into at `device` (its first tube's
/// grid with its Miller capacitance at about 0.7 mu of gain, or a
/// solid-state input's), plus an interconnect's, F.
pub fn input_capacitance_f(device: &audivane_protocol::HarmonicsDevice) -> f64 {
    use audivane_protocol::circuit::{TriodeCapacitance, TriodeType};
    use audivane_protocol::{CircuitModel, HarmonicsDeviceKind};
    let circuit = match &device.kind {
        HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
        _ => None,
    };
    let tube = match circuit.map(|c| &c.model) {
        Some(CircuitModel::LineStage(line)) => Some(line.tube),
        Some(CircuitModel::SeTriode(set)) => Some(set.driver.tube),
        Some(CircuitModel::PpTriode(_) | CircuitModel::PpPentode(_)) => Some(TriodeType::MediumMu),
        _ => None,
    };
    let own = tube.map_or(SOLID_STATE_INPUT_F, |tube| {
        let caps = TriodeCapacitance::for_tube(tube);
        let mu = match tube {
            TriodeType::HighMu => 100.0,
            TriodeType::MediumMu => 20.0,
            TriodeType::LowMuPower => 3.9,
        };
        (caps.grid_cathode_pf + caps.grid_plate_pf * (1.0 + 0.7 * mu)) * 1e-12
    });
    own + INTERCONNECT_F
}

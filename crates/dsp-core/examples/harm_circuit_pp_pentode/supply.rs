//! Plate supply equivalents. The averaged rectified source gives
//! hum-free distortion measurements when mains excitation is disabled.
use std::f64::consts::TAU;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rectifier {
    Silicon,
    Tube,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputFilter {
    Capacitor,
    Choke,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SupplyKind {
    Regulated,
    Rectified {
        rectifier: Rectifier,
        filter: InputFilter,
        mains_hz: Option<f64>,
    },
}

#[derive(Clone, Copy)]
pub struct Supply {
    pub rail: f64,
    pub current: f64,
    pub nominal: f64,
    resistance: f64,
    capacitance: f64,
    choke: f64,
    mains_hz: Option<f64>,
    phase: f64,
    source: f64,
}

impl Supply {
    pub fn new(kind: SupplyKind, nominal: f64, idle: f64) -> Self {
        let (resistance, capacitance, choke, mains_hz) = match kind {
            SupplyKind::Regulated => (0.0, 0.0, 0.0, None),
            SupplyKind::Rectified {
                rectifier,
                filter,
                mains_hz,
            } => {
                let r = match rectifier {
                    Rectifier::Silicon => 100.0,
                    Rectifier::Tube => 260.0,
                };
                match filter {
                    InputFilter::Capacitor => {
                        let c = if rectifier == Rectifier::Silicon {
                            220e-6
                        } else {
                            100e-6
                        };
                        (r, c, 0.0, mains_hz)
                    }
                    InputFilter::Choke => (r + 70.0, 150e-6, 5.0, mains_hz),
                }
            }
        };
        let dc = nominal + resistance * idle;
        let source = match mains_hz {
            Some(_) if choke > 0.0 => dc * std::f64::consts::FRAC_PI_2,
            Some(_) => {
                // Match average charging current at the idle voltage:
                // integral of max(Vpk sin(theta) - B+, 0) over a half cycle.
                let mut lo = nominal;
                let mut hi = 3.0 * dc;
                for _ in 0..48 {
                    let pk = (lo + hi) * 0.5;
                    let a = (nominal / pk).asin();
                    let mean = (2.0 * pk * a.cos() - nominal * (std::f64::consts::PI - 2.0 * a))
                        / std::f64::consts::PI;
                    if mean < resistance * idle {
                        lo = pk;
                    } else {
                        hi = pk;
                    }
                }
                (lo + hi) * 0.5
            }
            None => dc,
        };
        Self {
            rail: nominal,
            current: idle,
            nominal,
            resistance,
            capacitance,
            choke,
            mains_hz,
            phase: 0.0,
            source,
        }
    }

    pub fn step(&mut self, load: f64, h: f64) {
        if self.resistance == 0.0 {
            self.rail = self.nominal;
            return;
        }
        let source = self.mains_hz.map_or(self.source, |hz| {
            self.phase = (self.phase + hz * h).fract();
            self.source * (TAU * self.phase).sin().abs()
        });
        // Backward Euler on the supply network. When the capacitor sits
        // first, the rectifier conducts only above its voltage. In choke
        // input it can conduct below B+ while the choke still carries current.
        let k = h / self.capacitance;
        let discharge = self.rail - k * load;
        let z = self.choke / h;
        self.current =
            ((source - discharge + z * self.current) / (self.resistance + z + k)).max(0.0);
        self.rail = (discharge + k * self.current).max(0.0);
    }
}

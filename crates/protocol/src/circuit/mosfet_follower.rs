#[cfg(doc)]
use super::CircuitModel;
use super::check;
use serde::{Deserialize, Serialize};

// ------------------------------------------------------- class A follower

/// The output devices of a class A follower stage.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FollowerTopology {
    /// One N-channel follower from the positive rail, a constant-current
    /// sink to the negative rail as its load: the standing current in one
    /// device, the output impedance its 1/gm.
    SingleEnded,
    /// A complementary pair biased into class A (a bias spreader between
    /// the gates), each source through its own resistor to the output.
    PushPull,
}

/// How the follower's output reaches the load.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OutputCoupling {
    /// Direct, with a DC servo: an integrator trimming the front end's
    /// bias (its own output limited to +-3 V, as the op-amp's swing).
    Servo,
    /// A coupling capacitor in series with the load (typical of a
    /// single-supply build), its DC set once, no servo.
    Capacitor,
}

/// The follower's supply: a regulated pair of rails, or a transformer and
/// bridge into C-R-C reservoirs per rail.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FollowerSupply {
    /// Regulated (no sag, no ripple) or unregulated (a bridge from the
    /// mains, or averaged DC behind the rectifier's drop and resistance).
    pub regulated: bool,
    /// Mains frequency, Hz (40..=70); `null`: the rectifier fed averaged
    /// DC (sag without ripple). Unregulated only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub mains_hz: Option<f64>,
    /// Power transformer winding resistance per rail, ohm (0..=10).
    pub winding_ohm: f64,
    /// Reservoir capacitor per rail, uF (100..=100000).
    pub reservoir_uf: f64,
    /// Series resistance between the reservoir and the rail (the filter's
    /// R), ohm (0..=10).
    pub series_ohm: f64,
    /// Filter capacitor at the rail, uF (100..=100000).
    pub filter_uf: f64,
}

/// A zero-feedback class A MOSFET follower amp
/// ([`CircuitModel::MosfetFollower`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MosfetFollowerCircuit {
    pub topology: FollowerTopology,
    /// The source's peak swing for a 0 dBFS 1 kHz sine at the drive
    /// follow's reference (or at any volume without it), V (0.1..=50):
    /// how hard the source drives the amp. The input scale is fixed across
    /// loads (a fixed source), so the output at 1 kHz follows 1/gm into
    /// the load.
    pub drive_v: f64,
    /// Standing current per output device, A (0.1..=10).
    pub iq: f64,
    /// Power rails, +-V (5..=100).
    pub rail: f64,
    /// Output impedance the stage is designed to, ohm (0.02..=5): the
    /// output devices' channel constants are solved for it.
    pub source_ohm: f64,
    /// The output devices' channel-length modulation, 1/V (0..=0.02).
    pub lambda: f64,
    /// Push-pull: the P device's transconductance over the N's, dB
    /// (0..=2).
    pub mismatch_db: f64,
    /// Push-pull: each device's source resistor to the output node,
    /// ohm (0..=1).
    pub source_resistor_ohm: f64,
    /// The current sink's output resistance, ohm (100..=100000;
    /// single-ended).
    pub sink_ohm: f64,
    /// The front end JFET's junction reverse breakdown, V (20..=200): it
    /// sets how much DC the input capacitor keeps after a hard clip (the
    /// blocking and its recovery).
    pub jfet_bv: f64,
    /// The output gates' bidirectional protection zener, V (5..=25).
    pub gate_zener_v: f64,
    /// The DC servo's time constant, s (0.1..=10; servo coupling).
    pub servo_tau: f64,
    pub output_coupling: OutputCoupling,
    /// The output coupling capacitor, mF (0.1..=100; capacitor coupling).
    pub cap_mf: f64,
    pub supply: FollowerSupply,
}

impl MosfetFollowerCircuit {
    pub fn validate(&self) -> Result<(), String> {
        check("drive_v", self.drive_v, 0.1, 50.0)?;
        check("iq", self.iq, 0.1, 10.0)?;
        check("rail", self.rail, 5.0, 100.0)?;
        check("source_ohm", self.source_ohm, 0.02, 5.0)?;
        check("lambda", self.lambda, 0.0, 0.02)?;
        check("mismatch_db", self.mismatch_db, 0.0, 2.0)?;
        check("source_resistor_ohm", self.source_resistor_ohm, 0.0, 1.0)?;
        check("sink_ohm", self.sink_ohm, 100.0, 100_000.0)?;
        check("jfet_bv", self.jfet_bv, 20.0, 200.0)?;
        check("gate_zener_v", self.gate_zener_v, 5.0, 25.0)?;
        check("servo_tau", self.servo_tau, 0.1, 10.0)?;
        check("cap_mf", self.cap_mf, 0.1, 100.0)?;
        let s = &self.supply;
        if let Some(hz) = s.mains_hz {
            check("supply.mains_hz", hz, 40.0, 70.0)?;
        }
        check("supply.winding_ohm", s.winding_ohm, 0.0, 10.0)?;
        check("supply.reservoir_uf", s.reservoir_uf, 100.0, 100_000.0)?;
        check("supply.series_ohm", s.series_ohm, 0.0, 10.0)?;
        check("supply.filter_uf", s.filter_uf, 100.0, 100_000.0)?;
        Ok(())
    }
}

/// The `class_a_ss_amp` circuit at its rated level: a single-ended 2 A
/// follower on +-20 V (0.27 ohm designed output impedance, 2 k sink),
/// 220 ohm gate stoppers, a 1.6 nF gate-source and a depletion
/// gate-drain capacitance, a 15 V gate zener, an N-JFET common-source
/// front end (24 mA IDSS, -1.2 V pinch-off, 12 mA standing, gm Rs 15) on
/// its own regulated +36/-20 V rails, AC coupled at its gate, driving the
/// gate directly; direct coupled with a 1 s servo. 0 dBFS at 1 kHz into
/// 8 ohm is 12.8 V peak (the preset's +80 % current swing), the output
/// normalised to unity small-signal gain there.
pub const MOSFET_FOLLOWER_REFERENCE: MosfetFollowerCircuit = MosfetFollowerCircuit {
    topology: FollowerTopology::SingleEnded,
    drive_v: 2.8331,
    iq: 2.0,
    rail: 20.0,
    source_ohm: 0.27,
    lambda: 0.002,
    mismatch_db: 0.5,
    source_resistor_ohm: 0.1,
    sink_ohm: 2000.0,
    jfet_bv: 50.0,
    gate_zener_v: 15.0,
    servo_tau: 1.0,
    output_coupling: OutputCoupling::Servo,
    cap_mf: 10.0,
    supply: FollowerSupply {
        regulated: true,
        mains_hz: None,
        winding_ohm: 0.1,
        reservoir_uf: 22e3,
        series_ohm: 0.1,
        filter_uf: 22e3,
    },
};

/// The dual unregulated supply the study's variants use: a bridge from
/// the mains into 22 mF, 0.1 ohm, 22 mF per rail.
pub(super) const FOLLOWER_UNREGULATED: FollowerSupply = FollowerSupply {
    regulated: false,
    mains_hz: Some(50.0),
    ..MOSFET_FOLLOWER_REFERENCE.supply
};

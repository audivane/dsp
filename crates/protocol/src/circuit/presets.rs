use super::{
    CircuitBias, CircuitModel, CircuitSupply, DriverLoad, FollowerTopology, LineStageCircuit,
    MOSFET_FOLLOWER_REFERENCE, MosfetFollowerCircuit, OutputCoupling, SeTriodeCircuit,
    SupplyFilter, SupplyKind, mosfet_follower::FOLLOWER_UNREGULATED,
};
use crate::HarmonicsCircuitModel;
use serde::Serialize;

/// One built-in circuit preset ([`circuit_presets`]).
#[derive(Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CircuitPreset {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The circuit implementation for an amplifier device.
    pub circuit: HarmonicsCircuitModel,
}

fn preset(id: &str, name: &str, description: &str, model: CircuitModel) -> CircuitPreset {
    CircuitPreset {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        circuit: HarmonicsCircuitModel {
            model,
            solver_rate: Default::default(),
            input_network: None,
        },
    }
}

fn system_preset(system_id: &str, circuit_id: &str) -> CircuitPreset {
    let system = crate::harmonics_system(system_id).expect("built-in Harmonics system");
    let model = system
        .config
        .devices
        .iter()
        .find_map(|device| match &device.kind {
            crate::HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
            _ => None,
        })
        .expect("built-in system circuit");
    CircuitPreset {
        id: circuit_id.into(),
        name: system.name.clone(),
        description: system.gear.clone(),
        circuit: model.clone(),
    }
}

/// The built-in circuit presets: the reference setups the systems match,
/// and the common real variants of their supply and bias.
pub fn circuit_presets() -> &'static [CircuitPreset] {
    static PRESETS: std::sync::OnceLock<Vec<CircuitPreset>> = std::sync::OnceLock::new();
    PRESETS.get_or_init(|| {
        let fixed_set = system_preset("set_amp", "se_triode_reference");
        let rectified_set = system_preset("set_amp_rectified", "se_triode_tube_clc");
        let cathode_set = system_preset("set_amp_cathode_bias", "se_triode_cathode_bias_resistor");
        let line = system_preset("tube_output_stage", "line_stage");
        let headphone = system_preset("tube_otl_headphone", "otl_headphone");
        let (
            CircuitModel::SeTriode(fixed),
            CircuitModel::SeTriode(rectified),
            CircuitModel::SeTriode(cathode),
            CircuitModel::LineStage(line_model),
            CircuitModel::LineStage(headphone_model),
        ) = (&fixed_set.circuit.model, &rectified_set.circuit.model, &cathode_set.circuit.model,
             &line.circuit.model, &headphone.circuit.model) else {
            unreachable!("stock solver families")
        };
        let tube_clc = rectified.supply;
        vec![
            fixed_set.clone(),
            rectified_set,
            system_preset("set_amp_rectified_dual_mono", "se_triode_tube_clc_dual_mono"),
            preset(
                "se_triode_cathode_bias",
                "SE triode, current-source driver and cathode bias",
                "A current-source driver and power triode on bypassed cathode resistors and a vacuum-rectified CLC supply.",
                CircuitModel::SeTriode(SeTriodeCircuit {
                    driver: fixed.driver,
                    driver_load: DriverLoad::CurrentSource,
                    bias: CircuitBias::Cathode,
                    ..*cathode
                }),
            ),
            preset(
                "se_triode_choke_input",
                "SE triode, choke input, 60 Hz",
                "Fixed-bias triodes on silicon diodes into a choke-input filter from 60 Hz mains.",
                CircuitModel::SeTriode(SeTriodeCircuit {
                    supply: CircuitSupply {
                        kind: SupplyKind::SiliconRectifier,
                        filter: SupplyFilter::ChokeInput,
                        mains_hz: Some(60.0),
                        ..tube_clc
                    },
                    ..*fixed
                }),
            ),
            cathode_set,
            system_preset("set_amp_cancel", "se_triode_cancel"),
            system_preset("pp_triode_amp", "pp_triode_reference"),
            system_preset("pp_triode_amp_cathodyne", "pp_triode_cathodyne"),
            system_preset("pp_triode_amp_mismatched", "pp_triode_mismatched"),
            system_preset("pp_amp", "pp_pentode_silicon"),
            system_preset("pp_amp_dual_mono", "pp_pentode_silicon_dual_mono"),
            system_preset("pp_amp_tube_rectifier", "pp_pentode_tube"),
            system_preset("class_ab_ss_amp", "ss_feedback_reference"),
            system_preset("vintage_class_ab_ss_amp", "ss_feedback_vintage"),
            preset(
                "mosfet_class_a_se",
                "Class A follower, regulated, servo",
                "One 2 A N-channel follower on +-20 V with a current sink, a JFET front end with local degeneration and a DC servo. This setup uses the standalone full-swing drive reference.",
                CircuitModel::MosfetFollower(MOSFET_FOLLOWER_REFERENCE),
            ),
            system_preset("class_a_ss_amp", "mosfet_class_a_se_system"),
            preset(
                "mosfet_class_a_unregulated",
                "Class A follower, unregulated",
                "The reference amp on a transformer and bridge from 50 Hz mains into 22 mF, 0.1 ohm, 22 mF per rail: the class A current makes the rails sag under load and the reservoir's ripple reaches the output.",
                CircuitModel::MosfetFollower(MosfetFollowerCircuit {
                    supply: FOLLOWER_UNREGULATED,
                    ..MOSFET_FOLLOWER_REFERENCE
                }),
            ),
            preset(
                "mosfet_class_a_cap",
                "Class A follower, capacitor coupled",
                "The unregulated amp with a 10 mF output capacitor (a single-supply build) instead of the servo: its DC is set once, so the load never sees the follower's offset, and the capacitor's charge moves the level after an overload.",
                CircuitModel::MosfetFollower(MosfetFollowerCircuit {
                    supply: FOLLOWER_UNREGULATED,
                    output_coupling: OutputCoupling::Capacitor,
                    ..MOSFET_FOLLOWER_REFERENCE
                }),
            ),
            preset(
                "mosfet_class_a_pp",
                "Complementary follower in class A",
                "A complementary pair on a shared output node, 1 A each (the same 1.6 A rated peak as the single-ended stage), each through a 0.1 ohm source resistor, the P device 0.5 dB above the N: the even orders largely cancel, the odd ones and the drive's own distortion remain.",
                CircuitModel::MosfetFollower(MosfetFollowerCircuit {
                    topology: FollowerTopology::PushPull,
                    iq: 1.0,
                    ..MOSFET_FOLLOWER_REFERENCE
                }),
            ),
            line.clone(),
            preset(
                "line_stage_tube_clc",
                "Tube line stage, tube rectifier",
                "The line stage on a vacuum rectifier into a CLC filter from 50 Hz mains: B+ sags a little with the signal and carries ripple hum, which a cathode follower would pass and a plate output inverts.",
                CircuitModel::LineStage(LineStageCircuit {
                    supply: tube_clc,
                    ..*line_model
                }),
            ),
            headphone.clone(),
            preset(
                "otl_tube_clc",
                "OTL headphone amp, tube rectifier",
                "The OTL on a vacuum rectifier into a CLC filter from 50 Hz mains: the follower's current swings with the music, so B+ sags under loud passages and its ripple reaches the headphones.",
                CircuitModel::LineStage(LineStageCircuit {
                    supply: tube_clc,
                    ..*headphone_model
                }),
            ),
        ]
    })
}

/// The built-in circuit preset `id`.
pub fn circuit_preset(id: &str) -> Option<&'static CircuitPreset> {
    circuit_presets().iter().find(|p| p.id == id)
}

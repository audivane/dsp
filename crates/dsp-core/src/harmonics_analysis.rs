//! Internal layer-analysis configuration used when compiling fitted amplifier
//! devices and running layer-level unit tests.

use audivane_protocol::{
    DriveFollow, HarmonicsLayer, OutputStage, RectifiedSetLayer, harmonics_preset,
};
use std::borrow::Cow;

/// Solver input for layer analysis, independent of the live wiring protocol.
#[derive(Clone, Debug, PartialEq)]
pub struct HarmonicsAnalysisConfig {
    pub enabled: bool,
    /// The layers, in order. Disabled layers are kept but not applied.
    pub layers: Vec<HarmonicsLayer>,
    /// Remove DC offset introduced by even-order harmonics.
    pub dc_block: bool,
    /// Optional label (ignored by the engine).
    pub system: Option<String>,
    /// The amp's output into its load, after the layers
    /// (`None`: none, as an amp with no output impedance into any load).
    pub output_stage: Option<OutputStage>,
    /// The layers' drive follows the master volume around a reference.
    pub drive_follows_volume: Option<DriveFollow>,
    /// Where the listener's volume control sits in the chain (`None`: from
    /// the layer kinds, a tape or unlinked flux layer ahead of it and the
    /// rest after). Only the drive follow uses it.
    pub volume_position: Option<VolumePosition>,
}

/// Where the listener's volume control sits in an analysis layer chain, for the
/// drive follow ([`DriveFollow`]): the first layer that follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumePosition {
    /// The first layer after the control, in config order: 0 (the control
    /// ahead of the first layer: every layer follows) up to the layer count
    /// (after the last one: none does).
    pub first_following: u32,
}

impl VolumePosition {
    /// Whether layer `index` sits after the control (0: before the first
    /// layer, every layer after it).
    pub fn follows(&self, index: usize) -> bool {
        index >= self.first_following as usize
    }
}

impl Default for HarmonicsAnalysisConfig {
    /// One layer from the `se_triode_high_mu` preset (audible at programme
    /// levels; the hand-picked `triode` is near inaudible there).
    fn default() -> Self {
        Self::from_preset("se_triode_high_mu").expect("the se_triode_high_mu preset exists")
    }
}

impl HarmonicsAnalysisConfig {
    pub fn is_active(&self) -> bool {
        self.enabled
    }

    /// A one-layer config from the preset `id`.
    pub fn from_preset(id: &str) -> Option<Self> {
        Some(Self {
            system: None,
            enabled: true,
            layers: vec![harmonics_preset(id)?.to_layer()],
            dc_block: true,
            output_stage: None,
            drive_follows_volume: None,
            volume_position: None,
        })
    }

    /// The layers that are applied.
    pub fn active_layers(&self) -> impl Iterator<Item = &HarmonicsLayer> {
        self.layers.iter().filter(|l| l.enabled())
    }

    /// The connected rectified SET block in Layers mode, with its index.
    pub fn active_rectified_set(&self) -> Option<(usize, &RectifiedSetLayer)> {
        if !self.enabled {
            return None;
        }
        self.layers
            .iter()
            .enumerate()
            .find_map(|(i, layer)| match layer {
                HarmonicsLayer::RectifiedSet(layer) if layer.enabled => Some((i, layer)),
                _ => None,
            })
    }

    /// The config with every linked flux layer resolved against the
    /// output stage (`FluxLayer::resolved`); borrowed when none follows it.
    pub fn resolve_flux_links(&self) -> Cow<'_, Self> {
        let stage = self.output_stage.as_ref();
        let linked = |l: &HarmonicsLayer| matches!(l, HarmonicsLayer::Flux(f) if f.followed_low_hz(stage).is_some());
        if !self.layers.iter().any(linked) {
            return Cow::Borrowed(self);
        }
        let mut c = self.clone();
        for l in &mut c.layers {
            if let HarmonicsLayer::Flux(f) = l {
                *f = f.resolved(stage);
            }
        }
        Cow::Owned(c)
    }
}

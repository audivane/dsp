//! The plate feeds of a series chain. The RC takes the donor's plate
//! detector output after each frame and supplies the resulting voltage
//! to the receiver at the next frame.

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use super::HarmonicsAnalysisConfig;
use audivane_protocol::{ChebyshevLayer, HarmonicsLayer};

/// Stable across editing the settings of a named device or moving it in
/// the list. For a custom device the harmonic curve identifies it.
fn layer_identity(layer: &HarmonicsLayer) -> Option<u64> {
    let HarmonicsLayer::Chebyshev(ChebyshevLayer {
        preset,
        levels_db,
        signs,
        invert_even,
        ..
    }) = layer
    else {
        return None;
    };
    let mut h = DefaultHasher::new();
    preset.hash(&mut h);
    if preset.is_none() {
        levels_db.map(|db| db.map(f64::to_bits)).hash(&mut h);
        signs.hash(&mut h);
        invert_even.hash(&mut h);
    }
    Some(h.finish())
}

pub fn validate_supply_links(config: &HarmonicsAnalysisConfig) -> Result<(), String> {
    let rectified = config.active_rectified_set().map(|(i, _)| i);
    for (i, layer) in config.layers.iter().enumerate() {
        if let HarmonicsLayer::RectifiedSet(layer) = layer {
            layer.validate().map_err(|e| format!("layers[{i}].{e}"))?;
            crate::harmonics::circuit::se_triode::check(&layer.model)
                .map_err(|e| format!("layers[{i}].{e}"))?;
            if layer.enabled && rectified.is_some_and(|first| first != i) {
                return Err(format!(
                    "layers[{i}]: only one rectified SET can drive the selected load"
                ));
            }
        }
        if rectified.is_some()
            && matches!(layer, HarmonicsLayer::Flux(layer) if layer.enabled && layer.follow_output.is_some_and(|f| f.enabled))
        {
            return Err(format!(
                "layers[{i}].follow_output: the rectified SET already drives the selected load through its transformer"
            ));
        }
        let HarmonicsLayer::Chebyshev(layer) = layer else {
            continue;
        };
        let Some(link) = layer.shared_supply else {
            continue;
        };
        link.validate().map_err(|e| format!("layers[{i}].{e}"))?;
        let j = link.donor_layer as usize;
        let err = |why| format!("layers[{i}].shared_supply.donor_layer {why} (got {j})");
        if i == j {
            return Err(err("must refer to another layer"));
        }
        let Some(HarmonicsLayer::Chebyshev(donor)) = config.layers.get(j) else {
            return Err(err("must refer to a Chebyshev layer"));
        };
        if layer.enabled
            && donor.enabled
            && layer.amount > 0.0
            && donor.amount > 0.0
            && rectified.is_some_and(|k| i.min(j) < k && k < i.max(j))
        {
            return Err(err(
                "must be on the same side of the rectified SET as its receiver",
            ));
        }
        if donor.shared_supply.is_some() {
            return Err(err("must refer to a layer with its own supply"));
        }
    }
    Ok(())
}

/// Keep an inactive donor's receiver on its own supply. For an active
/// donor, substitute its plate range, leaving the receiver's screen alone.
pub(crate) fn resolve(config: &HarmonicsAnalysisConfig) -> Cow<'_, HarmonicsAnalysisConfig> {
    let mut resolved = Cow::Borrowed(config);
    for (i, layer) in config.layers.iter().enumerate() {
        let HarmonicsLayer::Chebyshev(layer) = layer else {
            continue;
        };
        let Some(mut link) = layer.shared_supply else {
            continue;
        };
        let donor = match config.layers.get(link.donor_layer as usize) {
            Some(HarmonicsLayer::Chebyshev(donor)) if donor.enabled && donor.amount > 0.0 => {
                Some(donor)
            }
            _ => None,
        };
        let HarmonicsLayer::Chebyshev(layer) = &mut resolved.to_mut().layers[i] else {
            unreachable!();
        };
        layer.shared_supply = donor.map(|donor| {
            link.plate_depth_db = Some(donor.sag.map_or(0.0, |s| s.rail_db() * donor.amount));
            if let Some(sag) = &mut layer.sag {
                sag.depth_db = 0.0;
                if sag.regulated() {
                    sag.supply = None;
                }
            }
            link
        });
    }
    resolved
}

#[derive(Clone, Debug)]
pub(super) struct SupplyTap {
    pub(super) receiver: usize,
    pub(super) donor: usize,
    alpha: f64,
    pub(super) max_drop: f64,
    pub(super) identity: Option<(u64, u64)>,
    pub(super) drop: Vec<f64>,
}

impl SupplyTap {
    pub(super) fn step(&mut self, channel: usize, plate: f64) {
        let drop = &mut self.drop[channel];
        *drop += self.alpha * ((1.0 - plate) - *drop);
        if *drop < 1e-30 {
            *drop = 0.0;
        }
    }
}

/// Layers between linked endpoints must run together in frame order.
#[derive(Clone, Debug)]
pub(super) struct SupplySpan {
    pub(super) layers: Range<usize>,
    pub(super) taps: Range<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct SharedSupply {
    pub(super) taps: Vec<SupplyTap>,
    pub(super) spans: Vec<SupplySpan>,
    /// Elapsed frames in the current filter-tail flush interval, shared by
    /// every span. The RC itself still steps once per sample per channel.
    pub(super) flush_pos: usize,
    pub(super) settle_frames: usize,
}

impl SharedSupply {
    /// The config must have its plate ranges resolved. Indices in the
    /// runtime plan refer to positions in the active layer chain.
    pub(super) fn new(
        config: &HarmonicsAnalysisConfig,
        rate: f64,
        channels: usize,
    ) -> Option<Self> {
        if !config.active_layers().any(|l| {
            matches!(l, HarmonicsLayer::Chebyshev(c)
                if c.amount > 0.0 && c.shared_plate_depth().is_some_and(|depth| depth > 0.0))
        }) {
            return None;
        }
        let active: Vec<_> = config
            .layers
            .iter()
            .enumerate()
            .filter(|(_, layer)| layer.enabled() && layer.amount() > 0.0)
            .collect();
        let ids: Vec<_> = config.layers.iter().map(layer_identity).collect();
        let unique =
            |i: usize| ids[i].filter(|id| ids.iter().filter(|&&k| k == Some(*id)).count() == 1);
        let mut taps = Vec::new();
        let mut settle_s: f64 = 0.0;
        for (_, layer) in &active {
            let HarmonicsLayer::Chebyshev(layer) = layer else {
                continue;
            };
            if let Some(sag) = layer.sag {
                if sag.rail_db() > 0.0 {
                    settle_s = settle_s.max(8e-3 * sag.attack_ms.max(sag.release_ms));
                }
                if let Some(screen) = sag.screen.filter(|_| sag.screen_db() > 0.0) {
                    settle_s = settle_s.max(8e-3 * screen.attack_ms.max(screen.release_ms));
                }
            }
            if let Some(bias) = layer.bias.filter(|b| {
                b.is_on() && b.bias_kind() == audivane_protocol::HarmonicsBiasKind::Cathode
            }) {
                settle_s = settle_s.max(8e-3 * bias.attack_ms.max(bias.release_ms));
            }
        }
        for (receiver, &(index, layer)) in active.iter().enumerate() {
            let HarmonicsLayer::Chebyshev(layer) = layer else {
                continue;
            };
            let Some(link) = layer.shared_supply else {
                continue;
            };
            let Some(depth) = link.plate_depth_db.filter(|&d| d > 0.0) else {
                continue;
            };
            let Some(donor) = active
                .iter()
                .position(|(i, _)| *i == link.donor_layer as usize)
            else {
                continue;
            };
            let tau = link.rc_ms * 1e-3;
            // The two cascaded poles can be equally slow. Allow their
            // settling times to add (the donor is simulated as played).
            let donor_ms = match active[donor].1 {
                HarmonicsLayer::Chebyshev(c) => {
                    c.sag.map_or(0.0, |s| s.attack_ms.max(s.release_ms))
                }
                _ => 0.0,
            };
            settle_s = settle_s.max(8.0 * (tau + donor_ms * 1e-3));
            taps.push(SupplyTap {
                receiver,
                donor,
                alpha: -(-1.0 / (tau * rate)).exp_m1(),
                max_drop: -(-depth / 20.0 * std::f64::consts::LN_10).exp_m1(),
                identity: unique(index).zip(unique(active[donor].0)),
                drop: vec![0.0; channels],
            });
        }
        taps.sort_unstable_by_key(|tap| tap.receiver.min(tap.donor));
        let mut spans: Vec<SupplySpan> = Vec::new();
        for (i, tap) in taps.iter().enumerate() {
            let start = tap.receiver.min(tap.donor);
            let end = tap.receiver.max(tap.donor) + 1;
            if let Some(span) = spans.last_mut()
                && start < span.layers.end
            {
                span.layers.end = span.layers.end.max(end);
                span.taps.end = i + 1;
            } else {
                spans.push(SupplySpan {
                    layers: start..end,
                    taps: i..i + 1,
                });
            }
        }
        (!taps.is_empty()).then_some(Self {
            taps,
            spans,
            flush_pos: 0,
            settle_frames: (settle_s * rate).ceil() as usize,
        })
    }

    pub(super) fn for_channel(&self, c: usize) -> Self {
        let mut part = self.clone();
        for (tap, source) in part.taps.iter_mut().zip(&self.taps) {
            tap.drop = vec![source.drop[c]];
        }
        part
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Stage;
    use crate::harmonics::{Harmonics, LiveLayer, VolumePosition, fitted_system};
    use crate::level::loudness::{
        STAGE_LOUDNESS_RATE, stage_loudness_change, stage_loudness_reference,
    };
    use audivane_protocol::HarmonicsSag;

    fn cheb(config: &mut HarmonicsAnalysisConfig, i: usize) -> &mut ChebyshevLayer {
        let HarmonicsLayer::Chebyshev(c) = &mut config.layers[i] else {
            unreachable!();
        };
        c
    }

    #[test]
    fn rectified_state_survives_a_mixed_chain_handover_and_channel_split() {
        use audivane_protocol::circuit::{CircuitModel, circuit_preset};
        use audivane_protocol::{DriveFollow, RectifiedSetLayer};
        use std::f64::consts::TAU;

        let CircuitModel::SeTriode(model) =
            circuit_preset("se_triode_tube_clc").unwrap().circuit.model
        else {
            unreachable!();
        };
        let layer = HarmonicsLayer::RectifiedSet(RectifiedSetLayer {
            enabled: true,
            model,
        });
        let system = fitted_system("set_amp");
        let mut config = HarmonicsAnalysisConfig {
            layers: vec![layer],
            drive_follows_volume: Some(DriveFollow::new(-12.0)),
            ..system
        };
        let rate = 48_000.0;
        let physical = Harmonics::try_analysis(&config, rate, 2).unwrap();
        let mut l = audivane_protocol::harmonics_preset("se_triode_high_mu")
            .unwrap()
            .to_layer();
        if let HarmonicsLayer::Chebyshev(l) = &mut l {
            l.amount = 0.5;
        }
        config.layers.insert(0, l.clone());
        config.layers.push(l);
        config.volume_position = Some(VolumePosition { first_following: 0 });

        let build = || Harmonics::try_analysis(&config, rate, 2).unwrap();
        let mut playing = build();
        assert!(playing.is_series());
        assert!(playing.output_filter().is_none());
        let upstream = playing.series[0].latency_frames();
        let downstream = playing.series[2].latency_frames();
        assert!(upstream > 0 && downstream > 0);
        assert_eq!(
            playing.latency_frames(),
            upstream + physical.latency_frames() + downstream
        );
        let mut prefix = vec![0.0; 11_337];
        for (i, x) in prefix.iter_mut().enumerate() {
            *x = 3.2 * (TAU * 127.0 * i as f64 / rate).sin();
        }
        let mut opposite = prefix.iter().map(|x| -0.8 * x).collect::<Vec<_>>();
        playing.set_master_volume_db(-4.0);
        playing.process(&mut [&mut prefix, &mut opposite]);

        // Inherit the rectified block in place. Ordinary layers are
        // deliberately independent so compare the block output directly.
        let mut next = build();
        next.set_master_volume_db(-4.0);
        next.inherit_supply_state(&mut playing);
        let old = playing.series[1].circuit.as_deref_mut().unwrap();
        let new = next.series[1].circuit.as_deref_mut().unwrap();
        let mut first = [0.0; 931];
        let mut second = first;
        old.process(&mut [&mut first, &mut second]);
        let mut split = new.split_channels();
        let mut a = [0.0; 931];
        let mut b = a;
        for chunk in a.chunks_mut(17) {
            split[0].process(&mut [chunk]);
        }
        for chunk in b.chunks_mut(511) {
            split[1].process(&mut [chunk]);
        }
        assert_eq!(a, first);
        assert_eq!(b, second);

        let playing = build();
        let bound = 10.0_f64.powf(playing.peak_gain_db() / 20.0);
        let mut stressed = playing;
        let mut block = [f64::NAN, f64::INFINITY, -f64::MAX, f64::MAX].repeat(300);
        stressed.process(&mut [&mut block]);
        assert!(block.iter().all(|x| x.abs() <= bound * (1.0 + 1e-12)));
    }

    #[test]
    fn changing_the_rc_and_moving_the_donor_keeps_the_charged_rail() {
        let mut config = fitted_system("set_amp_cancel");
        config.output_stage = None;
        config.layers.truncate(2);
        cheb(&mut config, 1).sag = Some(HarmonicsSag::new(3.0, 5.0, 90.0));
        let mut playing = Harmonics::try_analysis(&config, 48_000.0, 2).unwrap();
        playing.process_layers(&mut [&mut [0.8; 48_000], &mut [0.3; 48_000]]);
        let mut split = playing.clone().split_channels();

        config.layers.swap(0, 1);
        let tap = cheb(&mut config, 1).shared_supply.as_mut().unwrap();
        tap.donor_layer = 0;
        tap.rc_ms = 20.0;
        let mut next = Harmonics::try_analysis(&config, 48_000.0, 2).unwrap();
        let mut new_split = next.clone().split_channels();
        next.inherit_supply_state(&mut playing);
        let drop = |s: &Harmonics, c| s.shared_supply.as_ref().unwrap().taps[0].drop[c];
        assert!(drop(&next, 0) > drop(&next, 1));
        assert!(drop(&next, 1) > 0.01);
        for (c, (dest, src)) in new_split.iter_mut().zip(&mut split).enumerate() {
            dest.inherit_supply_state(src);
            assert_eq!(drop(dest, 0), drop(&next, c));
        }
        let expected_receiver = -20.0 * (1.0 - drop(&next, 0)).log10();
        let mut live = [LiveLayer::default(); 2];
        next.process_layers(&mut [&mut [0.0], &mut [0.0]]);
        assert_eq!(next.live_layers(&mut live), 2);
        assert_eq!(live[1].sag_db, expected_receiver);
        assert!(live[0].sag_db > 1.0);
    }

    #[test]
    fn loudness_matches_steady_playback_on_the_reference() {
        let mut config = fitted_system("set_amp_cancel");
        config.layers.truncate(2);
        cheb(&mut config, 1).sag = Some(HarmonicsSag::new(3.0, 5.0, 90.0));
        let mut stage = Harmonics::try_analysis(&config, STAGE_LOUDNESS_RATE, 1).unwrap();
        let input = stage_loudness_reference();
        // Feed actual playback two periods of history before measuring a
        // third period, independently of the A/B presettling code.
        for _ in 0..2 {
            stage.process(&mut [&mut input.clone()]);
        }
        let mut out = input.clone();
        stage.process(&mut [&mut out]);
        let expected = stage_loudness_change(&input, &out);
        let matched = Harmonics::analysis_loudness_change_db(&config).unwrap();
        assert!((expected - matched).abs() < 1e-5, "{expected} vs {matched}");
    }
}

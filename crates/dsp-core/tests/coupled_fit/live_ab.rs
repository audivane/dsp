#[path = "../common/live_ab.rs"]
mod reference;

use super::{chain::spec, fixture, load, two_way};
use audivane_dsp_core::chain::{AbChain, Chain, Side};
use audivane_dsp_core::level::ab_level::AbLevel;

#[test]
fn fitted_speaker_keeps_playing_while_dry_side_is_selected() {
    let mut dry = spec();
    dry.config.speaker = None;
    let p = two_way();
    let pair = AbChain::new_with_speakers(
        dry.clone(),
        spec(),
        AbLevel::fixed(0.),
        None,
        None,
        None,
        Some(load(&p)),
    )
    .unwrap();
    let speaker = Chain::try_new_with_speaker(spec(), None, Some(load(&p))).unwrap();
    reference::check_flips(pair, Chain::new(dry), speaker, 128);
}

#[test]
fn two_fits_keep_independent_history_and_switch_without_allocation() {
    let a = fixture();
    let b = two_way();
    let mut spec_a = spec();
    let mut spec_b = spec();
    spec_a.config.speaker.as_mut().unwrap().woofer_db = -6.;
    spec_b.config.speaker.as_mut().unwrap().tweeter_db = -12.;
    let mut pair = AbChain::new_with_speakers(
        spec_a.clone(),
        spec_b.clone(),
        AbLevel::fixed(0.),
        None,
        None,
        Some(load(&a)),
        Some(load(&b)),
    )
    .unwrap();
    let mut out = [0; 514];
    super::no_alloc::arm();
    for side in [Side::A, Side::B, Side::A] {
        pair.select(side, 113);
        pair.process_f32(&[0.1; 514], &mut out);
    }
    pair.reset();
    let ops = super::no_alloc::disarm();
    assert_eq!(ops, 0);
    let reference = |spec, p| Chain::try_new_with_speaker(spec, None, Some(load(p))).unwrap();
    reference::check_flips(pair, reference(spec_a, &a), reference(spec_b, &b), 128);
}

#[test]
fn unheard_fit_fault_mutes_even_the_delayed_dry_side_until_reset() {
    let mut dry = spec();
    dry.config.speaker = None;
    let mut pair = AbChain::new_with_speakers(
        dry,
        spec(),
        AbLevel::fixed(0.),
        None,
        None,
        None,
        Some(load(&fixture())),
    )
    .unwrap();
    let mut input = [0.25; 1024];
    let mut out = [1; 1024];
    input[401] = f32::INFINITY;
    pair.process_f32(&input, &mut out);
    assert_eq!(pair.speaker_fault(), Some(super::Fault::NonfiniteInput));
    assert!(out[399] > 0);
    assert_eq!(out[400..], [0; 624]);

    input[401] = 0.25;
    pair.select(Side::B, 0);
    pair.process_f32(&input, &mut out);
    assert_eq!(out, [0; 1024]);
    pair.reset();
    pair.process_f32(&input, &mut out);
    assert_eq!(pair.speaker_fault(), None);
    assert_eq!(out[..256], [0; 256]);
    assert!(out[256] > 0);
}

#[test]
fn analytic_fit_match_includes_known_trim_in_preview_and_playback() {
    use audivane_dsp_core::level::{ab_level::AbOffset, loudness::Weighting};
    let a = spec();
    let mut b = spec();
    let s = b.config.speaker.as_mut().unwrap();
    s.trim_db = -12.;
    s.woofer_db = -12.;
    s.tweeter_db = -12.;
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        ..AbLevel::fixed(0.)
    };
    let preview = AbChain::estimate_gains(&a.config, &b.config, 48000, level).unwrap();
    let p = two_way();
    let pair = AbChain::new_with_speakers(a, b, level, None, None, Some(load(&p)), Some(load(&p)))
        .unwrap();
    assert!((preview.offset_db - 24.).abs() < 1e-6);
    assert!((pair.gains().offset_db - preview.offset_db).abs() < 1e-6);
}

#[test]
fn built_single_driver_match_counts_woofer_gain() {
    use audivane_dsp_core::level::{ab_level::AbOffset, loudness::Weighting};
    let mut b = spec();
    b.config.speaker.as_mut().unwrap().woofer_db = -12.;
    let level = AbLevel {
        offset: AbOffset::Analytic(Weighting::K),
        ..AbLevel::fixed(0.)
    };
    let preview = AbChain::estimate_gains_with_profiles(
        &spec().config,
        &b.config,
        48000,
        level,
        None,
        None,
        [true; 2],
    )
    .unwrap();
    assert!((preview.offset_db - 12.).abs() < 1e-6);
    let p = fixture();
    let pair =
        AbChain::new_with_speakers(spec(), b, level, None, None, Some(load(&p)), Some(load(&p)))
            .unwrap();
    assert!((pair.gains().offset_db - 12.).abs() < 1e-6);
}

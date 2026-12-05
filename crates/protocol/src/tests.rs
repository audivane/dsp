//! Crate-level tests for presets, rate ratios and the chain.

use super::*;

#[test]
fn preset_names_match_serde() {
    assert_eq!(FilterPreset::ALL.len(), NAMES.len());
    for &p in FilterPreset::ALL {
        let json = serde_json::to_value(p).unwrap();
        assert_eq!(json.as_str(), Some(p.name()));
        assert_eq!(FilterPreset::from_name(p.name()), Some(p));
        let back: FilterPreset = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }
    let mut names = NAMES.to_vec();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), NAMES.len(), "duplicate preset names");
}

#[test]
fn ratio_resolution() {
    let r = |t, rate| resolve_rate_ratio(t, rate);
    assert_eq!(
        r(RateTarget::MaxRate(768_000), 44_100),
        RateRatio::integer(16)
    );
    assert_eq!(
        r(RateTarget::MaxRate(384_000), 96_000),
        RateRatio::integer(4)
    );
    assert_eq!(
        r(RateTarget::MaxRate(705_600), 44_100),
        RateRatio::integer(16)
    );
    assert_eq!(
        r(RateTarget::MaxRate(768_000), 48_000),
        RateRatio::integer(16)
    );
    assert_eq!(
        r(RateTarget::MaxRateAny(768_000), 44_100),
        RateRatio::integer(16)
    );
    assert_eq!(r(RateTarget::Off, 48_000), RateRatio::ONE);
    assert_eq!(
        r(RateTarget::Rate(48_000), 44_100),
        RateRatio::new(160, 147)
    );
    assert_eq!(r(RateTarget::Rate(96_000), 192_000), RateRatio::new(1, 2));
    assert_eq!(r(RateTarget::Rate(176_400), 44_100), RateRatio::integer(4));
    assert_eq!(r(RateTarget::Rate(44_100), 44_100), RateRatio::ONE);
    let json = serde_json::to_string(&RateTarget::Rate(48_000)).unwrap();
    assert_eq!(json, r#"{"rate":48000}"#);
    let json = serde_json::to_string(&RateTarget::MaxRateAny(768_000)).unwrap();
    assert_eq!(json, r#"{"max_rate_any":768000}"#);
}

#[test]
fn high_output_rates_resolve_to_x32_and_x64() {
    let r = |t, rate| resolve_rate_ratio(t, rate);
    let cap = RateTarget::MaxRate(MAX_OUTPUT_RATE);
    assert_eq!(r(cap, 44_100), RateRatio::integer(64));
    assert_eq!(r(cap, 48_000), RateRatio::integer(64));
    assert_eq!(r(cap, 96_000), RateRatio::integer(32));
    assert_eq!(r(cap, 768_000), RateRatio::integer(4));
    assert_eq!(
        r(RateTarget::MaxRate(1_536_000), 44_100),
        RateRatio::integer(32)
    );
    assert_eq!(
        r(RateTarget::Rate(2_822_400), 44_100),
        RateRatio::integer(64)
    );
    assert_eq!(
        r(RateTarget::Rate(2_822_400), 48_000),
        RateRatio::new(294, 5)
    );
    for &rate in HIGH_OUTPUT_RATES {
        assert!(is_output_rate(rate) && rate <= MAX_OUTPUT_RATE);
        assert!(!ALLOWED_RATES.contains(&rate));
    }
    assert!(is_output_rate(44_100) && !is_output_rate(1_000_000));
    assert_eq!(
        HIGH_OUTPUT_RATES.iter().max(),
        Some(&MAX_OUTPUT_RATE),
        "the cap is the highest rate"
    );
}

#[test]
fn empty_chain_is_passthrough() {
    assert!(ChainConfig::neutral().is_passthrough());
    assert!(!ChainConfig::default().is_passthrough());
}

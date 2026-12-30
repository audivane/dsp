//! Builder tests against the real processor and output negotiation.

mod bypass;
mod codec;
mod follower_alignment;
pub(in crate::engine) mod harness;
mod recovery;
#[cfg(not(target_family = "wasm"))]
mod speaker;

#[test]
fn master_period_count_is_validated_and_reopens_the_driver() {
    use crate::engine::*;

    let original = harness::test_cfg();
    let mut edited = original.clone();
    let reopen =
        |cfg| diff_requires_reopen(&original, cfg, 48_000, None, RateRatio::ONE, None, false);
    assert!(!reopen(&original));
    assert_eq!(to_driver_config(&original).buffer_periods, 3);
    edited.alsa_periods = 2;
    validate_engine_config(&edited, &mut IrCache::new(), 48_000).unwrap();
    assert!(reopen(&edited));
    assert_eq!(to_driver_config(&edited).buffer_periods, 2);
    for periods in [0, 1, 4, u32::MAX] {
        edited.alsa_periods = periods;
        let err = validate_engine_config(&edited, &mut IrCache::new(), 48_000).unwrap_err();
        assert_eq!(err.code, RpcError::INVALID_PARAMS);
        assert!(err.message.contains("alsa_periods"));
    }
}

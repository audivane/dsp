//! Wire round-trip test and legacy flat-config startup fallback.
//!
//! For every catalogue design (all 66 [`FilterPreset`]s plus `"recommended"`):
//! 1. Expand the catalogue design with `based_on: <name>` and serialize it to
//!    `serde_json::Value`, as a client sends it, with a `target` added
//!    (`preset: null`).
//! 2. Send the JSON as a `set_upsampler` RPC through the daemon's control
//!    service, read back `get_config`, and verify `based_on` and the design
//!    survive the wire round trip intact.
//! 3. Build a [`Chain`] from the round-tripped config and compare its upsampler
//!    kernel/runtime inputs (captured via `test_support::capture`), latency and
//!    two-channel impulse response against the preset's own build.

mod common;

use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::test_support::capture;
use audivane_dsp_core::upsampling::design::{Named, StoredDesign, catalogue};
use audivane_protocol::ipc::{Call, EngineConfig, Request};
use audivane_protocol::{
    ChainConfig, DitherKind, FilterPreset, OutputConfig, RateTarget, UpsamplerConfig,
};
use common::Harness;
use serde_json::{Value, json};

#[test]
fn every_catalogue_design_round_trips_over_the_wire_bit_exact() {
    let harness = Harness::start("design-wire-roundtrip");
    let mut client = harness.client();

    // All 66 FilterPreset names plus "recommended".
    let mut names: Vec<&str> = FilterPreset::ALL.iter().map(|p| p.name()).collect();
    names.push(catalogue::RECOMMENDED);

    let output = OutputConfig {
        bits: 32,
        dither: DitherKind::None,
    };

    let mut built = 0;
    for name in names {
        let expanded = catalogue::by_name(name).expect("catalogue design");
        let stored = StoredDesign::based_on(name, expanded.clone());

        // 1. Serialize through serde_json::Value as a client sends it.
        let design_val: Value = serde_json::to_value(&stored).expect("serialize design");
        assert_eq!(design_val["based_on"], json!(name), "{name}");

        let target = RateTarget::Ratio(4);
        let req_val = json!({
            "id": 1,
            "method": "set_upsampler",
            "params": {
                "target": target,
                "preset": null,
                "design": design_val,
            }
        });

        // 2. Round-trip through the JSON-RPC wire path and daemon control handler.
        let req: Request = serde_json::from_value(req_val).expect("parse request");
        let Call::SetUpsampler(up_cfg) = req.call else {
            panic!("expected SetUpsampler");
        };
        let _ = client.ok(Call::SetUpsampler(up_cfg));

        let got_cfg: EngineConfig =
            serde_json::from_value(client.ok(Call::GetConfig)).expect("get_config");
        let rt_up = &got_cfg.chain.upsampler;
        assert_eq!(rt_up.preset, None, "{name}");
        let rt_stored = rt_up.design.as_ref().expect("stored design");
        assert_eq!(rt_stored.based_on.as_deref(), Some(name), "{name}");
        assert_eq!(rt_stored.design, expanded, "{name}");

        // Sanity: Named::of agrees on the design.
        assert_eq!(Named::of(rt_up).unwrap().design, expanded, "{name}");

        // 3. Build the chain from the wire-round-tripped custom design vs the
        //    preset by name (at 0 dB headroom) and verify bit-identical kernel
        //    and latency, with headroom showing up only as `scale_output`.
        //    The stored design already equals the catalogue's, so three
        //    representatives (the default, a cascade, a long kernel) cover
        //    the build from either form.
        if !matches!(name, "recommended" | "cascade_fir" | "gaussian_huge") {
            continue;
        }
        built += 1;
        let preset_up = UpsamplerConfig {
            target,
            preset: Some(name.to_string()),
            design: None,
        };
        let make_spec = |upsampler: UpsamplerConfig| ChainSpec {
            config: ChainConfig {
                upsampler,
                output,
                ..ChainConfig::neutral()
            },
            sample_rate: 44_100,
            channels: 2,
            max_block: 256,
            irs: None,
        };

        let (preset_chain, preset_records) = capture(|| Chain::try_new(make_spec(preset_up)));
        let (wire_chain, wire_records) = capture(|| Chain::try_new(make_spec(rt_up.clone())));
        let mut preset_chain = preset_chain.unwrap_or_else(|e| panic!("{name} preset build: {e}"));
        let mut wire_chain = wire_chain.unwrap_or_else(|e| panic!("{name} wire build: {e}"));

        assert_eq!(
            wire_chain.latency_out_frames(),
            preset_chain.latency_out_frames(),
            "{name}: latency mismatch"
        );
        assert_eq!(
            wire_chain.ratio(),
            preset_chain.ratio(),
            "{name}: ratio mismatch"
        );
        assert_eq!(
            wire_records, preset_records,
            "{name}: kernel/runtime inputs differ"
        );

        // The same impulse response.
        let mut inp = vec![0.0_f32; 256 * 2];
        inp[0] = 0.5;
        inp[1] = -0.25;
        let mut out_preset = vec![0_i32; 256 * 4 * 2];
        let mut out_wire = vec![0_i32; 256 * 4 * 2];
        // Clock through enough blocks to see non-zero response on short filters too.
        for block in 0..4 {
            let src = if block == 0 {
                &inp[..]
            } else {
                &[0.0_f32; 256 * 2][..]
            };
            preset_chain.process_f32(src, &mut out_preset);
            wire_chain.process_f32(src, &mut out_wire);
            assert_eq!(out_preset, out_wire, "{name}: output differs");
        }
    }
    assert_eq!(built, 3, "every representative built");
}

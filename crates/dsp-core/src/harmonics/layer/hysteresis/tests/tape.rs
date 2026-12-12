//! The bass EQ pair, the field offset and the runtime clamps (residual
//! `D`, path `Y` and `Q`; real signals never touch them), across the
//! tape presets and corners of the parameter space.
use super::super::*;
use super::support::Lone;

const OFFSET_AND_EQ: &str = "wide loop, offset -0.5, EQ 200 Hz 8 dB";

/// The tape presets and generic corners of the parameter space, with
/// and without the bass EQ and the field offset.
pub(super) fn configs() -> Vec<(String, HysteresisConfig)> {
    let mut out: Vec<(String, HysteresisConfig)> = ["tape_master", "tape_studio", "tape_vintage"]
        .iter()
        .map(|id| {
            let p = audivane_protocol::harmonics_preset(id).unwrap();
            let audivane_protocol::HarmonicsLayer::Hysteresis(l) = &p.layer else {
                panic!("{id} is a tape preset")
            };
            (id.to_string(), HysteresisConfig::from(l))
        })
        .collect();
    let plain = |saturation, width, target_h3_db, asymmetry, bass_eq| HysteresisConfig {
        saturation,
        width,
        target_h3_db,
        asymmetry,
        bass_eq,
        ..Default::default()
    };
    out.extend([
        (
            "symmetric master".into(),
            HysteresisConfig {
                asymmetry: 0.0,
                bass_eq: None,
                ..out[0].1.clone()
            },
        ),
        (
            OFFSET_AND_EQ.into(),
            plain(0.1, 0.5, -15.0, -0.5, Some((200.0, 8.0))),
        ),
        (
            "widest loop, EQ 50 Hz 12 dB".into(),
            plain(1.0, 1.0, -15.0, 0.0, Some((50.0, 12.0))),
        ),
        (
            "no loop, offset 1".into(),
            plain(0.0, 0.0, -20.0, 1.0, None),
        ),
    ]);
    out
}

#[test]
fn bound_holds_on_hold_and_jump_paths_with_offset_and_eq() {
    let (name, cfg) = configs()
        .into_iter()
        .find(|(name, _)| name == OFFSET_AND_EQ)
        .expect("offset and EQ corner");
    assert_hold_and_jump_bounds(&name, &cfg, 44_100.0, &[1.0], &[-1.0], &[20.0]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_hold_and_jump_bounds_across_tape_configs() {
    for (name, cfg) in configs() {
        for rate in [44_100.0, 192_000.0] {
            assert_hold_and_jump_bounds(
                &name,
                &cfg,
                rate,
                &[0.3, 0.7, 1.0],
                &[-1.0, 0.0, 1.0],
                &[20.0, 40.0, 100.0],
            );
        }
    }
}

fn assert_hold_and_jump_bounds(
    name: &str,
    cfg: &HysteresisConfig,
    rate: f64,
    plateaus: &[f64],
    targets: &[f64],
    frequencies: &[f64],
) {
    let mut st = Lone::try_new(cfg, rate, 1).unwrap();
    let bound = db_to_lin(st.peak_gain_db());
    // The ascending branch reaches the plateau, then holds for many bass
    // EQ time constants before jumping to its opposite rail.
    let ramp = (0.01 * rate) as usize;
    let hold = (0.1 * rate) as usize;
    for &x_star in plateaus {
        for &to in targets {
            st.reset();
            let mut buf: Vec<f64> = (0..ramp)
                .map(|i| -1.0 + (1.0 + x_star) * i as f64 / ramp as f64)
                .collect();
            buf.extend(std::iter::repeat_n(x_star, hold));
            buf.extend(std::iter::repeat_n(to, 2048));
            st.process(&mut [&mut buf]);
            assert!(
                buf.iter().all(|v| v.is_finite() && v.abs() <= bound),
                "{name} {rate}: ramp to {x_star}, hold, jump to {to}"
            );
        }
    }
    // Full-scale squares through the EQ'd bass put more stress on the
    // bound than sines do.
    for &hz in frequencies {
        let n = (0.2 * rate) as usize;
        st.reset();
        let mut buf: Vec<f64> = (0..n)
            .map(|i| (2.0 * PI * hz * i as f64 / rate).sin().signum())
            .collect();
        st.process(&mut [&mut buf]);
        assert!(
            buf.iter().all(|v| v.is_finite() && v.abs() <= bound),
            "{name} {rate}: {hz} Hz square"
        );
    }
}

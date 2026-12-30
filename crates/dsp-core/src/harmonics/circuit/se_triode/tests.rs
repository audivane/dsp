use super::*;
mod rectified_supply;

use audivane_protocol::LoadRef;
use audivane_protocol::circuit::{SE_TRIODE_CANCEL, SE_TRIODE_REFERENCE};

#[test]
fn operating_points_settle_where_the_values_say() {
    let load = Load::from_ref(&LoadRef::Archetype {
        id: "ported_2way_8".into(),
    })
    .unwrap();
    for c in [SE_TRIODE_REFERENCE, SE_TRIODE_CANCEL] {
        let a = Amp::new(&c, &load, 192_000.0).unwrap();
        eprintln!(
            "{:?}: out {:?} iq {:.2} mA driver {:.3} mA B+ {:.1}",
            c.driver.tube,
            a.out,
            a.vals.iq_power * 1e3,
            a.vals.iq_driver * 1e3,
            a.vals.bplus
        );
        assert!((a.out[O_VGK] - c.power.bias_v).abs() < 0.5, "{:?}", a.out);
        assert!((a.out[O_BPLUS] - a.vals.bplus).abs() < 0.5, "{:?}", a.out);
    }
}

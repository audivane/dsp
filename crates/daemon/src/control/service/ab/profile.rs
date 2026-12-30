//! Resolve a selected B profile before entering the mutation lock. A partial
//! patch must keep following A's file and its destination metadata.
use audivane_protocol::{ChainConfig, ipc::AbB};

pub(super) fn resolve(a: &ChainConfig, side: &mut AbB) -> Result<bool, String> {
    match side {
        AbB::Chain(chain) => {
            let Some(s) = chain.speaker.as_mut().filter(|s| s.enabled) else {
                return Ok(false);
            };
            crate::engine::speaker::resolve(s)?;
        }
        AbB::Patch(patch) => {
            let Some(raw) = patch.get_mut("speaker").filter(|v| !v.is_null()) else {
                return Ok(false);
            };
            let fields = raw
                .as_object_mut()
                .ok_or("ab.b.patch.speaker must be an object or null")?;
            fields.remove("compensated");
            // An inherited enable flag can turn on later without another B edit.
            // Only an explicitly bypassed path can skip provenance resolution.
            if !fields.contains_key("path")
                || fields.get("enabled").and_then(|v| v.as_bool()) == Some(false)
            {
                return Ok(false);
            }
            let mut s = crate::control::ab_side::materialize(a, side)?
                .speaker
                .ok_or("Missing speaker profile")?;
            crate::engine::speaker::resolve(&mut s)?;
            if let AbB::Patch(patch) = side {
                patch["speaker"]["compensated"] = s.compensated.into();
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::ab_side::materialize;
    use audivane_protocol::{CodecConfig, SpeakerConfig};
    use serde_json::json;

    #[test]
    fn b_inherits_the_actual_destination_and_can_override_or_remove_stages() {
        let mut a = ChainConfig::neutral();
        a.speaker = Some(SpeakerConfig {
            enabled: true,
            path: "a.json".into(),
            drive_db: -9.,
            trim_db: -6.,
            woofer_db: -3.0,
            tweeter_db: 0.0,
            compensated: true,
        });
        a.codec = Some(CodecConfig {
            kind: audivane_protocol::LiveCodec::Opus,
            enabled: true,
            kbps: 96,
        });
        let mut disabled = AbB::Patch(json!({"speaker":{"enabled":false,"path":"missing.json"}}));
        assert!(!resolve(&a, &mut disabled).unwrap());
        let mut b = AbB::Patch(
            json!({"speaker":{"drive_db":-12, "tweeter_db":2, "compensated":false},"codec":{"kbps":192}}),
        );
        assert!(!resolve(&a, &mut b).unwrap());
        let edited = materialize(&a, &b).unwrap();
        assert_eq!(edited.codec.unwrap().kbps, 192);
        let s = edited.speaker.unwrap();
        assert!(s.compensated);
        assert_eq!(s.drive_db, -12.);
        assert_eq!((s.woofer_db, s.tweeter_db), (-3., 2.));
        let off = materialize(&a, &AbB::Patch(json!({"codec":null,"speaker":null}))).unwrap();
        assert!(off.codec.is_none() && off.speaker.is_none());
        assert_eq!(a.codec.unwrap().kbps, 96);
    }
}

use super::*;
use audivane_protocol::ConvolutionConfig;
use audivane_protocol::ipc::{
    CalibrationConfig, CalibrationFollower, CalibrationRestore, FollowerConfig,
};

const MAIN: &str = "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}";
const SUB: &str = "{0.0.0.00000000}.{2222aaaa-2222-2222-2222-222222222222}";
const SUB2: &str = "{0.0.0.00000000}.{33333333-3333-3333-3333-333333333333}";
const OURS: &str = "{0.0.0.00000000}.{44444444-4444-4444-4444-444444444444}";
const GONE: &str = "{0.0.0.00000000}.{55555555-5555-5555-5555-555555555555}";

fn ep(id: &str, name: &str, ours: bool) -> RenderEndpoint {
    RenderEndpoint {
        id: id.into(),
        name: name.into(),
        ours,
    }
}

fn endpoints() -> Vec<RenderEndpoint> {
    vec![
        ep(MAIN, "Speakers (Main DAC)", false),
        ep(SUB, "Speakers (Sub DAC)", false),
        ep(SUB2, "Speakers (Twin)", false),
        ep(OURS, "Audivane DSP", true),
    ]
}

fn cfg(main: &str, followers: &[&str]) -> EngineConfig {
    let mut c: EngineConfig =
        serde_json::from_value(serde_json::json!({ "device": main })).unwrap();
    c.outputs.followers = followers.iter().map(|d| FollowerConfig::new(*d)).collect();
    c
}

fn devices(c: &EngineConfig) -> Vec<&str> {
    c.outputs
        .followers
        .iter()
        .map(|f| f.device.as_str())
        .collect()
}

fn part(device: &str) -> CalibrationFollower {
    CalibrationFollower {
        device: device.into(),
        manifest_device: Some(device.into()),
        item: ConvolutionConfig {
            name: None,
            enabled: true,
            gain_db: 0.0,
            ir_path: Default::default(),
            matrix: None,
            calibration: true,
            ir_lead: None,
        },
        trim_ms: 0.0,
        removed: None,
        follow_on_rejoin: false,
        manifest_gain_db: None,
        restore: CalibrationRestore::default(),
    }
}

#[test]
fn only_render_endpoint_ids_are_ids() {
    assert!(is_endpoint_id(MAIN));
    assert!(is_endpoint_id(&SUB.to_ascii_uppercase()));
    for not in [
        "Speakers (Main DAC)",
        "hw:CARD=USB,DEV=0",
        "{0.0.1.00000000}.{11111111-1111-1111-1111-111111111111}",
        "{0.0.0.0000000}.{11111111-1111-1111-1111-111111111111}",
        "{0.0.0.00000000}.{11111111-1111-1111-1111-11111111111}",
        "{0.0.0.00000000}.{11111111-1111-1111-1111-11111111111g}",
        "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}x",
        "",
    ] {
        assert!(!is_endpoint_id(not), "{not}");
    }
    assert!(same_id(SUB, &format!(" {} ", SUB.to_ascii_uppercase())));
    assert!(!same_id(SUB, SUB2));
}

#[test]
fn a_name_is_stored_as_its_id_and_the_main_is_bound_with_it() {
    let all = endpoints();
    let old = cfg("Speakers (Main DAC)", &[]);
    let mut next = cfg("Speakers (Main DAC)", &[" Speakers (Sub DAC) "]);
    let notes = select(&old, &mut next, &all).unwrap();
    assert_eq!(devices(&next), [SUB]);
    assert_eq!(next.device, MAIN);
    assert_eq!(notes.len(), 2, "{notes:?}");

    // An id in another case is stored as the endpoint's own spelling,
    // without a note.
    let mut next = cfg(MAIN, &[&SUB.to_ascii_uppercase()]);
    assert!(select(&old, &mut next, &all).unwrap().is_empty());
    assert_eq!(devices(&next), [SUB]);

    // No follower: the main output keeps its name.
    let mut next = cfg("Speakers (Main DAC)", &[]);
    select(&old, &mut next, &all).unwrap();
    assert_eq!(next.device, "Speakers (Main DAC)");
}

#[test]
fn aliases_of_the_main_output_are_refused() {
    let all = endpoints();
    let old = cfg("Speakers (Main DAC)", &[]);
    let upper = MAIN.to_ascii_uppercase();
    for follower in [MAIN, upper.as_str(), "Speakers (Main DAC)"] {
        let mut next = cfg("Speakers (Main DAC)", &[follower]);
        let e = select(&old, &mut next, &all).unwrap_err();
        assert!(e.contains("is the main output"), "{follower}: {e}");
    }
    // The main saved by id, the follower chosen by its name.
    let mut next = cfg(MAIN, &["Speakers (Main DAC)"]);
    let e = select(&cfg(MAIN, &[]), &mut next, &all).unwrap_err();
    assert!(e.contains("is the main output"), "{e}");
}

#[test]
fn one_endpoint_under_two_spellings_is_listed_twice() {
    let all = endpoints();
    let old = cfg(MAIN, &[]);
    let upper = SUB.to_ascii_uppercase();
    for pair in [
        ["Speakers (Sub DAC)", SUB],
        [SUB, upper.as_str()],
        ["Speakers (Sub DAC)", "Speakers (Sub DAC)"],
    ] {
        let mut next = cfg(MAIN, &pair);
        let e = select(&old, &mut next, &all).unwrap_err();
        assert!(e.contains("listed twice"), "{pair:?}: {e}");
    }
    // A saved follower and a new name for the same endpoint.
    let old = cfg(MAIN, &[SUB]);
    let mut next = cfg(MAIN, &[SUB, "Speakers (Sub DAC)"]);
    let e = select(&old, &mut next, &all).unwrap_err();
    assert!(e.contains("outputs.followers[1].device"), "{e}");
}

#[test]
fn our_inputs_and_unknown_or_ambiguous_names_are_refused() {
    let mut all = endpoints();
    let old = cfg(MAIN, &[]);
    for (device, says) in [
        ("Audivane DSP", "Audivane input"),
        (OURS, "Audivane input"),
        ("Speakers", "no active output"),
    ] {
        let mut next = cfg(MAIN, &[device]);
        let e = select(&old, &mut next, &all).unwrap_err();
        assert!(e.contains(says), "{device}: {e}");
    }
    all.push(ep(GONE, "Speakers (Twin)", false));
    let mut next = cfg(MAIN, &["Speakers (Twin)"]);
    let e = select(&old, &mut next, &all).unwrap_err();
    assert!(e.contains("more than one"), "{e}");
    // Either twin by id is fine.
    let mut next = cfg(MAIN, &[SUB2]);
    select(&old, &mut next, &all).unwrap();
    assert_eq!(devices(&next), [SUB2]);
    assert_eq!(
        resolve(&all, "Speakers (Twin)").unwrap_err(),
        "more than one output is named \"Speakers (Twin)\"; choose it by endpoint ID"
    );
}

#[test]
fn a_missing_id_stays_bound_and_a_recycled_name_never_moves_it() {
    // The sub is unplugged and another DAC now has its name.
    let all = vec![
        ep(MAIN, "Speakers (Main DAC)", false),
        ep(SUB2, "Speakers (Sub DAC)", false),
    ];
    let old = cfg(MAIN, &[SUB]);
    let mut next = cfg(MAIN, &[SUB]);
    assert!(select(&old, &mut next, &all).unwrap().is_empty());
    assert_eq!(devices(&next), [SUB]);

    // A new exact id that is not active now is kept (a restored
    // config waits for its DAC).
    let mut next = cfg(MAIN, &[SUB, GONE]);
    select(&old, &mut next, &all).unwrap();
    assert_eq!(devices(&next), [SUB, GONE]);
    let e = resolve(&all, GONE).unwrap_err();
    assert!(e.contains("not active"), "{e}");

    // The name now addresses the other DAC, as a second follower.
    let mut next = cfg(MAIN, &[SUB, "Speakers (Sub DAC)"]);
    select(&old, &mut next, &all).unwrap();
    assert_eq!(devices(&next), [SUB, SUB2]);
}

#[test]
fn calibration_parts_follow_their_follower_to_its_id() {
    let all = endpoints();
    let old = cfg(MAIN, &[]);
    let mut next = cfg(MAIN, &["Speakers (Sub DAC)"]);
    let mut gone = part("Speakers (Sub DAC)");
    gone.removed = Some(Default::default());
    next.calibration = Some(CalibrationConfig {
        path: Default::default(),
        label: "Room".into(),
        design_rate_hz: 48_000,
        enabled: true,
        notes: None,
        master: None,
        master_manifest_gain_db: None,
        followers: vec![part("Speakers (Sub DAC)"), gone],
    });
    select(&old, &mut next, &all).unwrap();
    let parts = &next.calibration.unwrap().followers;
    assert_eq!(parts[0].device, SUB);
    assert_eq!(
        parts[0].manifest_device.as_deref(),
        Some("Speakers (Sub DAC)")
    );
    // A removed part keeps the binding it was removed with.
    assert_eq!(parts[1].device, "Speakers (Sub DAC)");
}

#[test]
fn manifest_names_bind_to_ids_and_unresolved_parts_say_why() {
    let all = endpoints();
    let mut parts = vec![part("Speakers (Sub DAC)"), part(&SUB2.to_ascii_uppercase())];
    bind_manifest(&mut parts, &all).unwrap();
    assert_eq!(parts[0].device, SUB);
    assert_eq!(parts[1].device, SUB2);
    assert_eq!(
        parts[0].manifest_device.as_deref(),
        Some("Speakers (Sub DAC)")
    );
    assert_eq!(unbound_part(&parts, Some(all.as_slice())), None);

    let e = bind_manifest(&mut [part("Audivane DSP")], &all).unwrap_err();
    assert!(e.contains("Audivane input"), "{e}");

    // A name that resolves to nothing is left for slot matching, then
    // reported if still unbound.
    let mut parts = vec![part("Speakers (Gone)")];
    bind_manifest(&mut parts, &all).unwrap();
    assert_eq!(parts[0].device, "Speakers (Gone)");
    let e = unbound_part(&parts, Some(all.as_slice())).unwrap();
    assert!(e.contains("no active output"), "{e}");
    let e = unbound_part(&parts, None).unwrap();
    assert!(e.contains("cannot be listed"), "{e}");

    let mut twins = all.clone();
    twins.push(ep(GONE, "Speakers (Twin)", false));
    let mut parts = vec![part("Speakers (Twin)")];
    bind_manifest(&mut parts, &twins).unwrap();
    let e = unbound_part(&parts, Some(twins.as_slice())).unwrap();
    assert!(e.contains("more than one"), "{e}");

    // A removed part is not installed: its name is not reported.
    let mut removed = part("Speakers (Gone)");
    removed.removed = Some(Default::default());
    assert_eq!(unbound_part(&[removed], Some(all.as_slice())), None);
}

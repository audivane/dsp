use super::*;

fn reserve(measurer: &Measurer, client: &str) -> String {
    let Outcome::Reserved {
        run_id,
        expires_in_ms,
    } = measurer.reserve(Some(client.into()), None)
    else {
        panic!("expected a reservation");
    };
    assert_eq!(expires_in_ms, 15_000);
    run_id
}

#[test]
fn reserve_nonce_replays_the_live_id_without_extending_it() {
    let measurer = Measurer::new("one".into());
    let request =
        |label: &str, nonce: &str| measurer.reserve(Some(label.into()), Some(nonce.into()));
    let Outcome::Reserved { run_id: first, .. } = request("roomcal", "token") else {
        panic!("expected the first reservation");
    };
    let expires = Instant::now() + Duration::from_secs(7);
    measurer.registry().reservation.as_mut().unwrap().expires = expires;
    let Outcome::Reserved {
        run_id,
        expires_in_ms,
    } = request("roomcal", "token")
    else {
        panic!("expected the live reservation on retry");
    };
    assert_eq!(run_id, first);
    assert!(expires_in_ms <= 7_000);
    assert_eq!(
        measurer.registry().reservation.as_ref().unwrap().expires,
        expires
    );
    for attempt in [
        request("other", "token"),
        request("roomcal", "different"),
        measurer.reserve(Some("roomcal".into()), None),
    ] {
        assert!(matches!(
            attempt,
            Outcome::Error {
                code: Code::Busy,
                ..
            }
        ));
    }
    measurer.registry().reservation.as_mut().unwrap().expires = Instant::now();
    let Outcome::Reserved { run_id: next, .. } = request("roomcal", "token") else {
        panic!("expected a new reservation after expiry");
    };
    assert_ne!(next, first);
}

#[test]
fn nonce_stop_revokes_only_the_live_matching_reservation() {
    let measurer = Measurer::new("one".into());
    let reserve = || measurer.reserve(Some("roomcal".into()), Some("token".into()));
    let Outcome::Reserved { run_id, .. } = reserve() else {
        panic!("expected a reservation");
    };
    assert!(matches!(
        measurer.stop_nonce("roomcal", ""),
        Outcome::Error {
            code: Code::InvalidParams,
            ..
        }
    ));
    for (client, nonce) in [("other", "token"), ("roomcal", "other")] {
        assert!(matches!(
            measurer.stop_nonce(client, nonce),
            Outcome::Error {
                code: Code::UnknownId,
                reason: None,
                status: None,
                ..
            }
        ));
    }
    assert!(matches!(
        measurer.stop_nonce("roomcal", "token"),
        Outcome::CancelledBeforeStart { status }
            if status.run_id.as_deref() == Some(run_id.as_str())
                && status.output_ended == Some(true)
    ));
    assert!(matches!(
        measurer.stop_nonce("roomcal", "token"),
        Outcome::Error {
            code: Code::UnknownId,
            ..
        }
    ));
    assert!(matches!(reserve(), Outcome::Reserved { .. }));
    measurer.registry().reservation.as_mut().unwrap().expires = Instant::now();
    assert!(matches!(
        measurer.stop_nonce("roomcal", "token"),
        Outcome::Error {
            code: Code::UnknownId,
            ..
        }
    ));
}

#[test]
fn nonce_stop_leaves_a_claimed_run_alone() {
    let measurer = Measurer::new("one".into());
    assert!(matches!(
        measurer.reserve(Some("roomcal".into()), Some("token".into())),
        Outcome::Reserved { .. }
    ));
    let active = {
        let mut registry = measurer.registry();
        let mut status = registry.reservation.take().unwrap().status;
        status.state = MeasureState::Playing;
        let active = Arc::new(RunState::new(status));
        registry.active = Some(Arc::clone(&active));
        active
    };
    let reply = measurer.stop_nonce("roomcal", "token");
    let stopped = active.stop.load(Ordering::Acquire);
    active.finish(MeasureState::Done, None);
    assert!(matches!(
        reply,
        Outcome::Error {
            code: Code::UnknownId,
            ..
        }
    ));
    assert!(!stopped);
}

#[test]
fn stop_before_play_revokes_only_its_own_reservation() {
    let measurer = Measurer::new("one".into());
    let id = reserve(&measurer, "roomcal");
    assert!(matches!(
        measurer.reserve(None, None),
        Outcome::Error { code: Code::Busy, status: Some(status), .. }
            if status.run_id.as_deref() == Some(id.as_str()) && status.client.as_deref() == Some("roomcal")
    ));
    assert!(matches!(
        measurer.stop_id(&id),
        Outcome::CancelledBeforeStart { .. }
    ));
    let next = reserve(&measurer, "other");
    assert_ne!(id, next);
    assert!(matches!(
        measurer.stop_id(&id),
        Outcome::AlreadyEnded { status } if status.result == Some(MeasureResult::Cancelled)
    ));
    let registry = measurer.registry();
    assert!(!registry.matches_reservation(&id));
    assert!(registry.matches_reservation(&next));
}

#[test]
fn expiry_is_retained_without_allowing_an_old_run_to_start() {
    let measurer = Measurer::new("one".into());
    let expired = reserve(&measurer, "roomcal");
    measurer
        .inner
        .lock()
        .unwrap()
        .reservation
        .as_mut()
        .unwrap()
        .expires = Instant::now();
    let registry = measurer.registry();
    assert!(!registry.matches_reservation(&expired));
    assert_eq!(
        registry.known(&expired).unwrap().error_code,
        Some(Code::ReservationExpired)
    );
    drop(registry);
    for _ in 0..HISTORY {
        let id = reserve(&measurer, "cal");
        measurer.stop_id(&id);
    }
    assert!(matches!(
        measurer.stop_id(&expired),
        Outcome::Error {
            code: Code::UnknownId,
            reason: Some(Reason::Evicted),
            ..
        }
    ));
    let restarted = Measurer::new("two".into());
    let new = reserve(&restarted, "cal");
    assert_ne!(expired, new);
    assert!(matches!(
        restarted.stop_id(&expired),
        Outcome::Error {
            code: Code::UnknownId,
            reason: Some(Reason::NeverIssued),
            ..
        }
    ));
    assert!(restarted.registry().matches_reservation(&new));
    for id in ["two-0", "two-01", "two-+1", "two-2"] {
        assert!(matches!(
            restarted.stop_id(id),
            Outcome::Error {
                code: Code::UnknownId,
                reason: Some(Reason::NeverIssued),
                ..
            }
        ));
    }
}

#[test]
fn concurrent_stops_keep_the_selected_run_through_handoff() {
    let measurer = Measurer::new("daemon".into());
    let (id, state) = {
        let mut registry = measurer.registry();
        let mut status = registry.new_status(&measurer.instance, None);
        status.state = MeasureState::Preparing;
        let id = status.run_id.clone().unwrap();
        let state = Arc::new(RunState::new(status));
        registry.active = Some(Arc::clone(&state));
        (id, state)
    };
    std::thread::scope(|scope| {
        let stop_a = scope.spawn(|| measurer.stop_id(&id));
        let stop_b = scope.spawn(|| measurer.stop_id(&id));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.stop.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "no stop attempted");
            std::thread::yield_now();
        }
        assert!(matches!(
            measurer.reserve(None, None),
            Outcome::Error {
                code: Code::Busy,
                ..
            }
        ));
        state.finish(MeasureState::Stopped, None);
        let next = reserve(&measurer, "other");
        for result in [stop_a.join().unwrap(), stop_b.join().unwrap()] {
            let status = match result {
                Outcome::Stopped { status } | Outcome::AlreadyEnded { status } => status,
                other => panic!("unexpected result {other:?}"),
            };
            assert_eq!(status.run_id.as_deref(), Some(id.as_str()));
            assert_eq!(status.output_ended, Some(true));
        }
        assert!(measurer.registry().matches_reservation(&next));
    });
}

#[test]
fn a_terminal_fault_with_unconfirmed_drain_does_not_acknowledge_stop() {
    let state = RunState::new(MeasureStatus {
        output_ended: Some(false),
        ..MeasureStatus::default()
    });
    state.fail(RunFailure::new(Code::DeviceLost, "lost"));
    assert!(matches!(state.stop(), Outcome::Error {
        code: Code::StopUnconfirmed,
        status: Some(status),
        ..
    } if status.error_code == Some(Code::DeviceLost) && status.output_ended == Some(false)));
}

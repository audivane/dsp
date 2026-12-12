use super::*;

#[test]
fn harmonics_fit_worker_guards_the_source_and_installs_its_result() {
    assert_harmonics_fit_transaction(false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_harmonics_fit_worker_returns_a_real_settled_fit() {
    assert_harmonics_fit_transaction(true);
}

fn assert_harmonics_fit_transaction(run_fitter: bool) {
    use audivane_protocol::ipc::HarmonicsFitStatus;
    use audivane_protocol::{HarmonicsDeviceKind, LoadRef, harmonics_system};

    let (service, engine) = service();
    let mut wiring = harmonics_system("tube_output_stage").unwrap().to_config();
    let device_id = "line_stage";
    crate::harmonics_test_wiring::load(&mut wiring).impedance = LoadRef::Resistor { ohm: 75_000.0 };
    let previous = wiring.clone();
    service
        .dispatch(Call::SetHarmonics(Some(previous.clone())))
        .unwrap();

    let reply = |call| -> serde_json::Value {
        let Dispatch::Value(value) = service.dispatch(call).unwrap() else {
            unreachable!()
        };
        value
    };
    let sources = reply(Call::HarmonicsFitSources {
        config: previous.clone(),
    });
    let start = || {
        reply(Call::HarmonicsFitStart {
            config: previous.clone(),
            device_id: device_id.into(),
        })
        .as_str()
        .unwrap()
        .to_string()
    };
    let cancelled = start();
    assert_eq!(
        reply(Call::HarmonicsFitCancel {
            job: cancelled.clone(),
        }),
        serde_json::Value::Null
    );
    let superseded = start();
    let job = start();
    for old in [cancelled, superseded] {
        let status = reply(Call::HarmonicsFitPoll { job: old.clone() });
        assert!(matches!(
            serde_json::from_value::<HarmonicsFitStatus>(status).unwrap(),
            HarmonicsFitStatus::Failed { message } if message.contains("cancelled")
        ));
        assert_eq!(
            service
                .dispatch(Call::HarmonicsFitApply { job: old })
                .unwrap_err()
                .code,
            RpcError::BAD_STATE
        );
    }

    if !run_fitter {
        let mut completed = previous
            .devices
            .iter()
            .find_map(|device| match &device.kind {
                HarmonicsDeviceKind::Amplifier(amp) if device.id == device_id => {
                    amp.approximation.clone()
                }
                _ => None,
            })
            .expect("stock line-stage approximation");
        completed.circuit_fit.as_mut().unwrap().source_hash =
            sources[device_id].as_str().unwrap().to_string();
        service.complete_harmonics_fit_for_test(&job, completed);
    }

    crate::harmonics_test_wiring::load(&mut wiring).impedance = LoadRef::Resistor { ohm: 47_000.0 };
    service
        .dispatch(Call::SetHarmonics(Some(wiring.clone())))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let fitted = loop {
        let status = reply(Call::HarmonicsFitPoll { job: job.clone() });
        match serde_json::from_value::<HarmonicsFitStatus>(status).unwrap() {
            HarmonicsFitStatus::Complete {
                approximation,
                residuals,
            } => {
                assert!(residuals.response_db.is_finite());
                break *approximation;
            }
            HarmonicsFitStatus::Failed { message } => panic!("{message}"),
            HarmonicsFitStatus::Running { .. } => {
                assert!(std::time::Instant::now() < deadline, "fit worker timed out");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    };
    let calibration = fitted.circuit_fit.as_ref().unwrap();
    assert_eq!(
        calibration.source_hash,
        sources[device_id].as_str().unwrap()
    );
    assert!(calibration.accuracy.as_ref().unwrap().settled);
    let rejected = service
        .dispatch(Call::HarmonicsFitApply { job: job.clone() })
        .unwrap_err();
    assert_eq!(rejected.code, RpcError::BAD_STATE);
    assert_eq!(service.config().chain.harmonics, Some(wiring));

    service
        .dispatch(Call::SetHarmonics(Some(previous.clone())))
        .unwrap();
    assert_eq!(
        reply(Call::HarmonicsFitApply { job }),
        serde_json::Value::Null
    );
    let applied = engine
        .config
        .lock()
        .unwrap()
        .chain
        .harmonics
        .clone()
        .unwrap();
    let mut expected = previous;
    let HarmonicsDeviceKind::Amplifier(amp) = &mut expected
        .devices
        .iter_mut()
        .find(|device| device.id == device_id)
        .unwrap()
        .kind
    else {
        unreachable!()
    };
    amp.approximation = Some(fitted);
    assert_eq!(applied, expected);
}

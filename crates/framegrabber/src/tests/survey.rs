use super::*;

#[test]
fn the_survey_reads_before_any_settings_change_and_open_uses_the_same_board() {
    let fake = Fake::new(&SERIALS);
    set_up_cameras(&fake, &[0, 1]);
    let request = request();
    let (board, inventory) = Driver::new(fake.clone()).survey().unwrap();
    assert_eq!(inventory.cameras.len(), SERIALS.len());
    assert_eq!(inventory.front_reference_high, Ok(true));
    for camera in inventory.cameras {
        let state = camera.state.unwrap();
        assert_eq!(state.transfer_clock_hz, Ok(1_000_000_000));
        assert_eq!(state.settings.pixel_format.as_deref(), Ok("Mono10"));
    }
    let before = fake.state().calls.clone();
    assert!(!before.iter().any(|call| call.starts_with("write ")));

    let (cameras, opened) = Driver::<Fake>::configure(board, &request).unwrap();
    assert_eq!(fake.get(1, p::WIDTH), Some(1280));
    cameras.close().unwrap();
    assert!(fake.is_given_back());
    let calls = fake.state().calls.clone();
    let operations: Vec<_> = calls
        .iter()
        .filter_map(|call| {
            let operation = call.split_whitespace().next()?;
            matches!(operation, "front" | "open" | "close").then_some(operation)
        })
        .collect();
    assert_eq!(operations, ["front", "open", "close"]);

    let direct = Fake::new(&SERIALS);
    set_up_cameras(&direct, &[0, 1]);
    let (cameras, expected) = open(&direct).unwrap();
    cameras.close().unwrap();
    assert_eq!(opened, expected);
}

#[test]
fn a_declined_survey_reports_every_grounding_and_release_failure() {
    // Two generators, two front outputs and the final board release.
    for failed in 0..=5 {
        let fake = Fake::new(&SERIALS);
        let (board, _) = Driver::new(fake.clone()).survey().unwrap();
        let before = fake.state().calls.len();
        if failed < 5 {
            fake.state().trouble = Some((before + failed, Trouble::Error));
        }
        let report = Driver::<Fake>::close_survey(board);
        assert_eq!(fake.state().calls.len(), before + 5);
        assert_eq!(report.triggers_stopped.is_err(), failed < 3);
        assert_eq!(report.acknowledgement_low.is_err(), failed == 3);
        assert_eq!(report.released.is_err(), failed == 4);
        assert!(fake.is_given_back());
    }
}

#[test]
fn a_survey_never_treats_an_unverified_bank_as_safe() {
    for unreadable in [true, false] {
        let fake = Fake::new(&SERIALS);
        if unreadable {
            fake.state().trouble = Some((0, Trouble::Error));
        } else {
            fake.state().bank.outputs = "in";
        }
        let Err(failure) = Driver::new(fake.clone()).survey() else {
            panic!("a survey succeeded without a verified bank");
        };
        let report = failure.released.unwrap();
        assert!(report.triggers_stopped.is_err() && report.acknowledgement_low.is_err());
        assert_eq!(report.released, Ok(()));
        assert!(fake.is_given_back());
    }
}

#[test]
fn a_failed_configuration_releases_the_surveyed_board() {
    let fake = Fake::new(&SERIALS);
    let (board, inventory) = Driver::new(fake.clone()).survey().unwrap();
    assert_eq!(inventory.front_reference_high, Ok(true));
    fake.put(0, p::FRONT_INPUTS, 0);
    let failure = error(Driver::<Fake>::configure(board, &request()));
    let report = failure.released.unwrap();
    assert!(report.outputs_are_safe() && report.released.is_ok());
    assert!(fake.is_given_back());
}

#[test]
fn the_survey_finds_the_actual_board_and_cameras_but_cannot_apply_a_mismatch() {
    for wrong_board in [true, false] {
        let fake = Fake::new(&SERIALS);
        let mut request = request();
        if wrong_board {
            request.hardware.board_serial = "other".into();
        } else {
            request.cameras.get_mut(&Camera1).unwrap().hardware_id = "missing".into();
        }
        let (board, inventory) = Driver::new(fake.clone()).survey().unwrap();
        assert_eq!(fake.state().calls[1], "open parallel None []");
        assert_eq!(inventory.board.serial, "00ab12");
        let mut found: Vec<_> = inventory
            .cameras
            .iter()
            .map(|camera| camera.serial.as_str())
            .collect();
        found.sort_unstable();
        assert_eq!(found, [SERIALS[1], SERIALS[0]]);

        let failure = error(Driver::<Fake>::configure(board, &request));
        if wrong_board {
            assert!(
                failure
                    .error
                    .to_string()
                    .contains("expected frame grabber other")
            );
        } else {
            assert_eq!(
                failure.error,
                CameraError::CamerasMissing {
                    missing: vec!["missing".into()]
                }
            );
        }
        assert!(failure.released.unwrap().outputs_are_safe());
        assert!(fake.is_given_back());
        let calls = &fake.state().calls;
        assert!(!calls.iter().any(|call| call.contains("TriggerSelector")));
    }
}

#[test]
fn only_the_requested_cameras_are_configured_after_full_discovery() {
    let fake = Fake::new(&SERIALS);
    let mut request = request();
    request.cameras.remove(&Camera2).unwrap();
    let (board, inventory) = Driver::new(fake.clone()).survey().unwrap();
    assert_eq!(inventory.cameras.len(), 2);
    let (cameras, opened) = Driver::<Fake>::configure(board, &request).unwrap();
    assert_eq!(opened.cameras.len(), 1);
    assert_eq!(opened.cameras[&Camera1].serial, SERIALS[0]);
    assert!(fake.get(1, p::WIDTH).is_none());
    cameras.close().unwrap();
    assert!(fake.is_given_back());
}

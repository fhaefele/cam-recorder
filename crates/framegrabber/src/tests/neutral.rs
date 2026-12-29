use super::*;

const DESCRIPTION: &[u8] = br#"<RegisterDescription xmlns="urn:synthetic">
    <Enumeration Name="PixelFormat"><EnumEntry Name="Mono12"/></Enumeration>
    <Enumeration Name="BinningSelector">
        <EnumEntry Name="Region1"/><EnumEntry Name="Sensor"/>
    </Enumeration>
    <Integer Name="BinningHorizontal"/><Integer Name="BinningVertical"/>
    <Integer Name="DigitalShift"/>
    <Enumeration Name="LUTSelector"><EnumEntry Name="Luminance"/></Enumeration>
    <Boolean Name="LUTEnable"/>
    <Float Name="TriggerDelay"/>
</RegisterDescription>"#;

fn inherited() -> Fake {
    let fake = Fake::new(&SERIALS);
    fake.state().xml.insert(0, DESCRIPTION.to_vec());
    for (stage, horizontal, vertical) in [("Region1", 1, 3), ("Sensor", 2, 1)] {
        fake.put(0, p::BINNING_SELECTOR, stage.into());
        fake.put(0, p::BINNING_HORIZONTAL, horizontal);
        fake.put(0, p::BINNING_VERTICAL, vertical);
    }
    fake.put(0, p::DIGITAL_SHIFT, 2);
    fake.put(0, p::LUT_SELECTOR, "Luminance".into());
    fake.put(0, p::LUT_ENABLE, true);
    fake.put(0, p::TRIGGER_SELECTOR, "FrameStart".into());
    fake.put(0, p::TRIGGER_DELAY, 17.0);
    fake.put(0, p::TRIGGER_SELECTOR, "AcquisitionStart".into());
    fake.put(0, p::TRIGGER_DELAY, 31.0);
    fake
}

fn related(call: &str) -> bool {
    ["Binning", "DigitalShift", "LUT", "TriggerDelay"]
        .iter()
        .any(|feature| call.contains(feature))
}

#[test]
fn setup_checks_both_stages_and_only_changes_inherited_processing_on_supported_cameras() {
    let fake = inherited();
    let (board, _) = Driver::new(fake.clone()).survey().unwrap();
    assert!(
        !fake
            .state()
            .calls
            .iter()
            .any(|call| call.starts_with("write "))
    );
    let (cameras, opened) = Driver::<Fake>::configure(board, &request()).unwrap();
    let calls = fake.state().calls.clone();
    let position = |name: &str| calls.iter().position(|call| call == name).unwrap();
    assert!(position("write 0 BinningVertical 1") < position("write 0 Width 1024"));
    assert!(position("write 0 BinningHorizontal 1") < position("write 0 Width 1024"));
    assert!(position("write 0 TriggerSelector FrameStart") < position("write 0 TriggerDelay 0"));
    assert!(position("write 0 TriggerSource CxpTrigger0") < position("write 0 TriggerDelay 0"));
    let changes: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("write ") && related(call))
        .map(String::as_str)
        .collect();
    assert_eq!(
        changes,
        [
            "write 0 BinningSelector Region1",
            "write 0 BinningVertical 1",
            "write 0 BinningSelector Sensor",
            "write 0 BinningHorizontal 1",
            "write 0 LUTEnable false",
            "write 0 DigitalShift 0",
            "write 0 TriggerDelay 0",
            "write 0 BinningSelector Region1",
            "write 0 BinningSelector Sensor",
        ]
    );
    assert_eq!(fake.get(0, p::TRIGGER_DELAY), Some(0.0));
    assert_eq!(fake.get(0, p::DIGITAL_SHIFT), Some(0));
    assert_eq!(fake.get(0, p::LUT_ENABLE), Some(false));
    cameras.close().unwrap();
    assert!(fake.is_given_back());
    fake.put(0, p::TRIGGER_SELECTOR, "AcquisitionStart".into());
    assert_eq!(fake.get(0, p::TRIGGER_DELAY), Some(31.0));

    // A replacement process (including recovery) opens directly, without
    // the initial survey. It must do the same preparation.
    let replacement = inherited();
    let (cameras, reopened) = open(&replacement).unwrap();
    assert_eq!(reopened, opened);
    let writes = replacement.state().calls.clone();
    assert_eq!(
        writes
            .iter()
            .filter(|call| call.starts_with("write ") && related(call))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        changes
    );
    cameras.close().unwrap();
}

#[test]
fn an_unknown_binning_stage_stops_setup_before_camera_writes() {
    let fake = inherited();
    fake.put(0, p::BINNING_SELECTOR, "Unknown".into());
    let failure = error(open(&fake));
    assert!(failure.error.to_string().contains("BinningSelector"));
    assert!(failure.released.unwrap().outputs_are_safe());
    assert!(
        !fake
            .state()
            .calls
            .iter()
            .any(|call| call.contains("TriggerSelector") || call.starts_with("write 0 Binning"))
    );
}

#[test]
fn both_passes_restore_the_original_stage_even_if_the_other_stage_fails() {
    for original in ["Region1", "Sensor"] {
        let start = || {
            let fake = inherited();
            fake.put(0, p::BINNING_SELECTOR, original.into());
            fake
        };
        let reference = start();
        let cameras = cameras(&reference);
        let calls = reference.state().calls.clone();
        assert_eq!(
            reference.get(0, p::BINNING_SELECTOR).as_deref(),
            Some(original)
        );
        cameras.close().unwrap();
        let restore = format!("write 0 BinningSelector {original}");
        let mut passes = 0;
        for (index, call) in calls.iter().enumerate() {
            if call != &restore {
                continue;
            }
            passes += 1;
            // Last axis read on the other stage before its selector is restored.
            let axis = calls[..index]
                .iter()
                .rposition(|call| call == "read 0 BinningVertical")
                .unwrap();
            let fake = start();
            fake.state().trouble = Some((axis, Trouble::Error));
            let failure = error(open(&fake));
            assert!(failure.error.to_string().contains("BinningVertical"));
            assert!(failure.released.unwrap().outputs_are_safe());
            assert_eq!(fake.get(0, p::BINNING_SELECTOR).as_deref(), Some(original));

            let fake = start();
            fake.state().trouble = Some((index, Trouble::OtherValue));
            let failure = error(open(&fake));
            assert!(failure.error.to_string().contains("BinningSelector"));
            assert!(failure.released.unwrap().outputs_are_safe());
        }
        assert_eq!(passes, 2);
    }
}

#[test]
fn unreadable_features_rejected_writes_and_drift_before_the_final_check_abort_setup() {
    let reference = inherited();
    let (cameras, _) = open(&reference).unwrap();
    let calls = reference.state().calls.clone();
    cameras.close().unwrap();
    let final_pass = calls
        .iter()
        .position(|call| call == "read 0 TriggerSelector")
        .unwrap();
    for (index, call) in calls.iter().enumerate().filter(|(_, call)| related(call)) {
        for trouble in [Trouble::Error, Trouble::OtherValue] {
            // A different initial value simply needs correction.
            if index < final_pass && call.starts_with("read ") && trouble == Trouble::OtherValue {
                continue;
            }
            let fake = inherited();
            fake.state().trouble = Some((index, trouble));
            let failure = error(open(&fake));
            let field = call.split_whitespace().nth(2).unwrap();
            let message = failure.error.to_string();
            assert!(
                message.contains(field) && message.contains("camera1"),
                "{call}: {message}"
            );
            assert!(failure.released.unwrap().outputs_are_safe());
            assert!(fake.is_given_back(), "{call}");
        }
    }
}

#[test]
fn a_missing_or_incomplete_description_does_not_establish_that_controls_are_absent() {
    for xml in [
        None,
        Some(b"<bad>".as_slice()),
        Some(
            br#"<RegisterDescription>
        <Enumeration Name="PixelFormat"/><Enumeration Name="BinningSelector"/>
        </RegisterDescription>"#
                .as_slice(),
        ),
    ] {
        let fake = inherited();
        fake.state().xml.remove(&0);
        if let Some(xml) = xml {
            fake.state().xml.insert(0, xml.to_vec());
        }
        let failure = error(open(&fake));
        assert!(failure.released.unwrap().outputs_are_safe());
        assert!(fake.is_given_back());
        assert!(
            !fake
                .state()
                .calls
                .iter()
                .any(|call| call.contains("TriggerSelector"))
        );
    }
}

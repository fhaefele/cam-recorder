mod common;

use cam_recorder_events::{
    AcknowledgementRoute, Decision, Decoded, EventBody, EventId, Fault, FaultEvidence, LogReader,
    RejectionReason, RequestRoute, SessionEnd, SkippedFrameTriggers, StopReason,
};
use common::{SESSION, event, events, records};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn every_event_is_written_with_the_keys_and_values_it_was_read_with() {
    let examples = format!("{SESSION}{}\n", common::RESTART);
    let events = events(&examples);
    for (line, event) in examples.lines().zip(&events) {
        let written = event.to_json();
        assert_eq!(
            serde_json::from_str::<Value>(&written).unwrap(),
            serde_json::from_str::<Value>(line).unwrap()
        );
        // A parser hides a repeated key, but it also makes the line longer.
        assert_eq!(written.len(), line.len(), "{written}");
        assert!(written.is_ascii());
    }
    let seen: BTreeSet<_> = events.iter().map(|event| event.body.name()).collect();
    assert_eq!(seen, EventBody::NAMES.iter().copied().collect());
}

#[test]
fn an_event_of_a_segment_keeps_the_revision_of_its_acceptance() {
    let mut late = event("writer-complete");
    late.configuration_revision = 9;
    late.acquisition_index = 3.try_into().unwrap();
    let written: Value = serde_json::from_str(&late.to_json()).unwrap();
    assert_eq!(written["configuration_revision"], 0);
    assert_eq!(written["capture_acquisition_index"], 1);
    assert_eq!(written["acquisition_index"], 3);
}

#[test]
fn a_rejected_request_repeats_the_decision_as_its_reason() {
    let mut rejected = event("request");
    let EventBody::Request(request) = &mut rejected.body else {
        unreachable!()
    };
    request.decision = Decision::Rejected {
        reason: RejectionReason::ShuttingDown,
        limit: None,
        error: None,
    };
    let written: Value = serde_json::from_str(&rejected.to_json()).unwrap();
    assert_eq!(written["decision"], "shutting-down");
    assert_eq!(written["rejection_reason"], "shutting-down");
    assert_eq!(written["event_id"], "");
    assert_eq!(written["boundary_committed_ns"], Value::Null);
    assert_eq!(written["configuration_revision"], 0);
    assert_eq!(written.get("capture_acquisition_index"), None);
}

#[test]
fn a_request_leaves_out_only_the_route_that_was_announced() {
    let EventBody::AcknowledgementStartup(route) = event("acknowledgement-startup").body else {
        unreachable!()
    };
    let other = AcknowledgementRoute {
        validated: false,
        ..route.clone()
    };
    let decide = RequestRoute::new;
    assert_eq!(
        decide(Some(&route), Some(route.clone())),
        RequestRoute::AsAnnounced
    );
    assert_eq!(
        decide(Some(&route), Some(other.clone())),
        RequestRoute::Changed(Some(other))
    );
    assert_eq!(decide(Some(&route), None), RequestRoute::Changed(None));
    assert_eq!(decide(None, None), RequestRoute::Changed(None));
}

#[test]
fn a_word_of_a_later_version_does_not_cost_the_event() {
    let line = SESSION
        .lines()
        .find(|line| line.contains("shutdown-requested"))
        .unwrap()
        .replace("acquisition-integrity-fault", "power-button");
    let records = records(&format!("{line}\n"));
    let Decoded::Event(EventBody::ShutdownRequested(request)) = &records[0].body else {
        panic!("{records:?}")
    };
    assert_eq!(request.reason, StopReason::Other("power-button".into()));

    let fault = json!({"kind": "lens-fogged", "reason": "humidity rose", "camera_id": "SYN-LEFT",
        "humidity": {"percent": 91.5, "history": [80, 85]}});
    for (name, place) in [
        ("integrity-fault", ""),
        ("recovery-started", "/fault"),
        ("acquisition-stopped", "/integrity_faults/0"),
    ] {
        let original = SESSION
            .lines()
            .find(|line| line.contains(&format!("\"event\":\"{name}\"")))
            .unwrap();
        let mut fields: Value = serde_json::from_str(original).unwrap();
        if name == "acquisition-stopped" {
            fields["integrity_faults"] = json!([{}]);
        }
        let target = fields.pointer_mut(place).unwrap().as_object_mut().unwrap();
        target.extend(fault.as_object().unwrap().clone());
        // The facts of the kind that the example has.
        target.retain(|key, _| !key.starts_with("frame_"));
        let line = fields.to_string();
        let event = &events(&format!("{line}\n"))[0];
        let read = match &event.body {
            EventBody::IntegrityFault(event) => {
                assert!(event.segment.is_some());
                &event.fault
            }
            EventBody::RecoveryStarted(event) => &event.fault,
            EventBody::AcquisitionStopped(event) => &event.integrity_faults[0],
            other => panic!("{other:?}"),
        };
        assert_eq!(read.reason, "humidity rose");
        let FaultEvidence::Other { kind, facts } = &read.evidence else {
            panic!("{read:?}")
        };
        assert_eq!(kind, "lens-fogged");
        assert_eq!(facts.keys().collect::<Vec<_>>(), ["camera_id", "humidity"]);
        let written = event.to_json();
        assert_eq!(serde_json::from_str::<Value>(&written).unwrap(), fields);
        assert_eq!(written.len(), line.len(), "a repeated key: {written}");
    }
}

#[test]
fn timing_diagnostics_are_optional_and_keep_their_units_in_the_log() {
    use cam_recorder_events::{DeliveryTiming, GroupDuration, PreviewTiming};

    let mut startup = event("startup");
    let mut timing = event("camera-timing");
    let (EventBody::Startup(facts), EventBody::CameraTiming(sample)) =
        (&mut startup.body, &mut timing.body)
    else {
        unreachable!()
    };
    assert_eq!(facts.writer_helpers_per_worker, None);
    assert_eq!(sample.delivery, None);
    assert_eq!(sample.preview, None);

    facts.writer_helpers_per_worker = Some(3);
    let duration = |ns| GroupDuration {
        p50_ns: ns,
        p99_ns: ns,
        max_ns: ns,
        late: 0,
    };
    sample.delivery = Some(DeliveryTiming {
        groups: 1,
        copy: duration(70_000),
        slot: duration(80),
        backlog: duration(2_000),
    });
    sample.preview = Some(PreviewTiming {
        elapsed_ns: 7_000_000_000,
        clients: 2,
        encoded_groups: 9,
        encode_ns: 3_500_000,
        image_responses: 15,
        dropped_groups: 1,
    });
    let text = format!("{}\n{}\n", startup.to_json(), timing.to_json());
    assert_eq!(events(&text), [startup, timing]);
}

#[test]
fn a_number_that_is_not_finite_reads_back_as_unknown() {
    let mut startup = event("startup");
    let mut timing = event("camera-timing");
    let (EventBody::Startup(facts), EventBody::CameraTiming(cameras)) =
        (&mut startup.body, &mut timing.body)
    else {
        unreachable!()
    };
    facts.frame_rate_hz = Some(f64::INFINITY);
    let camera = cameras.cameras.get_mut("SYN-LEFT").unwrap();
    camera.configured_rate_hz = Some(f64::NAN);
    camera.interval_stddev_ns = Some(f64::NAN);
    camera.drift_ppm = Some(f64::NEG_INFINITY);
    let read = events(&format!("{}\n{}\n", startup.to_json(), timing.to_json()));
    let (EventBody::Startup(facts), EventBody::CameraTiming(cameras)) =
        (&read[0].body, &read[1].body)
    else {
        panic!("{read:?}")
    };
    assert_eq!(facts.frame_rate_hz, None);
    let camera = &cameras.cameras["SYN-LEFT"];
    assert_eq!(camera.configured_rate_hz, None);
    assert_eq!(camera.interval_stddev_ns, None);
    assert_eq!(camera.drift_ppm, None);
    assert_eq!(cameras.cameras["SYN-RIGHT"].drift_ppm, Some(1.25));
}

#[test]
fn the_known_kinds_of_faults_are_typed() {
    let mut kinds = 0;
    for event in events(SESSION) {
        if let EventBody::IntegrityFault(event) = event.body {
            kinds += 1;
            let evidence = event.fault.evidence;
            assert!(
                !matches!(evidence, FaultEvidence::Other { .. }),
                "{evidence:?}"
            );
        }
    }
    assert_eq!(kinds, 7);
}

#[test]
fn correspondence_keeps_the_raw_evidence_with_or_without_corroboration() {
    let mut event = events(SESSION)
        .into_iter()
        .find(|event| {
            matches!(&event.body, EventBody::IntegrityFault(fault)
            if matches!(fault.fault.evidence, FaultEvidence::FrameTriggerCorrespondence(_)))
        })
        .unwrap();
    let mut line: Value = serde_json::from_str(&event.to_json()).unwrap();
    assert!(line.get("corroborated_skips").is_none());
    let EventBody::IntegrityFault(fault) = &mut event.body else {
        unreachable!()
    };
    let FaultEvidence::FrameTriggerCorrespondence(facts) = &mut fault.fault.evidence else {
        unreachable!()
    };
    assert!(facts.corroborated_skips.is_empty());
    facts.corroborated_skips.push("SYN-RIGHT".into());
    line["corroborated_skips"] = json!(["SYN-RIGHT"]);
    assert_eq!(
        serde_json::from_str::<Value>(&event.to_json()).unwrap(),
        line
    );
    assert_eq!(events(&format!("{line}\n")), [event]);
}

#[test]
fn a_skipped_frame_trigger_names_the_camera_by_its_serial_number() {
    let mut event = event("integrity-fault");
    let EventBody::IntegrityFault(fault) = &mut event.body else {
        unreachable!()
    };
    fault.segment = None;
    fault.fault = Fault {
        reason: "fewer frames than Frame Triggers".into(),
        evidence: FaultEvidence::SkippedFrameTriggers(SkippedFrameTriggers {
            camera_id: "SYN-RIGHT".into(),
            generated_frame_triggers: 5401,
            delivered_frames: 5399,
        }),
    };
    let line: Value = serde_json::from_str(&event.to_json()).unwrap();
    assert_eq!(line["kind"], "skipped-frame-triggers");
    assert_eq!(line["camera_id"], "SYN-RIGHT");
    assert_eq!(line["generated_frame_triggers"], 5401);
    assert_eq!(line["delivered_frames"], 5399);
    assert_eq!(events(&format!("{line}\n")), [event]);
}

#[test]
fn contradictions_are_not_taken_for_events() {
    let invalid = |name: &str, change: &dyn Fn(&mut Value)| {
        let mut fields = serde_json::from_str(&event(name).to_json()).unwrap();
        change(&mut fields);
        match &records(&format!("{fields}\n"))[0].body {
            Decoded::Invalid(reason) => reason.clone(),
            other => panic!("{name}: {other:?}"),
        }
    };
    invalid("writer-complete", &|line| line["valid"] = json!(false));
    invalid("writer-complete", &|line| line["event_id"] = json!(""));
    invalid("writer-complete", &|line| line["valid"] = json!(1));
    // Damage must not turn the fault of a segment into one without a segment.
    invalid("integrity-fault", &|line| {
        line["capture_acquisition_index"] = json!(0);
    });
    invalid("integrity-fault", &|line| line["event_id"] = json!(7));
    // A known kind with wrong facts is not one of a later version.
    invalid("integrity-fault", &|line| line["frame_ids"] = json!(null));
    invalid("integrity-fault", &|line| line["event_id"] = json!(null));
    for key in ["event_id", "capture_acquisition_index"] {
        let reason = invalid("integrity-fault", &|line| {
            let value = line.as_object_mut().unwrap().remove(key).unwrap();
            line["misnamed"] = value;
        });
        assert!(reason.contains(key), "{reason}");
    }
    invalid("request", &|line| {
        line["boundary_committed_ns"] = json!(null)
    });
    invalid("request", &|line| line["decision"] = json!("tuning"));
    invalid("startup", &|line| line["recording_capacity"] = json!(0));
    invalid("shutdown-complete", &|line| {
        line["summary"]["accepted"] = json!(5);
    });
    // The sum does not fit into 64 bits.
    let reason = invalid("shutdown-complete", &|line| {
        line["summary"]["accepted"] = json!(u64::MAX);
        line["summary"]["saved_valid"] = json!(u64::MAX);
    });
    assert!(reason.contains("18446744073709551618 results"), "{reason}");
    invalid("shutdown-complete", &|line| {
        line["summary"]["retried"] = json!(0);
    });
    invalid("lifecycle", &|line| line["details_omitted"] = json!(true));
    let reason = invalid("shutdown-complete", &|line| {
        line["summary"]["\u{9b}2J"] = json!(0);
    });
    assert!(reason.contains(r"\u{9b}2J"), "{reason}");
    // A key that can be null must still be there.
    let reason = invalid("shutdown-complete", &|line| {
        line.as_object_mut()
            .unwrap()
            .remove("frame_triggers_stopped");
    });
    assert!(reason.contains("frame_triggers_stopped"), "{reason}");
    assert!(EventId::new("").is_err());
}

/// What is read from a line, and how its session ends.
fn read_changed(line: &str, changed: &str) -> (Decoded, SessionEnd) {
    let log = SESSION.replacen(line, changed, 1);
    assert_ne!(log, SESSION);
    let at = SESSION.lines().position(|other| other == line).unwrap();
    let mut reader = LogReader::new(log.as_bytes());
    let mut bodies = reader.by_ref().map(|entry| entry.content.unwrap().body);
    let body = bodies.nth(at).unwrap();
    bodies.for_each(drop);
    (body, reader.session_end())
}

#[test]
fn shutdown_requires_named_summary_fields() {
    let last = SESSION.lines().last().unwrap();
    let mut fields: Value = serde_json::from_str(last).unwrap();
    fields["summary"] = json!([4, 1, 1, 1, 1, 2]);
    let (body, end) = read_changed(last, &fields.to_string());
    let Decoded::Invalid(reason) = body else {
        panic!("{body:?}")
    };
    assert_eq!(reason, "`summary` is not an object");
    assert!(matches!(end, SessionEnd::Unknown(_)));
}

#[test]
fn damaged_measurement_keys_are_not_missing_measurements() {
    let line_with = |text: &str| SESSION.lines().find(|line| line.contains(text)).unwrap();
    let transport_fault = line_with("\"increments\"");
    let timing = line_with("\"event\":\"camera-timing\"");
    for (line, key) in [
        (transport_fault, "trigger_input_count"),
        (transport_fault, "camera_trigger_output_count"),
        (transport_fault, "overflow_count"),
        (transport_fault, "camera_frame_lost_count"),
        (transport_fault, "camera_frame_corrupt_count"),
        (transport_fault, "trigger_ack_missing_count"),
        (transport_fault, "period_limit_violations"),
        (transport_fault, "frame_trigger_missed_count"),
        (transport_fault, "missing_camera_response_count"),
        (timing, "observed_rate_hz"),
        (timing, "receive_rate_hz"),
        (timing, "segment_rate_hz"),
    ] {
        // The last one is in the counters after the fault.
        let at = line.rfind(&format!("\"{key}\":")).unwrap();
        let changed = format!("{}\"_{}", &line[..at], &line[at + 1..]);
        let (body, end) = read_changed(line, &changed);
        assert_eq!(body, Decoded::Invalid(format!("missing field `{key}`")));
        assert!(matches!(end, SessionEnd::Unknown(_)));
    }
    // A measurement that could not be made still has its key.
    let mut fields: Value = serde_json::from_str(timing).unwrap();
    for (_, camera) in fields["cameras"].as_object_mut().unwrap() {
        camera["observed_rate_hz"] = Value::Null;
    }
    let (body, end) = read_changed(timing, &fields.to_string());
    let Decoded::Event(EventBody::CameraTiming(timing)) = body else {
        panic!("{body:?}")
    };
    assert!(
        timing
            .cameras
            .values()
            .all(|camera| camera.observed_rate_hz.is_none())
    );
    assert!(matches!(end, SessionEnd::Stopped(_)));
}

#[test]
fn a_request_is_not_read_if_it_contradicts_its_decision() {
    let line_with = |text: &str| SESSION.lines().find(|line| line.contains(text)).unwrap();
    let rejected = line_with("\"decision\":\"capturing_post\"");
    let accepted = line_with("\"decision\":\"accepted\"");
    for (line, key, value) in [
        (rejected, "decision", json!("writer_busy")),
        (rejected, "rejection_reason", Value::Null),
        (rejected, "event_id", json!("/data/clip.h5")),
        (rejected, "boundary_committed_ns", json!(5)),
        (accepted, "rejection_reason", json!("writer_busy")),
    ] {
        let mut fields: Value = serde_json::from_str(line).unwrap();
        fields[key] = value;
        let (body, end) = read_changed(line, &fields.to_string());
        assert!(matches!(body, Decoded::Invalid(_)), "{key}: {body:?}");
        assert!(matches!(end, SessionEnd::Unknown(_)));
    }
}

/// Calls `visit` with a pointer to every object within a value.
fn for_each_object(value: &Value, pointer: &str, visit: &mut impl FnMut(&str)) {
    let children: Vec<_> = match value {
        Value::Object(fields) => {
            visit(pointer);
            let name = |key: &String| key.replace('~', "~0").replace('/', "~1");
            fields
                .iter()
                .map(|(key, value)| (name(key), value))
                .collect()
        }
        Value::Array(items) => {
            let items = items.iter().enumerate();
            items.map(|(at, value)| (at.to_string(), value)).collect()
        }
        _ => return,
    };
    for (key, value) in children {
        for_each_object(value, &format!("{pointer}/{key}"), visit);
    }
}

/// Whether everything in `said` is also in `line`.
fn is_within(said: &Value, line: &Value) -> bool {
    match (said, line) {
        (Value::Object(said), Value::Object(line)) => said
            .iter()
            .all(|(key, said)| line.get(key).is_some_and(|line| is_within(said, line))),
        (Value::Array(said), Value::Array(line)) => {
            said.len() == line.len()
                && said
                    .iter()
                    .zip(line)
                    .all(|(said, line)| is_within(said, line))
        }
        _ => said == line,
    }
}

#[test]
fn an_event_says_nothing_that_its_line_did_not_say() {
    let (mut refused, mut read) = (0, 0);
    let mut check = |line: &Value| {
        let log = format!("{line}\n");
        let Ok(record) = LogReader::new(log.as_bytes()).next().unwrap().content else {
            refused += 1;
            return;
        };
        match record.into_event() {
            None => refused += 1,
            Some(event) => {
                read += 1;
                let said = serde_json::from_str(&event.to_json()).unwrap();
                assert!(is_within(&said, line), "{said}\nwas read from\n{line}");
            }
        }
    };
    for line in SESSION.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        let mut objects = Vec::new();
        for_each_object(&event, "", &mut |pointer| objects.push(pointer.to_owned()));
        for pointer in objects {
            let object = event.pointer(&pointer).unwrap().as_object().unwrap();
            for key in object.keys() {
                let mut damaged = event.clone();
                let fields = damaged.pointer_mut(&pointer).unwrap();
                let fields = fields.as_object_mut().unwrap();
                let value = fields.remove(key).unwrap();
                check(&damaged);
                let fields = damaged.pointer_mut(&pointer).unwrap();
                fields[format!("{key}~")] = value;
                check(&damaged);
            }
            if !pointer.is_empty() {
                // The values in the order of the struct are the hardest case.
                let values: Vec<_> = object.values().cloned().collect();
                let mut damaged = event.clone();
                *damaged.pointer_mut(&pointer).unwrap() = values.into();
                check(&damaged);
            }
        }
    }
    assert!(refused > 500 && read > 50, "{refused} refused, {read} read");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn every_finite_number_reads_back_exactly(
        rate in prop::num::f64::ANY.prop_filter("finite", |number| number.is_finite()),
        drift in -1e6..1e6,
    ) {
        let mut timing = event("camera-timing");
        let EventBody::CameraTiming(cameras) = &mut timing.body else {
            unreachable!()
        };
        let camera = cameras.cameras.get_mut("SYN-LEFT").unwrap();
        camera.observed_rate_hz = Some(rate);
        camera.drift_ppm = Some(drift);
        let read = &events(&(timing.to_json() + "\n"))[0];
        let EventBody::CameraTiming(cameras) = &read.body else {
            unreachable!()
        };
        let camera = &cameras.cameras["SYN-LEFT"];
        prop_assert_eq!(camera.observed_rate_hz.map(f64::to_bits), Some(rate.to_bits()));
        prop_assert_eq!(camera.drift_ppm, Some(drift));
    }
}

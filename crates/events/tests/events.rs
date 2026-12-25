mod common;

use cam_recorder_events::{
    AcknowledgementRoute, Decision, EventBody, EventId, RejectionReason, RequestRoute, StopReason,
};
use common::{SESSION, event, events, records};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn every_event_is_written_with_the_keys_and_values_it_was_read_with() {
    let events = events(SESSION);
    for (line, event) in SESSION.lines().zip(&events) {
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
    let cam_recorder_events::Decoded::Event(EventBody::ShutdownRequested(request)) =
        &records[0].body
    else {
        panic!("{records:?}")
    };
    assert_eq!(request.reason, StopReason::Other("power-button".into()));
}

#[test]
fn contradictions_are_not_taken_for_events() {
    let invalid = |name: &str, change: &dyn Fn(&mut Value)| {
        let mut fields = serde_json::from_str(&event(name).to_json()).unwrap();
        change(&mut fields);
        match &records(&format!("{fields}\n"))[0].body {
            cam_recorder_events::Decoded::Invalid(reason) => reason.clone(),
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
    invalid("shutdown-complete", &|line| {
        line["summary"]["retried"] = json!(0);
    });
    invalid("lifecycle", &|line| line["details_omitted"] = json!(true));
    // A key that can be null must still be there.
    let reason = invalid("shutdown-complete", &|line| {
        line.as_object_mut()
            .unwrap()
            .remove("frame_triggers_stopped");
    });
    assert!(reason.contains("frame_triggers_stopped"), "{reason}");
    assert!(EventId::new("").is_err());
}

use super::*;
use serde_json::json;
use tempfile::tempdir;

// The events crate's synthetic example has four accepted requests and two
// refusals. Untrusted paths in the example must never be opened or reported.
const EXAMPLE: &str = include_str!("../../../../events/tests/session.jsonl");

fn replay(log: &str) -> Result<Vec<Duration>, String> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("runtime.jsonl");
    fs::write(&path, log).unwrap();
    schedule(Some(&path), None)
}

#[test]
fn replay_preserves_accepted_and_refused_requests_at_nanosecond_precision() {
    assert_eq!(
        replay(EXAMPLE).unwrap(),
        [0, 1000, 1100, 2000, 3000, 4000].map(Duration::from_nanos)
    );
    let equal = EXAMPLE.replace(r#""detected_ns":6100"#, r#""detected_ns":6000"#);
    let offsets = replay(&equal).unwrap();
    assert_eq!(offsets[1], offsets[2]);
}

#[test]
fn replay_rejects_ambiguous_truncated_or_unbounded_input() {
    let first = format!(
        "{}\n",
        EXAMPLE
            .lines()
            .find(|line| line.contains(r#""event":"request""#))
            .unwrap()
    );
    assert!(replay(&first).is_ok());
    for replacement in [
        r#""detected_ns":null"#,
        r#""detected_ns":5100.5"#,
        r#""detected_ns":5100,"detected_ns":5200"#,
        r#""detected_ns":3600000005001"#,
    ] {
        let changed = first.replace(r#""detected_ns":5000"#, replacement);
        assert!(
            replay(&format!("{first}{changed}")).is_err(),
            "{replacement}"
        );
    }
    assert!(replay(first.trim_end()).is_err());
    assert!(replay("{\"event\":\"request\",\"detected_ns\":0}\n").is_err());
    assert!(replay("").is_err());
    assert!(replay(&first.repeat(MAX_REQUESTS + 1)).is_err());
    assert!(replay(&format!("{first}{}\n", " ".repeat(1 << 20))).is_err());
}

#[test]
fn schedules_share_the_same_bounds_and_may_start_later_than_arming() {
    assert_eq!(schedule(None, None).unwrap(), [Duration::ZERO]);
    assert_eq!(
        schedule(None, Some("5, 5,3600000")).unwrap(),
        [5, 5, 3600000].map(Duration::from_millis)
    );
    for times in ["", "-1", "5,4", "1.5", "10,,15", "3600001"] {
        assert!(schedule(None, Some(times)).is_err());
    }
    let dir = tempdir().unwrap();
    assert!(schedule(Some(dir.path()), None).is_err());
    assert!(schedule(Some(dir.path()), Some("2")).is_err());
}

fn run_report(log: &str, requests: u64, json: bool) -> Result<(String, bool), String> {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("runtime.jsonl"), log).unwrap();
    report(
        dir.path(),
        json,
        &json!({"source":"synthetic","requests":requests}),
    )
}

/// Keep the first published recording and the two refusals. End that
/// acquisition cleanly, before the example's other recordings and recovery.
fn clean_session() -> String {
    let mut log = String::new();
    let mut released = false;
    for line in EXAMPLE.lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        match row["event"].as_str().unwrap() {
            "acquisition-stopped" if row["acquisition_index"] == 1 => {
                row["configuration_revision"] = json!(0);
                row["integrity_faults"] = json!([]);
                row["observation_losses"] = json!(0);
                row["outstanding_segments"] = json!(0);
                row["transport_counter_error"] = Value::Null;
            }
            "shutdown-complete" => {
                row["acquisition_index"] = json!(1);
                row["configuration_revision"] = json!(0);
                row["summary"] = json!(RecordingSummary {
                    saved_valid: 1,
                    rejected: 2,
                    ..RecordingSummary::default()
                });
            }
            _ if released => continue,
            "capacity-released" => {
                released = true;
                row["monotonic_ns"] = json!(5301);
            }
            "request" if row["decision"] == "capturing_post" => {
                row["decision"] = json!("writer_busy");
                row["rejection_reason"] = json!("writer_busy");
            }
            _ => {}
        }
        writeln!(log, "{row}").unwrap();
    }
    log
}

#[test]
fn refusal_before_an_older_acceptance_preserves_detection_order() {
    // At equal timestamps, keep the order in which the decisions were logged.
    for (refused, offsets, number) in [
        (5100, [0, 100, 1100], 1),
        (5000, [0, 0, 1100], 2),
        (4900, [0, 100, 1200], 2),
    ] {
        let mut rows: Vec<Value> = clean_session()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let accepted = rows
            .iter()
            .position(|row| row["decision"] == "accepted")
            .unwrap();
        let busy = rows
            .iter()
            .position(|row| row["decision"] == "writer_busy")
            .unwrap();
        let mut refusal = rows.remove(busy);
        refusal["detected_ns"] = json!(refused);
        refusal["decision_timestamp_ns"] = json!(5150);
        refusal["decision"] = json!("trigger-boundary-processing");
        refusal["rejection_reason"] = json!("trigger-boundary-processing");
        refusal["outstanding_segments"] = json!(0);
        rows.insert(accepted, refusal);
        let log: String = rows.iter().map(|row| format!("{row}\n")).collect();
        assert_eq!(replay(&log).unwrap(), offsets.map(Duration::from_nanos));
        let (text, ok) = run_report(&log, 3, true).unwrap();
        assert!(ok);
        let report: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["writers"][0]["request"], number);
    }
}

#[test]
fn clean_log_keeps_busy_distinct_from_other_refusals_and_unknown_timings() {
    let log = clean_session();
    let (text, ok) = run_report(&log, 3, true).unwrap();
    assert!(ok);
    let summary: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(summary["accepted"], 1);
    assert_eq!(summary["busy"], 1);
    assert_eq!(summary["rejected"], 2);
    assert_eq!(summary["refusals"]["recording-filename-unavailable"], 1);
    assert_eq!(summary["writers"][0]["detection_to_release_ns"], 301);
    assert!(summary["writers"][0]["timing"].is_null());
    assert!(!text.contains("clip-000001"));
    assert!(!run_report(&log, 4, true).unwrap().1);
    let (human, ok) = run_report(&log, 3, false).unwrap();
    assert!(ok && human.contains("1 valid") && human.contains("writer_busy"));
}

#[test]
fn a_shutdown_with_losses_or_missing_evidence_cannot_pass() {
    let (text, ok) = run_report(EXAMPLE, 6, true).unwrap();
    let summary: Value = serde_json::from_str(&text).unwrap();
    assert!(!ok);
    assert_eq!(summary["saved_invalid"], 1);
    assert_eq!(summary["incomplete"], 1);
    assert_eq!(summary["publication_failures"], 1);
    assert_eq!(summary["observation_losses"], 2);
    let log = clean_session();
    let (prefix, _) = log.trim_end().rsplit_once('\n').unwrap();
    assert!(run_report(&format!("{prefix}\n"), 3, true).is_err());
}

#[test]
fn the_latest_delivery_window_and_both_verification_passes_remain_distinct() {
    let mut log = String::new();
    for line in clean_session().lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        match row["event"].as_str().unwrap() {
            "startup" => row["writer_helpers_per_worker"] = json!(4),
            "camera-timing" => {
                let stage = json!({"p50_ns":4,"p99_ns":10,"max_ns":11,"late":0});
                row["delivery"] = json!({"groups":12,"copy":stage,"slot":stage,"backlog":stage});
                writeln!(log, "{row}").unwrap();
                row["delivery"]["groups"] = json!(18);
                row["delivery"]["copy"]["max_ns"] = json!(22);
                row["preview"] = json!({
                    "elapsed_ns":900, "clients":1, "encoded_groups":6, "encode_ns":101,
                    "image_responses":4, "dropped_groups":2
                });
            }
            "writer-complete" => {
                row["timing"] = json!({
                    "worker_started_ns":1010, "queue_wait_ns":32, "initial_store_ns":97,
                    "image_stage_ns":53, "compression_work_ns":61, "compression_helpers":4,
                    "chunk_write_ns":29, "verify_incomplete_ns":11, "verify_incomplete_helpers":2,
                    "verify_complete_ns":13, "verify_complete_helpers":2, "sync_ns":3,
                    "publication_wait_ns":5, "publication_ns":7
                });
            }
            _ => {}
        }
        writeln!(log, "{row}").unwrap();
    }
    let (text, ok) = run_report(&log, 3, true).unwrap();
    assert!(ok);
    let summary: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(summary["writer_helpers_per_worker"], 4);
    assert_eq!(summary["delivery"]["groups"], 18);
    assert_eq!(summary["delivery"]["slot"]["max_ns"], 11);
    assert_eq!(summary["delivery"]["copy"]["max_ns"], 22);
    assert_eq!(summary["preview"]["dropped_groups"], 2);
    let timing = &summary["writers"][0]["timing"];
    assert_eq!(timing["queue_wait_ns"], 32);
    assert_eq!(timing["verify_incomplete_ns"], 11);
    assert_eq!(timing["verify_complete_ns"], 13);
}

//! `list`, `check` and what all commands have in common.

use super::*;
use std::os::unix::fs::PermissionsExt;

/// Every command can be asked for its output in every form.
#[test]
fn what_the_camera_library_prints_is_never_on_stdout() {
    let session = Session::new();
    let config = ["--config", &session.config];
    for command in ["list", "check", "record"] {
        for form in [&["--json"][..], &["--verbose"], &["--color=always"]] {
            for scenario in ["", "no-driver"] {
                let mut arguments = vec![command];
                arguments.extend(config.iter().filter(|_| command != "list"));
                arguments.extend(form);
                let output = run(scenario, &arguments);
                let shown = format!("{scenario} {arguments:?}");
                assert!(!text(&output.stdout).contains("NOTICE"), "{shown}");
                let errors = text(&output.stderr);
                let verbose = form == ["--verbose"];
                assert_eq!(
                    errors.contains("Camera program: NOTICE"),
                    verbose,
                    "{shown}"
                );
                assert_eq!(
                    errors.contains("Camera program: {"),
                    verbose || scenario == "no-driver",
                    "{shown}"
                );
            }
        }
    }
}

#[test]
fn a_report_whose_reader_leaves_ends_quietly_with_its_exit_code() {
    let session = Session::new();
    let check = ["check", "--config", &session.config];
    let shown: [(&str, &[&str], i32); 11] = [
        ("", &["list"], 0),
        ("", &["list", "--json"], 0),
        ("no-driver", &["list", "--json"], 3),
        ("", &check, 0),
        ("camera-missing", &check, 3),
        (
            "camera-missing",
            &["check", "--json", "--config", &session.config],
            3,
        ),
        ("", &["check", "--json"], 2),
        ("", &["inspect", "--json", "a.h5"], 1),
        ("", &["--help"], 0),
        ("", &["--version"], 0),
        ("", &["self", "completion", "zsh"], 0),
    ];
    for (scenario, arguments, code) in shown {
        let normal = run(scenario, arguments);
        assert_eq!(normal.status.code(), Some(code), "{arguments:?}");
        let closed = command(scenario, arguments).stdout(closed_pipe()).output();
        let closed = closed.unwrap();
        assert_eq!(closed.status.code(), Some(code), "{arguments:?}");
        // Failures are reported as always, but the closed pipe is not mentioned.
        assert_eq!(text(&closed.stderr), text(&normal.stderr));

        let silent = command(scenario, arguments)
            .stdout(closed_pipe())
            .stderr(closed_pipe())
            .status();
        assert_eq!(silent.unwrap().code(), Some(code), "{arguments:?}");
    }
}

#[test]
fn a_report_that_cannot_be_stored_is_no_success() {
    for (scenario, code) in [("", 1), ("no-driver", 3)] {
        let mut command = command(scenario, &["list", "--json"]);
        let output = command.stdout(full_disk()).output().unwrap();
        assert_eq!(output.status.code(), Some(code));
        let errors = text(&output.stderr);
        assert!(errors.contains("Cannot write the output: "), "{errors}");
        assert!(!errors.contains("panicked"));
    }
}

#[test]
fn an_inventory_has_the_documented_keys_and_the_order_of_the_connectors() {
    let output = run("", &["list", "--json", "--color=always"]);
    assert!(output.stderr.is_empty());
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "ok");
    assert_eq!(
        document["supported_frame_trigger_sources"],
        json!(["internal"])
    );
    assert_eq!(
        document["boards"],
        json!([{"serial": "5a5a0001", "interface_id": "SYN-Quad SN_5a5a0001", "model": "SYN-Quad",
            "applet": "SynArea"}])
    );
    let cameras = document["cameras"].as_array().unwrap();
    let ports: Vec<_> = cameras.iter().map(|camera| &camera["cxp_port"]).collect();
    assert_eq!(json!(ports), json!([1, 2, null]));
    assert_eq!(
        cameras[0],
        json!({
            "serial": "syn-a", "model": "SYN-5MP", "friendly_name": "SYN-5MP (syn-a)",
            "board_interface_id": "SYN-Quad SN_5a5a0001", "port": "0",
            "gpio_routing": {"area_trigger_mode": "generator", "trigger_input_source": null,
                "trigger_input_polarity": null, "cxp_link_trigger_source": "trgtolink",
                "trigger_state": "active", "pulse_width_us": null},
            "frame_trigger_capabilities": {"internal_generator": true, "external_input": false},
            "image_shape": [2048, 2448], "pixel_format": "Mono8", "exposure_us": 3000.0,
            "allocated_buffer_count": 10, "cxp_port": 1, "device_id": "syn-a-SynArea-0",
            "capabilities": {
                "pixel_formats": ["Mono8", "Mono12"],
                "numeric": {
                    "exposure_us": {"minimum": 1.0, "maximum": 10_000_000.0, "increment": 1.0},
                    "frame_rate_hz": {"minimum": 1.0, "maximum": null, "increment": null},
                },
                "boolean": ["reverse_x"],
            },
        })
    );
}

#[test]
fn an_operator_sees_the_connected_hardware() {
    let expected = "\
Detected frame grabbers
  Frame grabber  Serial    Model     Applet
  1              5a5a0001  SYN-Quad  SynArea

Detected cameras
  Camera    Serial  Model    Frame grabber  CXP port
  Camera 1  syn-a   SYN-5MP  1              1
  Camera 2  syn-b   SYN-5MP  1              2
  Unknown   syn-c   SYN-5MP  1              unknown

Frame Trigger support in cam-recorder: internal generator only.
Some cameras do not report an internal generator. See --verbose.
";
    assert_eq!(text(&run("", &["list"]).stdout), expected);
    let details = "\
    Name: SYN-5MP (syn-b)
    Port: 1
    Device ID: syn-b-SynArea-1
    Hardware Frame Trigger capabilities: internal generator
    Current route: generator  /  unknown input  /  trgtolink  /  active
";
    assert!(text(&run("", &["list", "-v"]).stdout).contains(details));
    let output = run("nothing-connected", &["list"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        text(&output.stdout),
        "No frame grabbers found.\n\nNo cameras found.\n"
    );
}

/// Why a session cannot be recorded.
fn reasons(document: &Value) -> Vec<String> {
    let reasons = document["operations"]["record"]["reasons"].as_array();
    let reasons = reasons.unwrap().iter();
    reasons
        .map(|reason| reason.as_str().unwrap().to_owned())
        .collect()
}

fn check(session: &Session, scenario: &str) -> (Option<i32>, Value) {
    let output = run(scenario, &["check", "--json", "--config", &session.config]);
    let document = serde_json::from_slice(&output.stdout).unwrap();
    (output.status.code(), document)
}

#[test]
fn a_check_reports_everything_and_changes_nothing() {
    let session = Session::new();
    let (code, document) = check(&session, "");
    assert_eq!(code, Some(0));
    let root = session.directory.path().canonicalize().unwrap();
    assert_eq!(document["code"], "ok");
    assert_eq!(
        document["operations"],
        json!({"record": {"status": "ready", "reasons": []}})
    );
    assert_eq!(
        document["hardware_comparisons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "camera2.hardware_id")
            .unwrap(),
        &json!({"name": "camera2.hardware_id", "expected": "cam-right", "actual": ["cam-right"],
            "passed": true})
    );
    assert_eq!(document["timing_checks"].as_array().unwrap().len(), 3);
    assert_eq!(
        document["timing_checks"][2],
        json!({"name": "hardware.pulse_width_us", "expected": "< 8000.0", "actual": 12.0,
            "passed": true, "exclusive_maximum": 8000.0, "unit": "us"})
    );
    // Two cameras with 800 x 600 samples of one byte and 125 frames.
    let resources = document["recording_resources"].as_object().unwrap();
    assert_eq!(resources.len(), 18);
    assert!(resources.contains_key("player_bytes"));
    assert!(resources.contains_key("player_warning"));
    assert_eq!(resources["preview_worker_bytes"], 512 << 20);
    assert_eq!(resources["preview_worker_cpu_percent"], 100);
    assert_eq!(resources["completed_segment_bytes"], 120_000_000);
    assert_eq!(resources["acquisition_buffer_bytes"], 9_600_000);
    assert_eq!(resources["acquisition_buffer_bytes_complete"], true);
    assert!(resources["available_memory_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        document["output_access"],
        json!({"status": "ready", "reasons": []})
    );
    assert_eq!(document["output_directory"], json!(root.join("recordings")));
    assert_eq!(document["will_create_directory"], true);
    assert_eq!(document["retained_probe_path"], Value::Null);
    assert_eq!(
        document["configuration_path"],
        json!(root.join("session.toml"))
    );
    assert_eq!(document["configuration_sha256"].as_str().unwrap().len(), 64);
    let settings = &document["resolved_configuration"];
    assert_eq!(settings["camera2"]["hardware_id"], "cam-right");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let output = run("", &["check", "-v", "--config", &session.config]);
    let shown = text(&output.stdout);
    for line in [
        "Recording readiness  READY\n",
        "  Session: 2 cameras at 125.0 Hz  /  40 pre + 85 post frames\n",
        "  Hardware checks: 52/52 passed\n",
        "  Timing checks: 3/3 passed\n",
        "/recordings)  record will create this directory\n",
        "  Disk per recording: 114.4 MiB estimated / ",
        "  PASS  camera1.exposure_time_us  (expected < 8000.0, found ",
        "  completed_segment_bytes: 120,000,000\n",
        "Example recording filename (illustrative): clip-0001.h5\n",
    ] {
        assert!(shown.contains(line), "{line}\n{shown}");
    }
}

#[test]
fn a_check_says_what_is_missing_and_prefers_the_hardware_as_the_outcome() {
    let session = Session::new();
    let (code, document) = check(&session, "camera-missing");
    assert_eq!(code, Some(3));
    assert_eq!(document["code"], "hardware_unavailable");
    assert_eq!(
        reasons(&document),
        [
            "configured hardware or camera capabilities do not support this session",
            "acquisition buffer count unavailable for cam-right"
        ]
    );
    let resources = &document["recording_resources"];
    assert_eq!(resources["acquisition_buffer_bytes_complete"], false);
    let output = run("camera-missing", &["check", "--config", &session.config]);
    let shown = text(&output.stdout);
    assert!(shown.starts_with("Recording readiness  NOT READY\n"));
    assert!(shown.contains("  Hardware checks: 29/30 passed\n"));
    assert!(shown.contains(
        "\nHardware comparisons\n  FAIL  camera2.hardware_id  (expected cam-right, found none)\n"
    ));
    assert!(!shown.contains("PASS"));

    // More than any test machine has.
    let session = Session::with("recordings", 10_000_000);
    let (code, document) = check(&session, "");
    assert_eq!(code, Some(1));
    assert_eq!(document["code"], "resources_unavailable");
    let shortages = reasons(&document);
    assert!(shortages[0].starts_with("record estimate exceeds available memory ("));
    assert!(shortages[1].starts_with("record estimate exceeds free disk space ("));
    let (code, document) = check(&session, "camera-missing");
    assert_eq!(code, Some(3));
    assert_eq!(reasons(&document).len(), 4);

    let session = Session::with("session.toml/below-a-file", 1);
    for (scenario, code, name, compared, count) in [
        ("", 1, "resources_unavailable", 52, 2),
        ("camera-missing", 3, "hardware_unavailable", 30, 4),
    ] {
        let (exit_code, document) = check(&session, scenario);
        assert_eq!((exit_code, &document["code"]), (Some(code), &json!(name)));
        assert_eq!(
            document["hardware_comparisons"].as_array().unwrap().len(),
            compared
        );
        let reasons = reasons(&document);
        assert_eq!(reasons.len(), count, "{reasons:?}");
        assert!(reasons[0].starts_with("Cannot measure free disk space at "));
        let expected = "Cannot access recording directory ";
        assert!(reasons[count - 1].starts_with(expected), "{reasons:?}");
        assert_eq!(
            document["output_access"]["reasons"],
            json!([reasons[count - 1]])
        );
    }
}

#[test]
fn a_check_without_a_driver_still_reports_everything_else() {
    const FAILURE: &str = "Hardware discovery failed: the driver is not loaded";
    let session = Session::with("session.toml/below-a-file", 1);
    let (code, document) = check(&session, "no-driver");
    assert_eq!(
        (code, &document["code"]),
        (Some(3), &json!("discovery_failed"))
    );
    assert_eq!(document["error"], json!({"message": FAILURE}));
    let reasons = reasons(&document);
    assert_eq!(reasons.len(), 3, "{reasons:?}");
    assert!(reasons[0].starts_with("Cannot measure free disk"));
    // Not also that nothing was compared.
    assert_eq!(reasons[1], FAILURE);
    assert_eq!(
        document["output_access"],
        json!({"status": "failed", "reasons": [reasons[2]]})
    );
    assert_eq!(document["hardware_comparisons"], json!([]));
    let resources = &document["recording_resources"];
    assert_eq!(resources["completed_segment_bytes"], 120_000_000);
    assert_eq!(resources["acquisition_buffer_bytes_complete"], false);
    assert_eq!(document["timing_checks"].as_array().unwrap().len(), 3);

    let output = run("no-driver", &["check", "--config", &session.config]);
    assert_eq!(output.status.code(), Some(3));
    assert!(text(&output.stderr).ends_with(&format!("\n{FAILURE}\n")));
    let shown = text(&output.stdout);
    for line in [
        "Recording readiness  NOT READY\n",
        "  Hardware checks: not possible\n",
        "  Timing checks: 3/3 passed\n",
        "  Output access: failed  (",
        "  ! Hardware discovery failed: the driver is not loaded\n",
    ] {
        assert!(shown.contains(line), "{line}\n{shown}");
    }

    // The operator does not want to wait for the rest.
    let (code, document) = check(&session, "interrupted");
    assert_eq!(
        (code, &document["output_access"]),
        (Some(130), &Value::Null)
    );
}

#[test]
fn settings_that_no_camera_can_use_still_get_a_whole_report() {
    let session = Session::with("session.toml/below-a-file", 1);
    session.change("[camera]", "[camera]\nexposure_time_us = 8000");
    for scenario in ["camera-missing", "no-driver"] {
        let (code, document) = check(&session, scenario);
        assert_eq!(
            (code, &document["code"]),
            (Some(2), &json!("invalid_configuration"))
        );
        let checks = document["timing_checks"].as_array().unwrap();
        let failed = checks.iter().filter(|check| check["passed"] == false);
        let failed: Vec<_> = failed.map(|check| &check["name"]).collect();
        let cameras = ["camera1", "camera2"].map(|name| format!("{name}.exposure_time_us"));
        assert_eq!(failed, cameras.each_ref());
        let reasons = reasons(&document);
        let message = document["error"]["message"].as_str().unwrap();
        for (reason, camera) in reasons.iter().zip(&cameras) {
            assert!(reason.starts_with(camera), "{reasons:?}");
            assert!(message.contains(reason), "{message}");
        }
        assert_eq!(
            document["error"]["diagnostic"]["field"],
            cameras[0].as_str()
        );
        assert!(
            reasons
                .last()
                .unwrap()
                .starts_with("Cannot access recording directory ")
        );
        let compared = document["hardware_comparisons"].as_array().unwrap();
        let is_missing = |item: &&Value| item["passed"] == false;
        assert_eq!(
            compared.iter().filter(is_missing).count(),
            usize::from(scenario == "camera-missing")
        );
    }

    let output = run("", &["check", "--config", &session.config]);
    assert_eq!(output.status.code(), Some(2));
    let shown = text(&output.stdout);
    assert!(shown.contains("  Timing checks: 1/3 passed\n"), "{shown}");
    assert!(shown.contains("\nTiming constraints\n"), "{shown}");
}

#[test]
fn check_reports_the_image_pool_when_one_recording_fits_the_file_size_limit() {
    let session = Session::new();
    let check = ["check", "--json", "--config", &session.config];
    // The recording needs 122 MiB and the pool needs 156 MiB.
    let (output, _) = run_with_limit(&session, 130 * 2048, &[], "", &check);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["output_access"]["status"], "ready");
    assert_eq!(document["operations"]["record"]["status"], "failed");
    let reasons = reasons(&document);
    assert!(
        reasons
            .iter()
            .any(|reason| reason.starts_with("shared image pool exceeds the limit")),
        "{reasons:?}"
    );
}

/// Without a handler for the signal, the first write would end the process.
#[test]
fn a_limit_for_the_size_of_files_is_a_reason_like_a_full_disk() {
    let session = Session::new();
    // With small images the recording and its metadata need more than the pool.
    session.change("800, 600", "64, 64");
    let check = ["check", "--json", "--config", &session.config];
    let (output, _) = run_with_limit(&session, 0, &[], "", &check);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    let problem = document["output_access"]["reasons"][0].as_str().unwrap();
    assert!(problem.contains("File too large"), "{problem}");
    assert_eq!(document["retained_probe_path"], Value::Null);
    // Only the session file and the log of this test.
    assert_eq!(fs::read_dir(session.directory.path()).unwrap().count(), 2);

    // The small file of the probe fits, but no recording does.
    let (output, _) = run_with_limit(&session, 1, &[], "", &check);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["output_access"]["status"], "ready");
    assert_eq!(document["operations"]["record"]["status"], "failed");
    let reasons = reasons(&document);
    let expected = "record estimate exceeds the limit for the size of a file (";
    let reason = reasons.iter().find(|reason| reason.starts_with(expected));
    let reason = reason.unwrap_or_else(|| panic!("{reasons:?}"));
    assert!(
        reason.ends_with(" B required, 512 B available)"),
        "{reason}"
    );

    let full = [b'z'; 512];
    for arguments in [&["list"][..], &["--help"], &check] {
        let (output, log) = run_with_limit(&session, 1, &full, r#">>"$LOG""#, arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        assert_eq!(log, full);
        let errors = text(&output.stderr);
        assert!(errors.contains("Cannot write the output: File too large"));
    }
}

/// Uses the image of a program that the system has mounted read-only.
#[test]
fn a_check_on_a_read_only_disk_still_reports_everything() {
    let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
    let mut images = mounts.lines().filter_map(|mount| {
        let mut fields = mount.split(' ').skip(1);
        let directory = fields.next()?;
        (fields.next()? == "squashfs" && fs::read_dir(directory).is_ok()).then_some(directory)
    });
    let Some(directory) = images.next() else {
        // The macros would hide this in a test that succeeds.
        let note = b"skipped: this machine has no squashfs mount\n";
        io::stderr().write_all(note).unwrap();
        return;
    };
    let session = Session::with(directory, 1);
    for (scenario, code, compared, count) in [("camera-missing", 3, 30, 4), ("", 1, 52, 2)] {
        let (exit_code, document) = check(&session, scenario);
        assert_eq!(exit_code, Some(code));
        let reasons = &document["operations"]["record"]["reasons"];
        let reasons = reasons.as_array().unwrap();
        assert_eq!(reasons.len(), count, "{reasons:?}");
        assert_eq!(
            reasons[0],
            format!(
                "Cannot measure free disk space at {directory}: \
                 the file system is mounted read-only"
            )
        );
        let probe = reasons.last().unwrap().as_str().unwrap();
        assert!(probe.starts_with("Cannot prepare ") && probe.contains("Read-only file system"));
        let comparisons = document["hardware_comparisons"].as_array().unwrap();
        assert_eq!(comparisons.len(), compared);
        assert_eq!(document["output_access"]["status"], "failed");
        assert_eq!(
            document["recording_resources"]["free_disk_bytes"],
            Value::Null
        );
    }
}

/// What is below it can be a link to another disk, so the free space of this one
/// says nothing.
#[test]
fn a_directory_that_cannot_be_entered_leaves_the_free_space_unknown() {
    let session = Session::with("locked/link/recordings", 1);
    let locked = session.directory.path().join("locked");
    fs::create_dir(&locked).unwrap();
    std::os::unix::fs::symlink("/dev/shm", locked.join("link")).unwrap();
    let allow = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
    allow(0);
    if fs::read_dir(&locked).is_ok() {
        // The macros would hide this in a test that succeeds.
        let note = b"skipped: this user can enter every directory\n";
        io::stderr().write_all(note).unwrap();
        return;
    }
    let (code, document) = check(&session, "");
    allow(0o700);
    assert_eq!(code, Some(1));
    let resources = &document["recording_resources"];
    assert_eq!(resources["free_disk_bytes"], Value::Null);
    let reasons = document["operations"]["record"]["reasons"]
        .as_array()
        .unwrap();
    assert_eq!(reasons.len(), 2);
    let disk = reasons[0].as_str().unwrap();
    assert!(
        disk.starts_with("Cannot measure free disk space at "),
        "{disk}"
    );
    assert!(disk.contains("Permission denied"), "{disk}");
}

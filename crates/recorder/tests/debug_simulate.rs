//! The installed command must be usable without a camera program or a terminal.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const TOML: &str = r#"
schema_version = 2
[hardware]
board_serial = "unused-board"
frame_rate_hz = 100
pulse_width_us = 12
[camera]
roi = [0, 0, 48, 32]
pixel_format = "Mono8"
exposure_time_us = 500
[camera1]
hardware_id = "unused-left"
[camera2]
hardware_id = "unused-right"
[recording]
directory = "original"
filename = "take"
pre_trigger_frames = 10
post_trigger_frames = 10
recording_capacity = 2
writer_workers = 1
[preview]
enabled = false
"#;

fn simulate(root: &Path, name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cam-recorder"));
    command
        .current_dir(root)
        .env("CAM_RECORDER_CAMERA_PROGRAM", root.join("missing-program"))
        .stdin(Stdio::null())
        .args(["debug", "simulate", "--json", "--output", name]);
    command
}

fn report(command: &mut Command) -> Value {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    result
}

fn run(summary: &Value) -> PathBuf {
    PathBuf::from(summary["run_directory"].as_str().unwrap())
}

#[test]
fn the_simulator_can_replay_its_own_run_with_a_different_writer_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("test.toml"), TOML).unwrap();
    let first =
        report(simulate(root, "first").args(["--config", "test.toml", "--triggers-ms", "0,0"]));
    assert_eq!(first["input"]["source"], "synthetic");
    assert_eq!(first["saved_valid"], 1);
    assert_eq!(first["rejected"], 1);
    let source = run(&first);
    assert!(source.starts_with(root.join("first")));
    let original = [
        "runtime.jsonl",
        "effective-session.toml",
        "simulation-0001.h5",
    ]
    .map(|name| (source.join(name), fs::read(source.join(name)).unwrap()));
    let settings = std::str::from_utf8(&original[1].1).unwrap();
    assert!(settings.contains("synthetic-1") && !settings.contains("unused-"));
    let replay = report(
        simulate(root, "second")
            .arg("--session")
            .arg(&source)
            .args(["--writers", "2", "--capacity", "3"]),
    );
    assert_eq!(replay["input"]["source"], "recordings");
    assert_eq!(replay["input"]["frames_per_loop"], 20);
    assert_eq!(replay["input"]["requests"], 2);
    assert_eq!(replay["input"]["writer_workers"], 2);
    assert_eq!(replay["input"]["recording_capacity"], 3);
    assert_eq!(replay["saved_valid"], 1);
    assert_eq!(replay["rejected"], 1);
    assert!(replay["writers"][0]["timing"]["initial_store_ns"].is_u64());
    let second = run(&replay).join("simulation-0001.h5");
    let explicit = report(
        simulate(root, "third")
            .args(["--config", "test.toml", "--source"])
            .arg(&original[2].0)
            .arg("--source")
            .arg(&second),
    );
    assert_eq!(explicit["input"]["clips"], 2);
    assert_eq!(explicit["input"]["frames_per_loop"], 40);
    assert_eq!(explicit["saved_valid"], 1);
    assert_eq!(explicit["rejected"], 0);
    for (path, bytes) in original {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(root.join("test.toml")).unwrap(), TOML);
    assert!(!root.join("original").exists());
}

#[test]
fn refuse_an_existing_destination_and_do_not_replace_bad_inputs_with_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("test.toml"), TOML).unwrap();
    fs::write(root.join("bad.h5"), b"broken").unwrap();
    fs::create_dir(root.join("existing")).unwrap();
    fs::write(root.join("existing/simulation.toml"), b"keep").unwrap();
    for (output, args) in [
        ("existing", vec![]),
        ("new", vec!["--runtime", "missing.jsonl"]),
        ("new", vec!["--source", "bad.h5"]),
        ("new", vec!["--triggers-ms", "10,0"]),
        ("new", vec!["--runtime", "log", "--triggers-ms", "0"]),
    ] {
        let result = simulate(root, output)
            .args(["--config", "test.toml"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{result:?}");
    }
    assert_eq!(
        fs::read(root.join("existing/simulation.toml")).unwrap(),
        b"keep"
    );
    assert!(!root.join("new").exists());
    assert!(!root.join("original").exists());
}

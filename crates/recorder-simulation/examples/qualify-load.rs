//! Prepare a paced trial for `cam-recorder-simulated record --config DIR/session.toml`.
//! Set `CAMERA_PROGRAM` to the path of `cam-recorder-simulated-cameras`, `BOARD`
//! to `DIR/device` and `CAMERA_SCRIPT` to this example’s stdout. Without
//! `CAMERA_PROGRAM` the lightweight simulation ignores both other variables.
//!
//! Stop 20 or 600 seconds after Armed. Check `DIR/board` for `begin StartTriggers`,
//! `pulses off`, `acknowledgement low` and `closed`. Verify one or six accepted
//! requests respectively and a complete, valid HDF5 recording for each.
//! Close includes the time to export `DIR/timings.csv`. Require a successful
//! close and `complete=1` on the final line. This covers only the copied samples.
//! Cross-check the row count against deliveries and pulses before claiming
//! that every image was captured.
//! Each row uses the same monotonic clock. For each camera subtract transfer
//! from receipt for the fetch delay, or from copy end for the total delay.
//! Copy start minus slot request measures slot acquisition latency, including
//! locking, scheduling and making the slot writable. Only no_grant_waits
//! proves a missing grant. Finish covers revoking write access and building
//! the grant reply. Finished minus transfer ends before IPC to the recorder.
//! --poll-150 uses 150 us sleeps on empty simulated polls, instead of 250 us.
//! --cadence shortens empty polls near the next estimated receipt.
//! `--preview` only enables the service. Images use a compressible pattern
//! and there is no physical DMA.

use cam_recorder_camera_simulation::{Pace, Script, inventory};
use cam_recorder_config::DeclaredSession;
use std::{
    env,
    error::Error,
    fmt::Write as _,
    fs::{DirBuilder, File},
    io::{self, Write as _},
    os::unix::fs::DirBuilderExt,
    path::{Path, absolute},
    time::Duration,
};

const USAGE: &str = "qualify-load NEW_DIRECTORY 2|4 20|600 [--preview] [--poll-150|--cadence]";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory, count, seconds, extra @ ..] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let (extra, pace) = match extra {
        [rest @ .., flag] if flag == "--poll-150" => (rest, Pace::Measured150),
        [rest @ .., flag] if flag == "--cadence" => (rest, Pace::MeasuredCadence),
        _ => (extra, Pace::Measured),
    };
    let preview = match extra {
        [] => false,
        [flag] if flag == "--preview" => true,
        _ => return Err(USAGE.into()),
    };
    let count = count.to_str().ok_or(USAGE)?.parse()?;
    let seconds = seconds.to_str().ok_or(USAGE)?.parse()?;
    let script = prepare(Path::new(directory), count, seconds, preview, pace)?;
    io::stdout().lock().write_all(script.as_bytes())?;
    Ok(())
}

fn prepare(
    directory: &Path,
    count: u8,
    seconds: u16,
    preview: bool,
    pace: Pace,
) -> Result<String, Box<dyn Error>> {
    if !matches!(count, 2 | 4) {
        return Err(USAGE.into());
    }
    let requests: &[u64] = match seconds {
        20 => &[5],
        600 => &[50, 150, 250, 350, 450, 550],
        _ => return Err(USAGE.into()),
    };
    let mut found = inventory();
    let mut config = format!(
        r#"schema_version = 2

[hardware]
board_serial = "{}"
frame_rate_hz = 210
pulse_width_us = 12

[camera]
pixel_format = "Mono8"
roi = [0, 0, 2448, 2048]
exposure_time_us = 1000

[recording]
directory = "recordings"
filename = "clip-<recording:04>"
keyboard_enabled = false
front_gpio_enabled = true
auto_recovery = false
recording_capacity = 1
writer_workers = 1
gzip_compression_level = 4
pre_trigger_frames = 8
post_trigger_frames = 24

[preview]
enabled = {preview}
port = 0
"#,
        found.board.serial
    );
    let template = found.cameras[0].clone();
    found.cameras.clear();
    for connector in 1..=count {
        let mut camera = template.clone();
        camera.connector = connector;
        camera.channel = connector - 1;
        camera.serial = format!("synthetic-{connector}");
        writeln!(
            config,
            "\n[camera{connector}]\nhardware_id = \"{}\"",
            camera.serial
        )?;
        found.cameras.push(camera);
    }
    DeclaredSession::parse(config.as_bytes())?;

    let directory = absolute(directory)?;
    let board = directory.join("board");
    let script = Script {
        pace,
        inventory: Some(found),
        board: Some(board.to_str().ok_or("expected a UTF-8 path")?.to_owned()),
        front_input: requests
            .iter()
            .flat_map(|&at| {
                let time = Duration::from_secs(at);
                [(time, true), (time + Duration::from_millis(100), false)]
            })
            .collect(),
        ..Script::default()
    };
    DirBuilder::new().mode(0o700).create(&directory)?;
    File::create_new(directory.join("device"))?;
    File::create_new(board)?;
    File::create_new(directory.join("session.toml"))?.write_all(config.as_bytes())?;
    Ok(script.into_argument())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_model::PixelFormat;
    use std::fs;

    #[test]
    fn both_trials_match_the_discovered_cameras_and_requested_timing() {
        let root = tempfile::tempdir().unwrap();
        for (count, seconds, preview, requests) in [(2, 20, true, 1), (4, 600, false, 6)] {
            let dir = root.path().join(count.to_string());
            let argument = prepare(&dir, count, seconds, preview, Pace::Measured).unwrap();
            let script = Script::from_argument(&argument).unwrap();
            assert_eq!(script.pace, Pace::Measured);
            assert_eq!(script.front_input.len(), requests * 2);
            for (index, pair) in script.front_input.chunks_exact(2).enumerate() {
                let expected = if seconds == 20 {
                    5
                } else {
                    50 + 100 * index as u64
                };
                let rise = Duration::from_secs(expected);
                assert_eq!(
                    pair,
                    [(rise, true), (rise + Duration::from_millis(100), false)]
                );
            }
            assert_eq!(
                Path::new(script.board.as_ref().unwrap()),
                absolute(dir.join("board")).unwrap()
            );
            assert!(dir.join("device").is_file() && dir.join("board").is_file());
            let inventory = script.inventory.unwrap();
            let loaded = cam_recorder_config::load(&dir.join("session.toml")).unwrap();
            let settings = loaded.session.settings();
            assert_eq!(settings.hardware.board_serial, inventory.board.serial);
            assert_eq!(settings.recording.recording_capacity, 1);
            assert_eq!(settings.recording.writer_workers, 1);
            assert!(settings.recording.front_gpio_enabled && !settings.recording.auto_recovery);
            assert_eq!(settings.hardware.frame_rate_hz, 210.0);
            assert_eq!(settings.pixel_format, PixelFormat::Mono8);
            assert_eq!(settings.preview.enabled, preview);
            assert_eq!(settings.preview.port, 0);
            assert_eq!(settings.recording.window.pre_trigger_frames(), 8);
            assert_eq!(settings.recording.window.post_trigger_frames(), 24);
            assert_eq!(settings.cameras.len(), usize::from(count));
            assert_eq!(inventory.cameras.len(), settings.cameras.len());
            for (requested, found) in settings.cameras.values().zip(inventory.cameras) {
                assert_eq!(requested.hardware_id, found.serial);
                assert_eq!(
                    requested.settings.readout_region.to_array(),
                    [0, 0, 2448, 2048]
                );
            }
        }
    }

    #[test]
    fn an_existing_directory_is_untouched() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("session.toml");
        fs::write(&config, "keep").unwrap();
        assert!(prepare(root.path(), 4, 600, false, Pace::Measured).is_err());
        assert_eq!(fs::read_to_string(config).unwrap(), "keep");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

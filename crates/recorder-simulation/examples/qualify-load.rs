//! Prepare a simulated 210 Hz recording with two or four full-size Mono8 cameras.
//! Build both simulator binaries and the example in release mode. From the
//! workspace root, choose a fresh directory on disk and run the short trial.
//!
//! ```sh
//! cargo build --locked --release -p cam-recorder-simulated --bins --example qualify-load
//! bin=$(realpath "${CARGO_TARGET_DIR:-target}/release") || exit 1
//! dir=/var/tmp/recording-trial
//! script=$("$bin/examples/qualify-load" "$dir" 4 20 --preview) || exit 1
//! CAMERA_PROGRAM="$bin/cam-recorder-simulated-cameras" BOARD="$dir/device" \
//!     CAMERA_SCRIPT="$script" "$bin/cam-recorder-simulated" record --config "$dir/session.toml"
//! ```
//!
//! Stop with Ctrl+C 20 or 600 seconds after Armed. The simulated front input
//! rises at 5 seconds in the short trial and at 50, 150, 250, 350, 450 and
//! 550 seconds in the long trial. These times start when acquisition begins,
//! before Armed. Require one valid clip and one acknowledgement per request.
//! With `--preview`, connect a Live client to exercise image delivery.
//! The simulator uses a compressible pattern and a fixed poll interval, without DMA.
//! Never compare these as hardware timings. Without `CAMERA_PROGRAM`, the lightweight
//! simulator ignores `CAMERA_SCRIPT` and `BOARD`.
//!
//! To exercise both inputs, repeat a short trial with `--keyboard` appended.
//! Press Ctrl+R around 4.5 seconds after Armed, then again while the writer
//! owns the only slot. Check the session log for one keyboard acceptance and a
//! `writer_busy` refusal from each input, with no pulse or file for either refusal.
//! These depend on timing. If a request missed the busy interval, that run does
//! not establish refusal at capacity.
//!
//! Verify the final board state in `DIR/board` (pulses off, acknowledgement low,
//! closed). Close includes exporting `DIR/timings.csv`. Require a successful close
//! and `complete=1` on its final line. This covers only the copied samples.
//! Cross-check the row count against deliveries and pulses. Slot acquisition
//! includes locking and scheduling, so its duration alone cannot prove that
//! all slots were busy. To report the longest delays in nanoseconds, run
//!
//! ```sh
//! awk -F, 'NR > 1 && !/^#/ {
//!     if ($3-$2 > slot) slot = $3-$2
//!     if ($4-$3 > copy) copy = $4-$3
//!     for (i=5; i<=NF; i+=3) if ($i != "") {
//!         if ($(i+2)-$(i+1) > fetch) fetch = $(i+2)-$(i+1)
//!         if ($4-$(i+1) > total) total = $4-$(i+1)
//!     }
//! } END {
//!     print "slot", slot+0, "copy", copy+0, "receipt", fetch+0, "transfer to copy end", total+0
//! }' "$dir/timings.csv"
//! ```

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

const USAGE: &str = "qualify-load NEW_DIRECTORY 2|4 20|600 [--preview] [--keyboard]";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [directory, count, seconds, extra @ ..] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let (extra, keyboard) = match extra {
        [rest @ .., flag] if flag == "--keyboard" => (rest, true),
        _ => (extra, false),
    };
    let preview = match extra {
        [] => false,
        [flag] if flag == "--preview" => true,
        _ => return Err(USAGE.into()),
    };
    let count = count.to_str().ok_or(USAGE)?.parse()?;
    let seconds = seconds.to_str().ok_or(USAGE)?.parse()?;
    let script = prepare(Path::new(directory), count, seconds, preview, keyboard)?;
    io::stdout().lock().write_all(script.as_bytes())?;
    Ok(())
}

fn prepare(
    directory: &Path,
    count: u8,
    seconds: u16,
    preview: bool,
    keyboard: bool,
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
keyboard_enabled = {keyboard}
front_gpio_enabled = true
auto_recovery = false
recording_capacity = 1
writer_workers = 1
gzip_compression_level = 1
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
        pace: Pace::Measured,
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
            let keyboard = seconds == 20;
            let argument = prepare(&dir, count, seconds, preview, keyboard).unwrap();
            let script = Script::from_argument(&argument).unwrap();
            assert_eq!(script.pace, Pace::Measured);
            let (pairs, remainder) = script.front_input.as_chunks::<2>();
            assert!(remainder.is_empty());
            assert_eq!(pairs.len(), requests);
            for (index, &pair) in pairs.iter().enumerate() {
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
            assert_eq!(settings.recording.gzip_compression_level, 1);
            assert_eq!(settings.recording.keyboard_enabled, keyboard);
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
        assert!(prepare(root.path(), 4, 600, false, false).is_err());
        assert_eq!(fs::read_to_string(config).unwrap(), "keep");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

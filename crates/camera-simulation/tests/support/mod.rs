//! What the tests of both processes share.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{OpenRequest, RequestedCamera, StartCapture, StopCapture};
use cam_recorder_camera_simulation::{Board, Script};
use cam_recorder_config::{CameraSettings, Hardware};
use cam_recorder_images::{ImageLease, ImagePool, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat, ReadoutRegion};
use tempfile::TempDir;

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_cam-recorder-camera-simulation");
/// No test waits that long unless it fails.
pub const PATIENCE: Duration = Duration::from_secs(30);
pub const QUIET: Duration = Duration::from_millis(10);

pub const START: StartCapture = StartCapture {
    group_limit: Duration::from_millis(500),
    quiet: QUIET,
    pulse_reading_interval: Duration::from_millis(20),
    watch_front_input: false,
};
pub const STOP: StopCapture = StopCapture {
    limit: Duration::from_secs(5),
};

/// Small cameras of different sizes at 200 Hz.
pub fn request(cameras: usize) -> OpenRequest {
    let cameras = CameraName::ALL.into_iter().take(cameras);
    let cameras = cameras.enumerate().map(|(index, name)| {
        let height = 20 + index as u64;
        let settings = CameraSettings {
            readout_region: ReadoutRegion::new(4, 8, 40, height).unwrap(),
            exposure_time_us: 300.0 + index as f64,
            gain_db: 1.5,
            black_level: 0.25,
            gamma: 1.0,
            reverse_horizontal: false,
            reverse_vertical: true,
        };
        let hardware_id = format!("synthetic-{}", index + 1);
        let camera = RequestedCamera {
            hardware_id,
            settings,
        };
        (name, camera)
    });
    OpenRequest {
        hardware: Hardware {
            board_serial: "synthetic-board".to_owned(),
            frame_rate_hz: 200.0,
            pulse_width_us: 20.0,
            frame_trigger_output_enabled: true,
        },
        pixel_format: PixelFormat::Mono12,
        cameras: cameras.collect(),
        front_gpio_board_index: 0,
    }
}

pub fn pool(layout: SlotLayout, slots: u32) -> ImagePool {
    ImagePool::allocate(layout, slots.try_into().unwrap(), 1 << 30).unwrap()
}

/// Checks every sample of a group. `pulses` has the expected pulse of each camera.
pub fn assert_images(images: &ImageLease, pulses: &BTreeMap<CameraName, u64>) {
    assert!(images.cameras().iter().eq(pulses.keys()));
    for (&camera, &pulse) in pulses {
        let image = images.image(camera).unwrap();
        let shape = image.shape();
        let mut stored = vec![0; shape.bytes()];
        image.copy_rows(0..shape.height(), &mut stored);
        let expected = cam_recorder_camera_simulation::stored(camera, pulse, shape);
        assert!(
            stored == expected,
            "{camera} has another image than {pulse}"
        );
    }
}

/// A directory with the file that stands for the board.
pub struct Bench {
    directory: TempDir,
}

impl Bench {
    pub fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn board_file(&self) -> PathBuf {
        self.path("board")
    }

    pub fn script(&self) -> Script {
        Script {
            board: Some(self.board_file().to_str().unwrap().to_owned()),
            ..Script::default()
        }
    }

    pub fn board(&self) -> Board {
        read(&self.board_file())
    }

    /// Lets the board be as a killed process left it.
    pub fn leave_outputs_on(&self) {
        let board = self.script().board.unwrap();
        std::fs::write(
            board,
            "pulses on\nacknowledgement high\ntrigger output follows the pulses\n",
        )
        .unwrap();
        assert!(!self.board().is_safe());
    }

    pub fn wait_for_board(&self, what: &str, condition: impl Fn(&Board) -> bool) -> Board {
        eventually(what, || Some(self.board()).filter(&condition))
    }
}

fn read(path: &Path) -> Board {
    // Before the first process opened it there is no file.
    Board::read(path).unwrap_or_default()
}

pub fn eventually<T>(what: &str, mut attempt: impl FnMut() -> Option<T>) -> T {
    let give_up = Instant::now() + PATIENCE;
    loop {
        if let Some(result) = attempt() {
            return result;
        }
        assert!(Instant::now() < give_up, "{what} did not happen");
        thread::sleep(Duration::from_millis(1));
    }
}

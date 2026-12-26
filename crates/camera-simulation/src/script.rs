use std::{fmt::Write, time::Duration};

use cam_recorder_camera_protocol::{Input, Malformed, Wire, wire_enum, wire_struct};
use cam_recorder_model::CameraName;

/// What the simulated cameras do.
///
/// The default is cameras without any fault that deliver as fast as the recorder
/// takes their images. Pulses are counted from 1 over the life of the process.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Script {
    pub pace: Pace,
    /// Serial numbers of cameras that do not answer.
    pub absent: Vec<String>,
    /// Settings that read back with another value. A difference above
    /// [`TOLERANCE`](crate::TOLERANCE) is refused, as by real cameras.
    pub different_settings: Vec<DifferentSetting>,
    pub incidents: Vec<Incident>,
    /// What happens in a call, each time it is made and before it has an effect.
    pub faults: Vec<(Step, Fault)>,
    /// Levels of the front input with their time since the start of the capture.
    /// It is low before the first one.
    pub front_input: Vec<(Duration, bool)>,
    /// A file that stands for the board, see [`Board`](crate::Board).
    pub board: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pace {
    /// The next pulse comes when somebody waits for an image. No image is lost,
    /// however slow the computer is. The timestamps follow the frame rate, and not
    /// the time that has passed.
    #[default]
    WhenTaken,
    /// Pulses follow the clock, and images are lost when all buffers are occupied.
    RealTime,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DifferentSetting {
    pub camera: CameraName,
    pub setting: Setting,
    pub value: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    ExposureTime,
    Gain,
    BlackLevel,
    Gamma,
    Width,
    Height,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Incident {
    /// The camera makes no image for this pulse, and its numbers do not show it.
    SkippedPulse { camera: CameraName, pulse: u64 },
    /// The driver loses the image and counts it.
    LostImage { camera: CameraName, pulse: u64 },
    /// The transfer ends later than usual.
    LateImage {
        camera: CameraName,
        pulse: u64,
        by: Duration,
    },
    /// The camera delivers nothing from this pulse on.
    Silent { camera: CameraName, from_pulse: u64 },
}

/// A call of the recorder's side to the cameras.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Open,
    StartAcquisition,
    StartTriggers,
    /// Taking the image of this pulse from the driver.
    TakeImage {
        camera: CameraName,
        pulse: u64,
    },
    StopTriggers,
    StopAcquisition,
    RaiseAcknowledgement,
    LowerAcknowledgement,
    ReadFrontInput,
    ReadCounters,
    Close,
    CleanUp,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// The call never returns.
    Hang,
    /// The process ends with SIGABRT.
    Crash,
    /// The call fails with this text. Reading the counters cannot fail.
    Fail(String),
    /// The call takes this much longer.
    Slow(Duration),
    /// The vendor's library writes this many bytes to standard output and to
    /// standard error.
    Print(u64),
}

wire_struct!(Script {
    pace,
    absent,
    different_settings,
    incidents,
    faults,
    front_input,
    board,
});
wire_enum!(Pace { 1 => WhenTaken, 2 => RealTime });
wire_struct!(DifferentSetting {
    camera,
    setting,
    value,
});
wire_enum!(Setting {
    1 => ExposureTime,
    2 => Gain,
    3 => BlackLevel,
    4 => Gamma,
    5 => Width,
    6 => Height,
});
wire_enum!(Incident {
    1 => SkippedPulse { camera, pulse },
    2 => LostImage { camera, pulse },
    3 => LateImage { camera, pulse, by },
    4 => Silent { camera, from_pulse },
});
wire_enum!(Step {
    1 => Open,
    2 => StartAcquisition,
    3 => StartTriggers,
    4 => TakeImage { camera, pulse },
    5 => StopTriggers,
    6 => StopAcquisition,
    7 => RaiseAcknowledgement,
    8 => LowerAcknowledgement,
    9 => ReadFrontInput,
    10 => ReadCounters,
    11 => Close,
    12 => CleanUp,
});
wire_enum!(Fault {
    1 => Hang,
    2 => Crash,
    3 => Fail(text),
    4 => Slow(time),
    5 => Print(bytes),
});

impl Script {
    /// The first argument of the simulated camera program.
    pub fn into_argument(self) -> String {
        let mut bytes = Vec::new();
        self.put(&mut bytes);
        bytes.iter().fold(String::new(), |mut text, byte| {
            // Writing to a text cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        })
    }

    pub fn from_argument(text: &str) -> Result<Self, Malformed> {
        let digits = text.as_bytes().chunks(2);
        let bytes: Option<Vec<u8>> = digits
            .map(|pair| u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok())
            .collect();
        Input::new(&bytes.ok_or(Malformed("a digit"))?).whole()
    }
}

use std::{fmt::Write, time::Duration};

use cam_recorder_camera_protocol::{Input, Inventory, Malformed, Wire, wire_enum, wire_struct};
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
    /// A camera whose acquisition speed must be respected at open. By default
    /// scripts can also simulate rates far above what the hardware can reach.
    pub acquisition_limit_hz: Option<(CameraName, f64)>,
    pub incidents: Vec<Incident>,
    pub faults: Vec<PlannedFault>,
    /// Levels of the front input with their time since the start of the capture.
    /// It is low before the first one.
    pub front_input: Vec<(Duration, bool)>,
    /// Lets the front input change its level each time this has passed, as a loose
    /// contact would. `front_input` means nothing then.
    pub front_input_flutter: Option<Duration>,
    /// What a search for cameras finds. `None` is [`inventory`](crate::inventory).
    pub inventory: Option<Inventory>,
    /// A file that stands for the board, see [`Board`](crate::Board).
    pub board: Option<String>,
    /// Lets several processes use the board at once, as the driver of a real board does.
    pub board_is_shared: bool,
    /// Optional scripts for subsequent opens on this board, encoded by
    /// [`Script::into_argument`]. Discovery and cleanup use the original script.
    /// Each later open adds its zero-based index times 2^24 to the pulse in
    /// the image pattern, leaving the camera and board counters unchanged.
    pub later_opens: Vec<String>,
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
    /// As RealTime, with copy timings saved next to the simulated board on close.
    Measured,
    /// Same measurement with a shorter sleep in the simulator's empty poll loop.
    Measured150,
    /// Poll more often only near the next expected image.
    MeasuredCadence,
}

impl Pace {
    pub(crate) fn follows_clock(self) -> bool {
        self != Self::WhenTaken
    }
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
    /// The packet for this pulse is lost. The camera makes no image, its numbers do
    /// not show it, and the board counts a missing acknowledgement.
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
    /// The cameras answer only the pulses with an odd number. Nothing else shows
    /// it. Real cameras do this if they make more images than the link can carry.
    HalfRate,
    /// The camera delivers an image without a pulse this long after each start of the
    /// acquisition.
    StrayImage { camera: CameraName, after: Duration },
    /// Something else sends pulses during every acquisition, whatever the generator
    /// was asked to do.
    ForeignPulses,
    /// With real-time pacing, the foreign clock starts this long after
    /// acquisition unless local triggers start first. Its first pulse follows
    /// one period later.
    DelayedForeignPulses { by: Duration },
    /// The driver loses one more image of the camera, 5 ms after the pulses were
    /// stopped.
    LostAfterStop { camera: CameraName },
    /// The image of this pulse has one byte less than it should.
    ShortImage { camera: CameraName, pulse: u64 },
    /// The driver delivers the image of this pulse with
    /// [`TRANSFER_ERROR`](crate::TRANSFER_ERROR).
    CorruptImage { camera: CameraName, pulse: u64 },
    /// The counter of the pulses cannot be read while they come.
    NoPulseCount,
    /// The camera counts this many errors of its connection for each pulse, and loses
    /// nothing.
    LinkErrors { camera: CameraName, per_pulse: u64 },
    /// Reading the counter of the pulses takes so long while they come.
    SlowPulseCount { by: Duration },
}

/// A call of the recorder's side to the cameras.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Open,
    StartAcquisition,
    StartTriggers,
    /// Looking for an image, whether there is one or not, after this many of the camera.
    WaitImage {
        camera: CameraName,
        taken: u64,
    },
    /// Taking the image of this pulse from the driver.
    TakeImage {
        camera: CameraName,
        pulse: u64,
    },
    /// Giving the buffer of this pulse back.
    ReleaseImage {
        camera: CameraName,
        pulse: u64,
    },
    ReadLostImages {
        camera: CameraName,
    },
    /// Asking the driver how many images wait for the recorder.
    ReadWaitingImages {
        camera: CameraName,
    },
    ReadPulseCount,
    StopTriggers,
    StopAcquisition,
    RaiseAcknowledgement,
    LowerAcknowledgement,
    ReadFrontInput,
    ReadCounters,
    ReadLinkErrors {
        camera: CameraName,
    },
    GroundTriggerOutput,
    Close,
    CleanUp,
    Discover,
    Identify,
    /// Setting all outputs to ground, right after the board was opened.
    MakeSafe,
}

/// A fault and when it happens.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedFault {
    pub step: Step,
    pub fault: Fault,
    pub moment: Moment,
    /// How many such calls go well before the first one that does not.
    pub after: u32,
    /// How many times it happens. `None` is always.
    pub times: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    /// The call has no effect if it fails.
    BeforeEffect,
    /// The call has done its work, as if only its readback failed.
    AfterEffect,
}

impl PlannedFault {
    /// Happens in each such call, before it has an effect.
    pub fn new(step: Step, fault: Fault) -> Self {
        Self {
            step,
            fault,
            moment: Moment::BeforeEffect,
            after: 0,
            times: None,
        }
    }

    pub fn after_effect(self) -> Self {
        Self {
            moment: Moment::AfterEffect,
            ..self
        }
    }

    pub fn after(self, calls: u32) -> Self {
        Self {
            after: calls,
            ..self
        }
    }

    pub fn times(self, times: u32) -> Self {
        Self {
            times: Some(times),
            ..self
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Fault {
    /// The call never returns. Other calls still work.
    Hang,
    /// The call never returns, and neither does any later call. A library that
    /// holds its lock while it hangs behaves like this.
    HangWithLock,
    Panic,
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
    acquisition_limit_hz,
    incidents,
    faults,
    front_input,
    front_input_flutter,
    inventory,
    board,
    board_is_shared,
    later_opens,
});
wire_enum!(Pace { 1 => WhenTaken, 2 => RealTime, 3 => Measured, 4 => Measured150, 5 => MeasuredCadence });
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
    5 => HalfRate,
    6 => StrayImage { camera, after },
    7 => ForeignPulses,
    8 => LostAfterStop { camera },
    9 => ShortImage { camera, pulse },
    10 => CorruptImage { camera, pulse },
    11 => NoPulseCount,
    12 => LinkErrors { camera, per_pulse },
    13 => SlowPulseCount { by },
    14 => DelayedForeignPulses { by },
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
    13 => WaitImage { camera, taken },
    14 => ReleaseImage { camera, pulse },
    15 => ReadLostImages { camera },
    16 => ReadPulseCount,
    17 => ReadLinkErrors { camera },
    18 => GroundTriggerOutput,
    19 => Discover,
    20 => MakeSafe,
    21 => ReadWaitingImages { camera },
    22 => Identify,
});
wire_struct!(PlannedFault {
    step,
    fault,
    moment,
    after,
    times,
});
wire_enum!(Moment { 1 => BeforeEffect, 2 => AfterEffect });
wire_enum!(Fault {
    1 => Hang,
    2 => Crash,
    3 => Fail(text),
    4 => Slow(time),
    5 => Print(bytes),
    6 => HangWithLock,
    7 => Panic,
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

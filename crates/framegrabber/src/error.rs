//! Errors of the library in the words of the recorder.

use std::{collections::BTreeMap, fmt::Display};

use basler_framegrabber::{
    Camera, Error, Operation,
    parameter::{FRONT_INPUTS, FRONT_OUTPUT_0, FRONT_OUTPUT_1},
};
use cam_recorder_camera_protocol::{CameraError, FailedImage, ImageStatus};
use cam_recorder_model::CameraName;

// The camera program does not know which recorder the shell would start.
const REBUILD: &str = "Run the installed cam-recorder by its full path with `self update --cameras` \
                       to rebuild the camera program with the SDK";

const CHECK_CABLES: &str =
    "check the plugs and cables of all cameras and that no other program uses them";

/// These belong to the whole board, whichever channel an error names.
const FRONT_CONNECTOR: [&str; 3] = [
    FRONT_INPUTS.name(),
    FRONT_OUTPUT_0.name(),
    FRONT_OUTPUT_1.name(),
];

/// The cameras by DMA channel, which is all that an error of the library names.
#[derive(Clone, Debug, Default)]
pub struct Channels(pub BTreeMap<u32, CameraName>);

impl Channels {
    pub fn all(&self) -> impl Iterator<Item = u32> {
        self.0.keys().copied()
    }

    pub fn of(&self, camera: CameraName) -> Option<u32> {
        let mut channels = self.0.iter();
        channels.find_map(|(&channel, &name)| (name == camera).then_some(channel))
    }

    pub fn error(&self, error: Error) -> CameraError {
        let camera = |channel: u32, parameter: &str| {
            let is_board = FRONT_CONNECTOR.contains(&parameter);
            self.0.get(&channel).copied().filter(|_| !is_board)
        };
        let owner =
            |channel, parameter| camera(channel, parameter).map_or("board", CameraName::as_str);
        match error {
            Error::Readback {
                channel,
                parameter,
                requested,
                actual,
                ..
            } => CameraError::SettingDiffers {
                camera: camera(channel, parameter),
                setting: parameter.to_owned(),
                requested: requested.to_string(),
                actual: actual.to_string(),
            },
            Error::LayoutMismatch {
                channel,
                expected,
                actual,
            } => CameraError::SettingDiffers {
                camera: self.0.get(&channel).copied(),
                setting: "image layout at start".to_owned(),
                requested: expected.to_string(),
                actual: actual.to_string(),
            },
            Error::Rejected {
                channel,
                parameter,
                requested,
                fault,
            } => CameraError::failed(format_args!(
                "could not set {} parameter {parameter} to {requested}: {fault}",
                owner(channel, parameter)
            )),
            Error::Unreadable {
                channel,
                parameter,
                fault,
            } => CameraError::failed(format_args!(
                "could not read {} parameter {parameter}: {fault}",
                owner(channel, parameter)
            )),
            Error::MissingCameras { missing, .. } => CameraError::CamerasMissing { missing },
            Error::BuiltWithoutSdk => CameraError::failed(format_args!(
                "this camera program was built without the Framegrabber SDK, so it cannot use \
                 cameras. {REBUILD}"
            )),
            Error::UnsupportedSdk { version } => CameraError::failed(format_args!(
                "unsupported Framegrabber SDK {version}. Please install Framegrabber SDK 5.11.10 \
                 or later and set BASLER_FG_SDK_DIR to its absolute path. {REBUILD}"
            )),
            Error::UnsupportedBoard { model } => CameraError::failed(format_args!(
                "unsupported frame grabber {model}. Please use an imaWorx CXP-12 Quad"
            )),
            Error::AmbiguousCameras => CameraError::failed(
                "the assignment of cameras to channels is ambiguous. Check the cables and run \
                 `cam-recorder list` with one camera at a time to check its serial number and connector",
            ),
            Error::BoardCount { found } if found == "0" => CameraError::failed(
                "no frame grabber found, check that it is plugged in and that its driver is loaded",
            ),
            Error::BoardCount { found } => CameraError::failed(format_args!(
                "expected one frame grabber, found {found}, remove the others from the computer"
            )),
            Error::Driver {
                channel: Some(channel),
                fault,
            } if fault.operation == Operation::ConnectCamera => {
                CameraError::failed(self.name_channels(format!(
                    "the camera on DMA channel {channel} does not connect, {CHECK_CABLES} ({fault})"
                )))
            }
            Error::CameraConnections { mut failures } => {
                // Both channel diagnostics must fit the 2000-byte protocol field.
                for (_, fault) in &mut failures {
                    let text = &mut fault.message;
                    if text.len() > 800 {
                        text.truncate(text.floor_char_boundary(800));
                        text.push('…');
                    }
                }
                let error = Error::CameraConnections { failures };
                CameraError::failed(self.name_channels(format!(
                    "the cameras do not connect, {CHECK_CABLES} ({error})"
                )))
            }
            other => CameraError::failed(self.name_channels(other.to_string())),
        }
    }

    /// The facts of an image that the library could not deliver.
    pub fn failed_image(&self, error: Error) -> FailedImage {
        let (number, status, error_code) = image_facts(&error);
        FailedImage {
            number,
            status,
            error_code,
            error: self.error(error),
        }
    }

    /// The other texts name a camera only by its channel.
    fn name_channels(&self, text: String) -> String {
        let cameras = self.0.iter();
        cameras.fold(text, |text, (&channel, camera)| {
            name_channel(&text, channel, camera)
        })
    }
}

/// An error in reading a camera that has no name yet, only its serial number.
pub fn of_found(camera: &Camera, error: Error) -> CameraError {
    let name = format!("camera {}", camera.serial);
    match error {
        Error::Unreadable {
            parameter, fault, ..
        } => CameraError::failed(format_args!(
            "could not read {name} parameter {parameter}: {fault}"
        )),
        other => CameraError::failed(name_channel(&other.to_string(), camera.dma, &name)),
    }
}

fn name_channel(text: &str, channel: u32, camera: impl Display) -> String {
    text.replace(
        &format!("DMA channel {channel}"),
        &format!("{camera} (DMA channel {channel})"),
    )
}

fn image_facts(error: &Error) -> (Option<u64>, ImageStatus, Option<i32>) {
    match error {
        Error::TransferSize { number, .. } => (Some(*number), ImageStatus::Incomplete, None),
        Error::MissingTimestamp { number, .. } => (Some(*number), ImageStatus::FailedBuffer, None),
        Error::Discontinuity { actual, .. } => (Some(*actual), ImageStatus::FailedBuffer, None),
        Error::Driver { fault, .. } | Error::BufferNotReturned { fault, .. } => {
            (None, ImageStatus::FailedBuffer, Some(fault.code))
        }
        Error::BoardUnusable { cause }
        | Error::Cleanup {
            cause: Some(cause), ..
        } => image_facts(cause),
        _ => (None, ImageStatus::FailedBuffer, None),
    }
}

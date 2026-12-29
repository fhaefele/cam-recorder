//! What the recorder and the camera process say to each other.
//!
//! The camera process is the only one that calls the library of the camera
//! vendor. Nothing here names a type of that library, so the recorder builds and
//! runs without it.
//!
//! # Conversation
//!
//! Each camera process has one pair of connected Unix sockets. Both sides first
//! send a [`Hello`] with their version. Then the recorder sends [`ToCameras`] and
//! the camera process [`FromCameras`], each as its length and its bytes. A
//! cleanup process only sends [`FromCameras::CleanedUp`], and a process that looks
//! for cameras only [`FromCameras::Found`].
//!
//! | Exchange | Kind | Reason |
//! | --- | --- | --- |
//! | survey, open, take the pool, start, stop, return the pool, close | request and answer | The recorder must know the result before it continues, and it limits the time. |
//! | acknowledgement high and low | request and answer | Whether and when the output changed belongs to the recording. |
//! | grants | stream | A lost grant is impossible, and a wrong one ends the process. An answer would only add delay. |
//! | groups, counters, pulses, front input, faults | stream | They come from the hardware, not from a question. Asking for each group would cost a round trip per frame. |
//!
//! # One connection
//!
//! Everything shares one socket, because its order carries meaning. The answer
//! that the pool was dropped has to come after all groups in it, and with a
//! second socket nobody could tell. A message cannot delay a group noticeably:
//! it has at most [`MAX_MESSAGE_BYTES`], and an answer is sent when it is known
//! and holds nothing while the cameras work on it.
//!
//! # Time limits
//!
//! The recorder's clock limits every wait. No message can ask the driver of the
//! frame grabber for a time limit of its own, because its expiry can stop the
//! whole computer.

mod buffers;
mod capacity;
mod framing;
mod hello;
mod inventory;
mod messages;
mod program;
mod time;
mod wire;

pub use buffers::{MOST_IMAGE_BYTES, driver_buffers};
pub use capacity::{
    BoardConnection, CameraLimits, PciLink, RATE_MARGIN, TooMuchData, camera_link_rate_hz,
    check_camera_link,
};
pub use framing::{MAX_MESSAGE_BYTES, MessageReader, MessageTooLong, ReadError, encode, send_all};
pub use hello::{Hello, VERSION, WrongHello};
pub use inventory::{
    BLACK_LEVEL_STEP, BOARD_MODELS, CAMERA_MODEL, CameraState, CurrentSettings, Discovery,
    EXPOSURE_STEP_US, Fact, FoundCamera, Inventory, SettingRange, SettingRanges, TRANSFER_CLOCK_HZ,
    TriggerRouting, board_serial, check_camera_model,
};
pub use messages::{
    BoardFacts, BoundaryReading, CameraCounters, CameraError, CameraFacts, CaptureEnd,
    CaptureFault, CaptureStart, CompletedGroup, CounterReading, CounterReport, Deliveries,
    FailedImage, Frame, FrameFacts, FromCameras, ImageStatus, InputSample, LINK_ERRORS_LIMIT,
    LinkErrorRise, OpenRefusal, OpenRequest, Opened, PulseReading, QuietBoundaries,
    RejectedSettings, ReleaseReport, RequestedCamera, SLOT_WAIT_THRESHOLD, StartCapture,
    StopCapture, SwitchError, Switched, ToCameras,
};
pub use program::{ExitReason, IDENTITIES_ARGUMENT, Role};
pub use time::MonotonicNanos;
pub use wire::{Input, Malformed, Schema, Wire};

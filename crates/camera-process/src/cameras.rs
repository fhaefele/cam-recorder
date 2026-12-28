use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use cam_recorder_camera_protocol::{
    CameraCounters, CameraError, Discovery, FailedImage, Frame, FrameFacts, Inventory,
    MonotonicNanos, OpenRequest, Opened, RejectedSettings, ReleaseReport,
};
use cam_recorder_model::CameraName;

use crate::link_errors::LinkErrorCounts;

/// Access to a frame grabber that was not opened yet.
///
/// Each method uses it up, because a process can open the board only once.
pub trait CameraDriver: Send + 'static {
    type Cameras: Cameras;
    /// A grounded board held while the recorder checks its inventory.
    type Survey;

    /// Opens the actual board and reads its full inventory without applying any
    /// settings to the cameras. The outputs must be known to be low on success.
    fn survey(self) -> Result<(Self::Survey, Inventory), OpenFailure>;

    /// Completes an opening after the recorder approved the original request.
    /// On failure, returns the release report for the board that was held.
    fn configure(
        survey: Self::Survey,
        request: &OpenRequest,
    ) -> Result<(Self::Cameras, Opened), OpenFailure>;

    /// Gives back a surveyed board without applying settings.
    fn close_survey(survey: Self::Survey) -> ReleaseReport;

    /// How long [`open`](Self::open) can take if it still comes to an end, also when parts
    /// of it have to be repeated. After this time it counts as hanging.
    const LONGEST_OPENING: Duration;

    /// Finds the board and the cameras and applies all settings.
    ///
    /// Stopping the pulses and lowering the acknowledgement is the first thing that it does
    /// with the board, before it looks for the cameras, because an earlier process may have
    /// left both on. Only what cannot be asked while the board is open comes before. If the
    /// recorder ends in the meantime, the process waits for this call up to
    /// [`LONGEST_OPENING`](Self::LONGEST_OPENING).
    ///
    /// On success the pulses are stopped, the acknowledgement is low, and every
    /// setting was read back and accepted. A value that is not close enough to the
    /// requested one is [`CameraError::SettingDiffers`]. The transfer clock must
    /// count nanoseconds.
    fn open(self, request: &OpenRequest) -> Result<(Self::Cameras, Opened), OpenFailure>;

    /// Opens the board without cameras, stops the generator, lowers all outputs
    /// and gives the board back. Each step is tried even if another one fails.
    fn clean_up(self) -> ReleaseReport;

    /// Opens the board with all cameras that answer, reads how they are set and
    /// gives the board back. It writes no setting of a camera, but opening stops the
    /// pulses, lowers the outputs and resets the trigger settings of the board. A board
    /// without cameras is no error.
    fn discover(self) -> Discovery;

    /// A search for identities alone can skip connecting and querying each camera.
    /// The same grounding, release and reporting obligations apply.
    fn identities(self) -> Discovery;
}

/// The cameras could not be set up, and the board was given back.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenFailure {
    pub error: CameraError,
    /// Available only after a complete settings readback.
    pub readback: Option<Box<RejectedSettings>>,
    /// The state of pulses and outputs, or `None` if the board was not opened. Its
    /// outputs are as somebody else left them then, which can also be on.
    pub released: Option<Box<ReleaseReport>>,
}

/// Measurements from one successful group in a simulated capture.
/// All times use the same monotonic clock as the delivered frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeliveryTiming {
    pub requested: u64,
    pub retries: u64,
    pub last_retry: u64,
    pub started: u64,
    pub ended: u64,
    pub finishing: u64,
    pub finished: u64,
}

/// Open cameras that share one trigger generator.
///
/// Several threads use them at once. A call may block for as long as the
/// hardware takes, but it must not keep others waiting that concern something
/// else. In particular the acknowledgement, the front input and the images do not
/// wait for each other or for a camera setting.
///
/// # What nobody may do
///
/// No implementation may let the driver limit a wait for an image. The limit is
/// infinite and is checked before each start, because its expiry can stop the
/// whole computer.
///
/// # Order of calls
///
/// Acquisition starts while the pulses are stopped, and then the pulses start.
/// At a stop the pulses end first. No image is held and no thread waits for one
/// when acquisition stops. The process ends itself if a call does not return, so
/// no call can be cancelled.
///
/// # Outputs
///
/// After an error the level of an output counts as unknown, whatever the call did.
/// It is then switched off, again and again for a short time, and the process ends
/// if that does not succeed. A program that is run for this has to be started with
/// [`tool`](crate::tool).
///
/// Once a call that switches an output has returned, it must have no later effect, also
/// if it returned an error. Otherwise it could switch the output on after another call
/// has switched it off, and nobody would notice.
pub trait Cameras: Send + Sync + Sized + 'static {
    type Image<'a>: CapturedImage
    where
        Self: 'a;

    /// The hardware build compiles out the simulator's extra clock reads.
    const SUPPORTS_COPY_TIMING: bool = false;

    fn measure_copies(&self) -> bool {
        false
    }

    /// The delivery thread must never allocate or wait for I/O here.
    fn copied_group(
        &self,
        _capture: u64,
        _timing: DeliveryTiming,
        _frames: &BTreeMap<CameraName, Frame>,
    ) {
    }

    /// Starts acquisition on all cameras. Image numbers start again at 1. After an
    /// error [`Self::stop_acquisition`] is called.
    fn start_acquisition(&self) -> Result<(), CameraError>;

    /// Stops acquisition on all cameras, also on those that never started. Does
    /// nothing if it is stopped already.
    fn stop_acquisition(&self) -> Result<(), CameraError>;

    /// Starts the generator and reads its state back.
    fn start_triggers(&self) -> Result<(), CameraError>;

    /// Stops all generators and reads their state back. It can be called at any
    /// time and on any thread, also while another call hangs.
    fn stop_triggers(&self) -> Result<(), CameraError>;

    /// Takes the oldest image of a camera.
    ///
    /// Without an image it waits, and returns `None` at the deadline. This must be
    /// a deadline of the implementation's own polling. An image that is there at
    /// the deadline is still returned.
    ///
    /// An image that cannot be used is an error with its facts, and its buffer is
    /// given back.
    fn wait_image(
        &self,
        camera: CameraName,
        deadline: Instant,
    ) -> Result<Option<Self::Image<'_>>, FailedImage>;

    /// Images that wait to be taken.
    fn waiting_images(&self, camera: CameraName) -> Result<u64, CameraError>;

    /// Images since the start that the driver discarded because all buffers were
    /// occupied.
    fn lost_images(&self, camera: CameraName) -> Result<u64, CameraError>;

    /// The counter of the generator that all cameras listen to.
    fn pulse_count(&self) -> Result<u64, CameraError>;

    fn counters(&self, camera: CameraName) -> CameraCounters;

    /// Reads the counters for errors of the connection that the camera has itself.
    ///
    /// This is only called while no pulses come and no image is on its way, and pulses start
    /// only after it has returned. It sends commands over the connection that also
    /// carries the triggers. An error means that nothing is known, and is no fault.
    fn link_errors(&self, camera: CameraName) -> Result<LinkErrorCounts, CameraError>;

    /// The level of the front input for recording requests.
    fn front_input(&self) -> Result<bool, CameraError>;

    /// Sets the acknowledgement output and reads it back. It can be called at any
    /// time and on any thread, also while another call hangs.
    fn set_acknowledgement(&self, high: bool) -> Result<(), CameraError>;

    /// Puts the output to ground that passes the pulses on to other devices, and reads it back.
    /// It can be called at any time and on any thread, also while another call hangs. The
    /// output stays there until the cameras are closed.
    fn ground_trigger_output(&self) -> Result<(), CameraError>;

    /// Gives cameras and board back. Pulses, acquisition and both outputs were
    /// switched off before, but that may have failed.
    fn close(self) -> Result<(), CameraError>;
}

/// An image in the memory that the board wrote it to.
///
/// It occupies one of the driver's buffers until it is released or dropped.
pub trait CapturedImage: Send + Sync {
    /// Everything but the time of receipt and the wait for it, which the caller knows.
    fn facts(&self) -> ImageFacts;

    /// The bytes as [`ImageWriter::fill`](cam_recorder_images::ImageWriter::fill)
    /// expects them.
    fn pixels(&self) -> &[u8];

    /// Gives the buffer back to the driver.
    fn release(self) -> Result<(), CameraError>;
}

/// See [`FrameFacts`] for the meaning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageFacts {
    pub number: u64,
    pub transferred_ns: u64,
    pub missing_before: u64,
    pub lost: u64,
}

impl ImageFacts {
    pub(crate) fn received_at(self, received: MonotonicNanos, waited: Duration) -> FrameFacts {
        FrameFacts {
            number: self.number,
            transferred_ns: self.transferred_ns,
            received,
            waited,
            missing_before: self.missing_before,
            lost: self.lost,
        }
    }
}

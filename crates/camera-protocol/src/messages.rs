use std::{collections::BTreeMap, error::Error, fmt, time::Duration};

use cam_recorder_config::{CameraSettings, Hardware, Readback, Settings};
use cam_recorder_images::{FilledSlot, Grant, ImageShape, SlotLayout};
use cam_recorder_model::{CameraName, PixelFormat};

use crate::{CameraLimits, Discovery, Inventory, MonotonicNanos, wire_enum, wire_struct};

/// What the recorder sends.
///
/// Each kind of request has at most one answer outstanding. Another one of the same
/// kind before the answer ends the process. A `Start` before the answer to a `Stop` is
/// refused. `Grants`, `LowerAcknowledgement` and `Alive` have none, and `FindBoundary` can be
/// sent again without one.
#[derive(Debug, PartialEq)]
pub enum ToCameras {
    /// Optional first request. Connect for inventory and keep the board open,
    /// without applying the requested settings. Answered by [`FromCameras::Surveyed`].
    /// After success [`Self::Open`] must repeat the same request. After a
    /// refusal the recorder must close the process.
    Survey(OpenRequest),
    /// Answered by [`FromCameras::Opened`]. A process can do this once.
    Open(OpenRequest),
    /// The bytes of [`ImagePool::send_to`](cam_recorder_images::ImagePool::send_to)
    /// follow directly. Answered by [`FromCameras::PoolTaken`]. The process must
    /// not have a pool.
    TakePool {
        /// The recorder gives each handover another number. The answers repeat it, so that
        /// none can be taken for that of another handover.
        handover: u64,
    },
    /// Slots that may be filled. Those that arrive while the process has no pool
    /// are discarded.
    Grants(Vec<Grant>),
    /// Answered by [`FromCameras::Started`] when the pulses run and every camera has
    /// delivered its first image, or some time for that has passed. The first groups can
    /// arrive before that. The recorder numbers attempts in increasing order
    /// from one on each connection, including retries of a failed start.
    Start(u64, StartCapture),
    /// Stops the pulses, and later the acquisition. Answered by
    /// [`FromCameras::Stopped`], after all groups. The acknowledgement is not a part of
    /// the capture: one for its last recording may be raised after this answer. It ends
    /// after its length, or at `Close`.
    Stop(StopCapture),
    /// Asks for the pool while no capture runs. Answered by
    /// [`FromCameras::PoolReturned`].
    ReturnPool,
    /// Raises the acknowledgement output and lowers it after `length`. Answered
    /// by [`FromCameras::AcknowledgementRaised`] and later exactly one
    /// [`FromCameras::AcknowledgementLowered`], also if raising failed. If nothing
    /// was tried, because the output is still high or no camera is open, the first
    /// answer has [`CameraError::NotPossibleNow`] without any [timing](SwitchError::timing)
    /// and the second one does not come.
    PulseAcknowledgement { length: Duration },
    /// Ends the current pulse early. It has no answer of its own, and does nothing
    /// if the pulse has ended in the meantime.
    LowerAcknowledgement,
    /// Asks for a sign that the driver has no complete group left to send.
    /// Answered by [`FromCameras::BoundaryFound`] with the same number, unless a newer one of
    /// these comes first or no capture delivers groups.
    FindBoundary { capture: u64, request: u64 },
    /// Ends everything. Answered by [`FromCameras::Closed`], the last message. The
    /// acknowledgement is lowered at once and not raised any more, also while a request from
    /// before is still being done.
    Close,
    /// The sign of life of the recorder, at least once per second from the
    /// [`Hello`](crate::Hello) to the last message, whatever else it does. The process
    /// ends after about 10 s without any message, or if `read` stays the same for as
    /// long while there is more to read.
    Alive {
        /// How many messages the recorder has read.
        read: u64,
    },
}

/// How long a group must be waiting for a grant before [`FromCameras::SlotWait`].
pub const SLOT_WAIT_THRESHOLD: Duration = Duration::from_millis(10);

/// What the camera process sends.
///
/// Capture reports repeat the number of the [start](ToCameras::Start) as
/// their first field. A refused start has its own number even if an earlier
/// capture keeps running. A stop with nothing to stop repeats the latest
/// attempt, or zero if there was none.
#[derive(Debug, PartialEq)]
pub enum FromCameras {
    /// The inventory for a recording. A successful survey requires a release
    /// report even if the recorder closes without applying any settings.
    Surveyed(Result<Inventory, CameraError>),
    Opened(Result<Opened, OpenRefusal>),
    PoolTaken {
        handover: u64,
    },
    Started(u64, Result<CaptureStart, CameraError>),
    /// The error means that there was nothing to stop. Otherwise [`Self::LinkErrors`] follows.
    Stopped(u64, Result<CaptureEnd, CameraError>),
    /// The process has no access to the slots any more, unless this is an error.
    PoolReturned {
        /// That of the pool which it had, or `None` if it had none.
        handover: Option<u64>,
        result: Result<(), CameraError>,
    },
    AcknowledgementRaised(Result<Switched, SwitchError>),
    AcknowledgementLowered(Result<Switched, SwitchError>),
    /// The last message. A request that has no answer until then gets none any more. `None`
    /// if this process did not touch the pulses or the outputs, so that they are as before.
    Closed(Option<ReleaseReport>),

    Group(u64, CompletedGroup),
    /// Once per capture at most. A group has waited at least [`SLOT_WAIT_THRESHOLD`]
    /// for a free image slot. It still waits, and the notice proves no delivery.
    SlotWait(u64),
    /// After [`ToCameras::FindBoundary`], every group in hand was sent and the driver
    /// reported no complete group waiting. New images can arrive after that check.
    ///
    /// The thread that takes the images answers between two groups, so this comes after the
    /// group that it has in hand, and without images after some milliseconds. It does not come
    /// while a group waits for a free slot.
    BoundaryFound {
        capture: u64,
        request: u64,
    },
    /// Once before the pulses of a capture start, then about every second, and once after
    /// the request to stop has switched them off, unless that reading takes too long. If
    /// [it came](CaptureEnd::has_last_counters), the reports of one capture show every change.
    Counters(u64, CounterReport),
    Pulses(u64, PulseReading),
    /// What each camera counted from before the first pulse until after the last image, one
    /// entry for each of its counters. An error is a reason why nothing is known.
    ///
    /// It comes once after each stop and before the answer to a later request to start, to
    /// return the image slots or to close. An acknowledgement and new image slots do not wait
    /// for it. Neither do the counts of the stop, because the cameras can take long to answer.
    /// After [`LINK_ERRORS_LIMIT`] they are not waited for any more, which is no fault.
    ///
    /// They are a hint at a bad cable and no fault of the recording. A link can have such
    /// errors for each image and lose none.
    LinkErrors(
        u64,
        BTreeMap<CameraName, Result<Vec<LinkErrorRise>, CameraError>>,
    ),
    /// The next samples of the front input, oldest first. If a reading takes too long at a
    /// stop, the last ones are missing.
    Input(u64, Vec<InputSample>),
    /// The front input was not read for so long that a signal can have been missed. The camera
    /// process leaves out pauses of a few milliseconds, although a very short signal can be
    /// missed in one.
    InputPaused {
        capture: u64,
        from: MonotonicNanos,
        to: MonotonicNanos,
    },
    /// The front input is not read any more.
    InputFailed(u64, CameraError),
    /// No further group arrives until the next start. The process stops the pulses
    /// right after this message, or ends if that takes too long. The end of the capture
    /// still has all counts. A capture that fails before [`Self::Started`] is an error of
    /// the start instead.
    ///
    /// The front input and the pulses are not read any more either, and only their last
    /// readings can still follow. So the recorder may take as long as it needs until it
    /// stops the capture.
    Fault(u64, CaptureFault),

    /// The only message of a cleanup process.
    CleanedUp(ReleaseReport),
    /// The only message of a process that looks for cameras.
    Found(Discovery),
}

/// The settings that the cameras and the trigger generator shall have.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenRequest {
    pub hardware: Hardware,
    pub pixel_format: PixelFormat,
    pub cameras: BTreeMap<CameraName, RequestedCamera>,
    /// The board whose front connector is checked before outputs are used.
    pub front_gpio_board_index: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestedCamera {
    /// The serial number.
    pub hardware_id: String,
    pub settings: CameraSettings,
}

impl From<&Settings> for OpenRequest {
    fn from(settings: &Settings) -> Self {
        let cameras = settings.cameras.iter().map(|(&name, camera)| {
            let camera = RequestedCamera {
                hardware_id: camera.hardware_id.clone(),
                settings: camera.settings.clone(),
            };
            (name, camera)
        });
        Self {
            hardware: settings.hardware.clone(),
            pixel_format: settings.pixel_format,
            cameras: cameras.collect(),
            front_gpio_board_index: settings.recording.acknowledgement_board_index,
        }
    }
}

impl OpenRequest {
    /// The image slots for the settings that were read back, or `None` if they do
    /// not name the cameras of this request or no memory could hold them.
    pub fn slot_layout(&self, applied: &Readback) -> Option<SlotLayout> {
        let mut shapes = BTreeMap::new();
        for (&name, camera) in &self.cameras {
            let applied = applied.cameras.get(&camera.hardware_id)?;
            let region = applied.settings.readout_region;
            shapes.insert(name, ImageShape::new(region, applied.pixel_format).ok()?);
        }
        SlotLayout::new(&shapes).ok()
    }
}

/// Why the opening failed, with measurements made before giving the board back.
/// An opening with measurements still needs the release report in [`FromCameras::Closed`].
#[derive(Clone, Debug, PartialEq)]
pub struct OpenRefusal {
    pub error: CameraError,
    pub readback: Option<Box<RejectedSettings>>,
}

impl From<CameraError> for OpenRefusal {
    fn from(error: CameraError) -> Self {
        Self {
            error,
            readback: None,
        }
    }
}

impl fmt::Display for OpenRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

/// Settings that were read back after writing the whole group. Only the cameras
/// whose speeds were read successfully are present in [`Self::cameras`].
/// This evidence can explain a refusal. It never authorizes a capture.
#[derive(Clone, Debug, PartialEq)]
pub struct RejectedSettings {
    pub applied: Readback,
    pub cameras: BTreeMap<CameraName, CameraFacts>,
    pub board_hz: Option<f64>,
}

/// The cameras are set up, the pulses are stopped, the acknowledgement is low,
/// and all of this was read back.
#[derive(Clone, Debug, PartialEq)]
pub struct Opened {
    pub board: BoardFacts,
    /// Highest rate for the actual image shapes and negotiated PCIe connection.
    /// Unknown when the operating system cannot report the connection.
    pub board_hz: Option<f64>,
    pub applied: Readback,
    pub cameras: BTreeMap<CameraName, CameraFacts>,
    /// The camera whose channel generates the Frame Triggers for all.
    pub generator: CameraName,
    /// What the operator should know, although the cameras work.
    pub warnings: Vec<String>,
}

/// The board and what runs on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardFacts {
    /// Without a prefix, in small letters.
    pub serial: String,
    pub model: String,
    pub applet: String,
    pub sdk_version: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CameraFacts {
    /// Read from the camera connected to this DMA channel.
    pub serial: String,
    pub model: String,
    /// The connector on the board, from 1.
    pub connector: u8,
    /// The DMA channel, from 0. It does not depend on the connector.
    pub channel: u8,
    /// Images that the driver keeps until this process takes them. With each other
    /// one it loses an image.
    pub driver_buffers: u32,
    /// Needed to compare the transfer times of different cameras.
    pub sensor_readout_us: f64,
    /// The highest rate that exposure and readout allow with the applied settings.
    pub highest_acquisition_rate_hz: f64,
    /// The highest rate that the connection to the board allows with them.
    pub highest_transfer_rate_hz: f64,
    /// Speed and number of the links in use, in the words of the camera, such as
    /// `CXP12_X1`.
    pub link: Result<String, CameraError>,
}

impl CameraFacts {
    /// The speeds and readout time measured with this exposure.
    pub fn limits(&self, exposure_us: f64) -> CameraLimits {
        CameraLimits {
            sensor_hz: self.highest_acquisition_rate_hz,
            link_hz: self.highest_transfer_rate_hz,
            exposure_us,
            readout_us: self.sensor_readout_us,
        }
    }
}

impl Opened {
    /// Keep the measurements from an unsuccessful inspection apart from any
    /// settings that a capture can use.
    pub fn refused(self, error: CameraError) -> OpenRefusal {
        OpenRefusal {
            error,
            readback: Some(Box::new(RejectedSettings {
                applied: self.applied,
                cameras: self.cameras,
                board_hz: self.board_hz,
            })),
        }
    }

    /// The shortest [`StartCapture::quiet`]: exposure and readout, each of the
    /// camera that needs longest, and one period for the transfer.
    pub fn shortest_quiet(&self) -> Duration {
        self.longest_way(1.0)
    }

    /// The shortest [`StartCapture::group_limit`]. The first pulse comes one period
    /// after the start, and its images still have to be taken and transferred.
    pub fn shortest_group_limit(&self) -> Duration {
        self.longest_way(2.0)
    }

    /// Exposure, readout and this many periods.
    fn longest_way(&self, periods: f64) -> Duration {
        let exposures = self.applied.cameras.values();
        let exposures = exposures.map(|camera| camera.settings.exposure_time_us);
        let readouts = self.cameras.values().map(|camera| camera.sensor_readout_us);
        let longest_us = exposures.fold(0.0, f64::max) + readouts.fold(0.0, f64::max);
        let periods_us = periods * 1e6 / self.applied.frame_rate_hz;
        // Without a sensible frame rate no time is long enough.
        Duration::try_from_secs_f64((longest_us + periods_us) / 1e6).unwrap_or(Duration::MAX)
    }
}

/// No time in this message limits a wait of the driver, which has no limit. The
/// camera process looks for images itself and stops looking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartCapture {
    /// How long to wait for the first image of the next group while pulses come, and
    /// after that for the images of the other cameras. The capture fails then.
    ///
    /// The recorder has one rule for this, its capture deadline. Less than
    /// [`Opened::shortest_group_limit`] is refused.
    pub group_limit: Duration,
    /// Time between the two readings of [`QuietBoundaries`], here and at the stop.
    /// An image on its way is in no reading, so less than
    /// [`Opened::shortest_quiet`] is refused.
    pub quiet: Duration,
    /// Average time between the beginnings of two [`FromCameras::Pulses`]. A reading that is
    /// a little late does not delay the ones after it. Less than
    /// [`PulseReading::SHORTEST_INTERVAL`] is refused.
    pub pulse_reading_interval: Duration,
    /// Whether to read the front input from here to the stop or a fault.
    pub watch_front_input: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopCapture {
    /// When to give up waiting for [settled](QuietBoundaries::settled) readings.
    ///
    /// The last pair of readings can begin at its end, and afterwards the threads of the
    /// capture have one more second to end, also if one of them hangs that only reads
    /// something. A reading can wait one [quiet time](StartCapture::quiet) for an image that
    /// is being taken. So the answer can take this limit, two quiet times and a second, and
    /// the time to switch the pulses off and to read the counts.
    pub limit: Duration,
}

/// The pulses run. This does not say that the cameras answer every one of them. A camera that
/// is still busy with the image before ignores a pulse, and nothing reports that. It shows only
/// if the [pulses](FromCameras::Pulses) are compared with the images over some time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureStart {
    /// The counts from before the first pulse.
    pub boundaries: QuietBoundaries,
    /// Whether every camera has delivered its first image. If not, the time for that was over,
    /// which is at most a second. The images can still come. If they do not, a
    /// [`FromCameras::Fault`] follows.
    pub has_first_images: bool,
}

/// Two readings with stopped pulses. If they are [settled](Self::settled), every
/// pulse before has been answered or most probably never will be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuietBoundaries {
    /// `None` if the process had to end before it could read again.
    pub earlier: Option<BoundaryReading>,
    pub later: BoundaryReading,
    /// Whether every image that the driver has given away is in the later reading.
    /// At a stop it comes after the last group was sent. `false` if the capture still
    /// had an image in hand when the time was over, and then the counts are not final.
    /// Also `false` after a [failed image without a number](FailedImage::number). It is
    /// counted, but the driver did not say whether there was an image, so the counts of its
    /// capture prove nothing.
    pub is_complete: bool,
    /// Whether each camera has as many images as pulses were counted since the start, with
    /// those that cannot be used and those that the driver lost, or
    /// [`Self::LATEST_IMAGE`] had passed since the pulses were stopped when the reading began.
    /// Only the time counts if 65,536 pulses can have come, because the counter wraps then
    /// and equal numbers prove nothing.
    pub is_none_on_its_way: bool,
}

impl QuietBoundaries {
    /// How long an image may take after the last pulse if it is missing. The transfer takes
    /// some milliseconds.
    ///
    /// A [limit](StopCapture::limit) that is shorter cannot give settled counts if a camera
    /// has skipped a pulse, or after about 65,000 pulses.
    pub const LATEST_IMAGE: Duration = Duration::from_millis(500);

    /// Whether the readings are complete and equal, no image waits, and none is on its way.
    ///
    /// This proves that the counts are final: whoever compares them with the pulses can
    /// rely on the result. It does not say that they are equal. If images are missing, the
    /// cameras skipped these pulses, unless a transfer took longer than
    /// [`Self::LATEST_IMAGE`]. Nothing would show that one, and its image is lost when the
    /// acquisition stops.
    pub fn settled(&self) -> bool {
        self.is_complete
            && self.is_none_on_its_way
            && self.earlier.as_ref() == Some(&self.later)
            && self.later.pulse_count.is_ok()
            && self
                .later
                .cameras
                .values()
                .all(|camera| camera.queued == Ok(0))
    }

    /// The first count that the later reading could not get.
    pub fn failure(&self) -> Option<&CameraError> {
        let cameras = self.later.cameras.values();
        let mut errors = cameras.filter_map(|camera| camera.queued.as_ref().err());
        self.later.pulse_count.as_ref().err().or(errors.next())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryReading {
    /// The counter of the generator as read. It wraps and starts anywhere, and counts a
    /// pulse when it begins.
    pub pulse_count: Result<u64, CameraError>,
    pub cameras: BTreeMap<CameraName, Deliveries>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deliveries {
    /// Images since the start that were taken from the driver and are in a message. Those
    /// that cannot be used count as well, because they have answered a pulse too.
    pub received: u64,
    /// Images that wait in the driver, or that the process has taken and not sent.
    pub queued: Result<u64, CameraError>,
}

/// The result of each step that ends a capture. A step that fails leaves the results
/// of the others as they are, because they may prove that a recording is complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureEnd {
    /// The generator is stopped, which was read back.
    pub triggers_stopped: Result<(), CameraError>,
    pub boundaries: QuietBoundaries,
    /// Images since the start that the driver discarded, read after the last one.
    pub lost: BTreeMap<CameraName, Result<u64, CameraError>>,
    /// Whether the last [`FromCameras::Counters`] of the capture was sent, before this
    /// answer. Without it nothing says what the board counted since the report before.
    pub has_last_counters: bool,
    /// An error also if the capture could not be ended in time. After any error it counts as
    /// running, so no other one can start, and another request to stop tries again. The
    /// counts stay the same if they were [complete](QuietBoundaries::is_complete).
    pub acquisition_stopped: Result<(), CameraError>,
}

/// How long the cameras have together to give their [link errors](FromCameras::LinkErrors).
pub const LINK_ERRORS_LIMIT: Duration = Duration::from_secs(1);

/// Errors of the connection to the board that a camera counted on its own side.
///
/// The board only counts errors in what it receives. A trigger that is damaged on its way
/// to the camera can show here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkErrorRise {
    /// The vendor's name for the counter.
    pub counter: String,
    /// If this is an error, the counters may have begun anew, and the numbers of the
    /// others are not certain either.
    pub errors: Result<u64, CameraError>,
}

/// One image of each camera in the order of their arrival.
///
/// That they belong to the same Frame Trigger is not proven.
#[derive(Debug, PartialEq, Eq)]
pub struct CompletedGroup {
    /// Names the cameras whose image can be used.
    pub slot: FilledSlot,
    /// Has an entry for every camera of the session.
    pub frames: BTreeMap<CameraName, Frame>,
    /// Host time spent obtaining the slot, including any wait for a grant.
    pub slot_ns: u64,
    /// Host time spent copying all images into the slot, before releasing them.
    pub copy_ns: u64,
    /// When the slot was full and this message was made.
    pub finished: MonotonicNanos,
}

/// A group with anything but delivered frames is the last one before a
/// [`FromCameras::Fault`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Delivered(FrameFacts),
    /// No image arrived within [`StartCapture::group_limit`].
    Missing,
    /// The driver delivered something unusable.
    Failed(FailedImage),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedImage {
    /// See [`FrameFacts::number`]. `None` if the driver did not tell. The error may then have
    /// been no image at all, so the counts of the capture never
    /// [settle](QuietBoundaries::settled).
    pub number: Option<u64>,
    pub status: ImageStatus,
    /// Of the vendor's library.
    pub error_code: Option<i32>,
    pub error: CameraError,
}

/// Why an image cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageStatus {
    /// The transfer damaged it.
    Corrupt,
    /// A part is missing.
    Incomplete,
    /// The driver could not deliver it, or what it delivered contradicts itself.
    FailedBuffer,
}

impl From<CameraError> for FailedImage {
    fn from(error: CameraError) -> Self {
        Self {
            number: None,
            status: ImageStatus::FailedBuffer,
            error_code: None,
            error,
        }
    }
}

/// Why a capture delivers no more groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureFault {
    /// Also in the last group, if other cameras have an image for it.
    Image {
        camera: CameraName,
        image: FailedImage,
        /// More images for the same group that cannot be used, of other cameras.
        others: BTreeMap<CameraName, FailedImage>,
    },
    Other(CameraError),
}

impl CaptureFault {
    pub fn error(&self) -> &CameraError {
        match self {
            Self::Image { image, .. } => &image.error,
            Self::Other(error) => error,
        }
    }

    /// Every image that cannot be used, once.
    pub fn images(&self) -> impl Iterator<Item = (CameraName, &FailedImage)> {
        let (first, others) = match self {
            Self::Image {
                camera,
                image,
                others,
            } => (Some((*camera, image)), Some(others)),
            Self::Other(_) => (None, None),
        };
        let others = others.into_iter().flatten();
        first
            .into_iter()
            .chain(others.map(|(&camera, image)| (camera, image)))
    }
}

impl From<CameraError> for CaptureFault {
    fn from(error: CameraError) -> Self {
        Self::Other(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameFacts {
    /// Counts the images of this camera since the start, from 1. Lost images
    /// count, but a pulse that the camera skipped does not.
    pub number: u64,
    /// End of the transfer on the clock of the board, which all cameras share.
    pub transferred_ns: u64,
    /// When the camera process had taken the image from the driver, before it copied any
    /// image of the group. Within a capture each image of a camera has a later time than the
    /// one before.
    ///
    /// This can be long after the transfer. If the group before had to wait for a slot, it is
    /// later by that time. So a late image alone does not show an unanswered pulse.
    pub received: MonotonicNanos,
    /// How long the camera process waited for this image. It waits for one camera after the
    /// other, so this does not contain the time for the others. It is short if the image was
    /// there already.
    pub waited: Duration,
    /// Images between the previous frame and this one that were not delivered.
    pub missing_before: u64,
    /// Images since the start that the driver discarded because all buffers were
    /// occupied.
    pub lost: u64,
}

/// The counter of the generator while pulses come.
///
/// The images do not decide when it is read. A reading right after each image would always
/// see the same part of a period, and with some exposures it could then never show that
/// every pulse before it was answered.
///
/// The first reading begins after the generator was started, and the last one at the latest
/// just after the process has begun to stop it. Those that were missed are not made up for.
/// None is taken while the recorder is behind with reading its messages, because they would
/// take the room of images and of the last report.
///
/// If the driver hangs in a reading, no more of them come, and no message says so. The
/// recorder has to notice that itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PulseReading {
    /// Every pulse that began before this is counted.
    pub began: MonotonicNanos,
    /// No pulse that began after this is counted.
    pub ended: MonotonicNanos,
    /// See [`BoundaryReading::pulse_count`].
    pub count: Result<u64, CameraError>,
}

impl PulseReading {
    /// Without a limit the messages could fill the memory.
    pub const SHORTEST_INTERVAL: Duration = Duration::from_millis(1);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CounterReport {
    pub at: MonotonicNanos,
    pub cameras: BTreeMap<CameraName, CameraCounters>,
}

/// Counters of the board for one camera, as read. They start at any value and
/// some wrap, so only differences mean something.
///
/// `pulses_out`, `missed_triggers` and `missing_response` belong to a generator. They
/// are [`CounterReading::of_idle_generator`] for a camera that listens to the generator
/// of another one, because the board compares its images with its own idle generator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraCounters {
    pub packet_buffer_overflows: CounterReading,
    pub frames_lost: CounterReading,
    pub frames_corrupt: CounterReading,
    /// Trigger packets that the camera did not confirm. It probably got no trigger then and
    /// skipped the pulse, and its frame numbers do not show that. This points to the
    /// connection. Only the number of its images proves that one is missing.
    ///
    /// A camera that is not ready confirms the packet and skips the pulse as well. So
    /// images that are missing without a rise here point to the settings.
    pub trigger_acks_missing: CounterReading,
    /// Triggers that the board did not send, because it was still sending the one before.
    pub triggers_skipped: CounterReading,
    /// Errors in the header or trailer of packets from the camera that the board
    /// corrected. Like the next two this says nothing about packets to the camera, see
    /// [`LinkErrorRise`] for those.
    pub errors_corrected: CounterReading,
    /// Such errors that it could not correct.
    pub errors_uncorrected: CounterReading,
    /// Packets from the camera with a wrong checksum.
    pub crc_errors: CounterReading,
    pub period_limit_exceeded: CounterReading,
    pub pulses_in: CounterReading,
    pub pulses_out: CounterReading,
    pub missed_triggers: CounterReading,
    pub missing_response: CounterReading,
}

impl CameraCounters {
    /// None of them can be read, all for this reason.
    pub fn unavailable(reason: impl fmt::Display) -> Self {
        let reading = CounterReading::unavailable(reason, None);
        Self {
            packet_buffer_overflows: reading.clone(),
            frames_lost: reading.clone(),
            frames_corrupt: reading.clone(),
            trigger_acks_missing: reading.clone(),
            triggers_skipped: reading.clone(),
            errors_corrected: reading.clone(),
            errors_uncorrected: reading.clone(),
            crc_errors: reading.clone(),
            period_limit_exceeded: reading.clone(),
            pulses_in: reading.clone(),
            pulses_out: reading.clone(),
            missed_triggers: reading.clone(),
            missing_response: reading,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CounterReading {
    Value(u64),
    /// The number means nothing any more.
    Overflowed,
    Unavailable {
        reason: String,
        /// What the board shows, if that proves nothing.
        raw: Option<u64>,
    },
}

impl CounterReading {
    /// All counters of all cameras have to fit into one message.
    const LONGEST_REASON: usize = 300;

    pub fn unavailable(reason: impl fmt::Display, raw: Option<u64>) -> Self {
        Self::Unavailable {
            reason: one_line(reason, Self::LONGEST_REASON),
            raw,
        }
    }

    /// This reading, if it belongs to a generator that no camera listens to.
    pub fn of_idle_generator(self) -> Self {
        let raw = match self {
            Self::Value(count) => Some(count),
            Self::Overflowed => None,
            Self::Unavailable { .. } => return self,
        };
        Self::unavailable("no camera listens to the generator of this channel", raw)
    }
}

/// A text without control characters, of which only the beginning is kept if it is
/// longer than this many bytes.
fn one_line(text: impl fmt::Display, longest: usize) -> String {
    let text = text.to_string();
    let mut end = text.len().min(longest);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].replace(char::is_control, " ")
}

/// The level of the front input for recording requests.
///
/// The input is read about every 0.1 ms. The first and the last sample of every
/// level are sent, and while nothing changes about one per millisecond. There is at
/// most about one message per millisecond, however often the level changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSample {
    /// When the reading of a new level had ended, and when a later one of the same
    /// level began. So no level looks longer than it was seen, however slow the
    /// readings are.
    pub at: MonotonicNanos,
    pub high: bool,
}

/// The interval spent switching an output and checking its level, including retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switched {
    pub started: MonotonicNanos,
    pub completed: MonotonicNanos,
}

/// An output could not be switched or its level could not be confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchError {
    pub error: CameraError,
    /// Absent for a refused pulse. Only an attempted raise is followed by a low reply.
    pub timing: Option<Switched>,
}

impl SwitchError {
    /// A refused pulse has no low reply. A failed driver call still needs one.
    pub fn was_refused(&self) -> bool {
        self.timing.is_none() && matches!(self.error, CameraError::NotPossibleNow(_))
    }
}

/// The result of each step that makes the hardware safe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseReport {
    /// The generator is stopped and the output for its pulses is low, which was read back.
    pub triggers_stopped: Result<(), CameraError>,
    /// The acknowledgement is low, which was read back.
    pub acknowledgement_low: Result<(), CameraError>,
    /// The cameras and the board were given back.
    pub released: Result<(), CameraError>,
}

impl ReleaseReport {
    /// Whether the pulses, their exported output and the acknowledgement are known to be off.
    pub fn outputs_are_safe(&self) -> bool {
        self.triggers_stopped.is_ok() && self.acknowledgement_low.is_ok()
    }
}

/// Why the cameras did not do what was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CameraError {
    /// These cameras did not answer. They may do so later, and a new process can
    /// find them then.
    CamerasMissing {
        missing: Vec<String>,
    },
    /// The hardware did not accept a value exactly enough.
    SettingDiffers {
        /// `None` for a setting of the board.
        camera: Option<CameraName>,
        setting: String,
        requested: String,
        actual: String,
    },
    /// The request does not fit the state of the camera process.
    NotPossibleNow(String),
    Failed(String),
    /// Only in [`FromCameras::Started`]. The initial counts were incomplete when time
    /// ran out. No image or pulse came, the triggers are off and acquisition has stopped.
    /// The recorder may request a fresh capture.
    UnsettledBaseline,
}

impl CameraError {
    const LONGEST_TEXT: usize = 2000;

    /// Texts of vendors are cut to a length that fits every message, and their
    /// control characters are replaced.
    pub fn failed(text: impl fmt::Display) -> Self {
        Self::Failed(one_line(text, Self::LONGEST_TEXT))
    }
}

impl fmt::Display for CameraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CamerasMissing { missing } => {
                write!(f, "missing required cameras {}", missing.join(", "))
            }
            Self::SettingDiffers {
                camera,
                setting,
                requested,
                actual,
            } => {
                match camera {
                    Some(camera) => write!(f, "{camera} ")?,
                    None => f.write_str("board ")?,
                }
                write!(
                    f,
                    "parameter {setting} requested {requested} but read back {actual}"
                )
            }
            Self::NotPossibleNow(text) | Self::Failed(text) => f.write_str(text),
            Self::UnsettledBaseline => f.write_str("the initial counts did not settle in time"),
        }
    }
}

impl Error for CameraError {}

wire_enum!(ToCameras {
    1 => Open(request),
    2 => TakePool { handover },
    3 => Grants(grants),
    4 => Start(attempt, capture),
    5 => Stop(capture),
    6 => ReturnPool,
    7 => PulseAcknowledgement { length },
    8 => LowerAcknowledgement,
    9 => Close,
    10 => Alive { read },
    11 => FindBoundary { capture, request },
    12 => Survey(request),
});
wire_enum!(FromCameras {
    1 => Opened(result),
    2 => PoolTaken { handover },
    3 => Started(attempt, result),
    4 => Stopped(attempt, result),
    5 => PoolReturned { handover, result },
    6 => AcknowledgementRaised(result),
    7 => AcknowledgementLowered(result),
    8 => Closed(report),
    9 => Group(attempt, group),
    10 => Counters(attempt, report),
    11 => Input(attempt, samples),
    12 => InputPaused { capture, from, to },
    13 => InputFailed(attempt, error),
    14 => Fault(attempt, fault),
    15 => CleanedUp(report),
    16 => Pulses(attempt, reading),
    17 => LinkErrors(attempt, errors),
    18 => Found(discovery),
    19 => BoundaryFound { capture, request },
    20 => SlotWait(attempt),
    21 => Surveyed(result),
});
wire_struct!(OpenRequest {
    hardware,
    pixel_format,
    cameras,
    front_gpio_board_index,
});
wire_struct!(RequestedCamera {
    hardware_id,
    settings,
});
wire_struct!(BoardFacts {
    serial,
    model,
    applet,
    sdk_version,
});
wire_struct!(OpenRefusal { error, readback });
wire_struct!(RejectedSettings {
    applied,
    cameras,
    board_hz
});
wire_struct!(Opened {
    board,
    board_hz,
    applied,
    cameras,
    generator,
    warnings,
});
wire_struct!(CameraFacts {
    serial,
    model,
    connector,
    channel,
    driver_buffers,
    sensor_readout_us,
    highest_acquisition_rate_hz,
    highest_transfer_rate_hz,
    link,
});
wire_struct!(StartCapture {
    group_limit,
    quiet,
    pulse_reading_interval,
    watch_front_input,
});
wire_struct!(StopCapture { limit });
wire_struct!(CaptureStart {
    boundaries,
    has_first_images,
});
wire_struct!(QuietBoundaries {
    earlier,
    later,
    is_complete,
    is_none_on_its_way,
});
wire_struct!(BoundaryReading {
    pulse_count,
    cameras,
});
wire_struct!(Deliveries { received, queued });
wire_struct!(CaptureEnd {
    triggers_stopped,
    boundaries,
    lost,
    has_last_counters,
    acquisition_stopped,
});
wire_struct!(LinkErrorRise { counter, errors });
wire_struct!(CompletedGroup {
    slot,
    frames,
    slot_ns,
    copy_ns,
    finished,
});
wire_enum!(Frame {
    1 => Delivered(facts),
    2 => Missing,
    3 => Failed(image),
});
wire_struct!(FailedImage {
    number,
    status,
    error_code,
    error,
});
wire_enum!(ImageStatus {
    1 => Corrupt,
    2 => Incomplete,
    3 => FailedBuffer,
});
wire_enum!(CaptureFault {
    1 => Image { camera, image, others },
    2 => Other(error),
});
wire_struct!(FrameFacts {
    number,
    transferred_ns,
    received,
    waited,
    missing_before,
    lost,
});
wire_struct!(PulseReading {
    began,
    ended,
    count,
});
wire_struct!(CounterReport { at, cameras });
wire_struct!(CameraCounters {
    packet_buffer_overflows,
    frames_lost,
    frames_corrupt,
    trigger_acks_missing,
    triggers_skipped,
    errors_corrected,
    errors_uncorrected,
    crc_errors,
    period_limit_exceeded,
    pulses_in,
    pulses_out,
    missed_triggers,
    missing_response,
});
wire_enum!(CounterReading {
    1 => Value(count),
    2 => Overflowed,
    3 => Unavailable { reason, raw },
});
wire_struct!(InputSample { at, high });
wire_struct!(Switched { started, completed });
wire_struct!(SwitchError { error, timing });
wire_struct!(ReleaseReport {
    triggers_stopped,
    acknowledgement_low,
    released,
});
wire_enum!(CameraError {
    1 => CamerasMissing { missing },
    2 => SettingDiffers { camera, setting, requested, actual },
    3 => NotPossibleNow(text),
    4 => Failed(text),
    5 => UnsettledBaseline,
});

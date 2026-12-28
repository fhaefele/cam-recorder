//! The transfer times of a recording, made comparable between its cameras.

use crate::{
    alignment::{CameraFrames, Frame},
    session_log,
};
use cam_recorder_recording::{Camera, Contents, ObservedFrame, Recording};

const NO_CLOCK: &str = "recording has no compatible frame grabber timestamp evidence";

/// A clock that stamps the transfers of all cameras.
#[derive(Clone, Copy, PartialEq)]
enum Clock {
    /// Stamps the end of a transfer.
    SdkTransfer,
    /// It was never measured what part of a transfer this clock stamps.
    GentlAcquisition,
}

impl Clock {
    fn of(camera: &Camera) -> Option<Self> {
        match camera.frame_id_source.as_deref()? {
            "sdk-dma-number" => Some(Self::SdkTransfer),
            "gentl-delivery-counter" => Some(Self::GentlAcquisition),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::SdkTransfer => "sdk-dma-transfer",
            Self::GentlAcquisition => "gentl-buffer-acquisition",
        }
    }
}

/// The frames of each camera as the recorder saw them arrive.
pub(crate) type Observed = Vec<Result<Vec<ObservedFrame>, String>>;

pub(crate) fn observed(recording: &Recording) -> Result<Observed, String> {
    let cameras = recording.contents().cameras.iter().enumerate();
    let observed = |(index, camera)| {
        let clock = Clock::of(camera).ok_or(NO_CLOCK)?;
        recording.observed_frames(index, clock.name())
    };
    let frames = cameras.map(observed).collect();
    // A change can leave an error in place of the times. It must not be
    // remembered as a property of the recording or of the session log.
    if !recording.is_untouched() {
        return Err("the file changed while it was opened".into());
    }
    Ok(frames)
}

/// The frames of all cameras with times that are equal for the same pulse.
///
/// A transfer ends when the sensor was exposed and read out. Cameras that
/// received the same pulse therefore differ by the difference of these times.
/// Without them the images could be paired one pulse off and look right, so they
/// are never guessed. For the same reason, nothing is proven with a file that
/// contradicts itself about its frames.
pub(crate) fn comparable(
    recording: &Recording,
    observed: &Observed,
    evidence: session_log::Evidence<'_>,
) -> Result<Vec<CameraFrames>, String> {
    if let Some(finding) = recording.findings().against_frames() {
        return Err(finding.to_string());
    }
    let contents = recording.contents();
    let clock = common_clock(contents)?;
    let delays = delays_ns(
        contents,
        &session_log::readout_times_us(evidence, contents)?,
    )?;
    if clock == Clock::GentlAcquisition && delays.iter().any(|&delay| delay != delays[0]) {
        return Err(
            "the exposure and readout times of the cameras differ, and their effect on GenTL \
             timestamps is unknown"
                .into(),
        );
    }
    let mut cameras = Vec::new();
    for ((camera, observed), delay) in contents.cameras.iter().zip(observed).zip(delays) {
        let observed = observed.as_deref().map_err(Clone::clone);
        let frames = observed.and_then(|observed| {
            Ok(CameraFrames {
                frames: frames(observed, delay)?,
                trigger_id: trigger_id(contents, camera, observed)?,
            })
        });
        cameras.push(frames.map_err(|problem| format!("{}: {problem}", camera.name))?);
    }
    Ok(cameras)
}

fn common_clock(contents: &Contents) -> Result<Clock, String> {
    let mut clocks = contents.cameras.iter().map(Clock::of);
    let first = clocks.next().flatten();
    first
        .filter(|_| clocks.all(|clock| clock == first))
        .ok_or_else(|| NO_CLOCK.into())
}

/// From the pulse to the end of the transfer, except for what is the same for
/// all cameras.
fn delays_ns(contents: &Contents, readout_us: &[f64]) -> Result<Vec<i64>, String> {
    let cameras = contents.cameras.iter().zip(readout_us);
    cameras
        .map(|(camera, readout_us)| {
            let settings = camera.settings.as_ref();
            let exposure_us = settings.and_then(|settings| settings.number("exposure_time_us"));
            let delay_us = exposure_us
                .filter(|time| *time > 0.0)
                .map(|time| time + readout_us);
            // No frame takes an hour.
            let delay_us = delay_us.filter(|&delay| delay < 3.6e9);
            delay_us
                .map(|delay| (delay * 1000.0).round() as i64)
                .ok_or_else(|| format!("{}: the exposure time is unknown", camera.name))
        })
        .collect()
}

fn frames(observed: &[ObservedFrame], delay_ns: i64) -> Result<Vec<Frame>, String> {
    let mut frames = Vec::with_capacity(observed.len());
    for frame in observed {
        let time = frame.device_timestamp_ns.filter(|&time| time > 0);
        let time = time.and_then(|time| i64::try_from(time).ok());
        match (frame.frame_id, time) {
            (Some(id), Some(time)) => frames.push(Frame {
                id,
                time_ns: time.saturating_sub(delay_ns),
                image: frame.image,
            }),
            _ if frame.image.is_some() => {
                return Err("stored images require comparable frame grabber timestamps".into());
            }
            // The number of a lost frame is missing between the others.
            _ => {}
        }
    }
    Ok(frames)
}

/// The number of the first frame from the trigger on, or `None` if nothing proves
/// it. Then the numbers of the positions could be wrong although the images belong
/// together.
///
/// The recorder counts every frame that it waited for, also those that arrived
/// without an image. The last of the frames that it was meant to have before the
/// trigger is the boundary that it stored, whatever was lost before or after it.
fn trigger_id(
    contents: &Contents,
    camera: &Camera,
    observed: &[ObservedFrame],
) -> Result<Option<u64>, String> {
    let window = contents.configuration.window();
    let window = window.ok_or("the recording window is unknown")?;
    let Some(trigger_id) = after_boundary(contents, camera) else {
        return Ok(None);
    };
    let id = |place: u64| observed.get(usize::try_from(place).ok()?)?.frame_id;
    let is_whole = observed.len() as u64 == window.frames();
    let (is_proven, is_possible) = match window.pre.checked_sub(1).map(id) {
        _ if !is_whole => (false, true),
        Some(Some(last)) => {
            let is_boundary = last.checked_add(1) == Some(trigger_id);
            (is_boundary, is_boundary)
        }
        Some(None) => (false, true),
        // Frames can be missing between the boundary and the first one.
        None => id(0).map_or((false, true), |first| {
            (first == trigger_id, first >= trigger_id)
        }),
    };
    if !is_possible {
        return Err("the first frame after the request contradicts the recording window".into());
    }
    Ok(is_proven.then_some(trigger_id))
}

/// The boundary is the last frame before the trigger.
fn after_boundary(contents: &Contents, camera: &Camera) -> Option<u64> {
    let trigger = contents.trigger.as_ref()?;
    let mut cameras = trigger.boundary_cameras.as_ref()?.iter();
    let index = cameras.position(|id| Some(id) == camera.hardware_id.as_ref())?;
    let boundary = trigger.boundary_frame_ids.as_ref()?.get(index)?;
    boundary.checked_add(1)
}

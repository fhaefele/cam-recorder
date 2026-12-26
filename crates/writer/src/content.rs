use std::borrow::Cow;

use cam_recorder_config::Camera;
use cam_recorder_events::FrameTiming;
use cam_recorder_images::{Image, ImageShape};
use cam_recorder_model::CameraName;
use cam_recorder_segments::{CameraFrames, Delivery, Frame, Segment, SegmentOutcome};

use crate::{
    CapturedImage, Failure, SessionRecord,
    losses::Losses,
    text::{MAX_ATTRIBUTE_BYTES, storable},
    timing::frame_timing,
};

/// Everything that the recording of a segment has to say.
///
/// The writer and the verifier both start from here and share nothing else.
pub(crate) struct Content<'a> {
    pub segment: &'a Segment<CapturedImage>,
    pub session: &'a SessionRecord,
    /// The name of the finished recording.
    pub file_name: &'a str,
    /// In the order of the segment.
    pub cameras: Vec<CameraContent<'a>>,
    pub losses: Losses,
    /// Empty if the whole window was captured, even with losses.
    pub failure_cause: Cow<'a, str>,
    /// Empty if there was none.
    pub acknowledgement_failure: String,
    pub configured_input: Cow<'a, str>,
    /// Empty if the route is unknown.
    pub route_json: Cow<'a, str>,
}

pub(crate) struct CameraContent<'a> {
    pub name: CameraName,
    pub settings: &'a Camera,
    pub shape: ImageShape,
    pub frames: &'a CameraFrames<CapturedImage>,
    pub timing: FrameTiming,
}

/// A frame that has an image.
#[derive(Clone, Copy)]
pub(crate) struct StoredFrame<'a> {
    pub id: u64,
    pub received_ns: u64,
    image: Image<'a>,
}

impl<'a> StoredFrame<'a> {
    pub fn image(&self) -> Image<'a> {
        self.image
    }
}

impl<'a> Content<'a> {
    /// Fails if the segment was not captured with the settings of the session.
    pub fn new(
        segment: &'a Segment<CapturedImage>,
        session: &'a SessionRecord,
        file_name: &'a str,
    ) -> Result<Self, Failure> {
        let settings = session.applied.settings();
        if segment.cameras.len() != settings.cameras.len() {
            return Err("the segment does not have the cameras of the session".into());
        }
        let camera = |frames: &'a CameraFrames<CapturedImage>| {
            let id = &frames.camera_id;
            let mut configured = settings.cameras.iter();
            let (&name, camera) = configured
                .find(|(_, camera)| camera.hardware_id == *id)
                .ok_or_else(|| format!("camera {id} does not belong to the session"))?;
            let shape = ImageShape::new(camera.settings.readout_region, settings.pixel_format)?;
            let images = frames.frames.iter().filter_map(Frame::image);
            for image in images {
                if image.lease.image(name).map(|image| image.shape()) != Some(shape) {
                    let problem = "has an image that does not fit the settings";
                    return Err(format!("camera {id} {problem}").into());
                }
            }
            let exposure_us = camera.settings.exposure_time_us;
            Ok(CameraContent {
                name,
                settings: camera,
                shape,
                frames,
                timing: frame_timing(&frames.frames, session.rate, exposure_us)?,
            })
        };
        let failure_cause = match &segment.outcome {
            SegmentOutcome::Incomplete { cause, .. } => storable(cause, MAX_ATTRIBUTE_BYTES),
            SegmentOutcome::Valid | SegmentOutcome::Invalid { .. } => "".into(),
        };
        let request = &segment.trigger.request;
        let failure = segment.trigger.acknowledgement.failure();
        let route_json = request
            .route
            .as_ref()
            .map_or("", |route| &route.details_json);
        let route_json = if route_json.len() > MAX_ATTRIBUTE_BYTES {
            // Cut JSON is no JSON.
            format!("{{\"omitted_bytes\":{}}}", route_json.len()).into()
        } else {
            storable(route_json, MAX_ATTRIBUTE_BYTES)
        };
        Ok(Self {
            segment,
            session,
            file_name,
            cameras: segment
                .cameras
                .iter()
                .map(camera)
                .collect::<Result<_, Failure>>()?,
            losses: Losses::new(segment.outcome.losses()),
            failure_cause,
            acknowledgement_failure: failure
                .map(|failure| storable(&failure, MAX_ATTRIBUTE_BYTES).into_owned())
                .unwrap_or_default(),
            configured_input: storable(&request.configured_input, MAX_ATTRIBUTE_BYTES),
            route_json,
        })
    }

    /// The whole window was captured, with or without losses.
    pub fn is_complete(&self) -> bool {
        !matches!(self.segment.outcome, SegmentOutcome::Incomplete { .. })
    }

    /// The images and 16 bytes for the evidence of each.
    pub fn uncompressed_bytes(&self) -> u64 {
        let bytes = |camera: &CameraContent| {
            camera.stored_frames().count() as u64 * (camera.shape.bytes() as u64 + 16)
        };
        self.cameras.iter().map(bytes).sum()
    }
}

impl<'a> CameraContent<'a> {
    /// The frames whose images are stored, in capture order.
    pub fn stored_frames(&self) -> impl Iterator<Item = StoredFrame<'a>> + use<'a> {
        let name = self.name;
        self.frames.frames.iter().filter_map(move |frame| {
            let Delivery::Accepted { frame_id, image } = &frame.delivery else {
                return None;
            };
            Some(StoredFrame {
                id: *frame_id,
                received_ns: frame.received_ns.0,
                // `Content::new` has found the image of every lease.
                image: image.lease.image(name)?,
            })
        })
    }
}

use std::path::Path;

use cam_recorder_model::{CameraName, PixelFormat};
use cam_recorder_recording::{Compression, Contents, StoredImages};
use cam_recorder_segments::{Delivery, Loss, LossKind};
use serde_json::{Value, json};

use super::{
    differs,
    stored::{Bits, Expected, Flag, Stored},
};
use crate::{
    Failure,
    content::{CameraContent, Content},
};

/// The group of a camera, which is numbered as in the session file.
pub(super) fn group_name(name: CameraName) -> &'static str {
    match name {
        CameraName::Camera1 => "Camera_1",
        CameraName::Camera2 => "Camera_2",
        CameraName::Camera3 => "Camera_3",
        CameraName::Camera4 => "Camera_4",
    }
}

/// Compares everything but the samples of the images.
pub(super) fn compare(path: &Path, content: &Content, contents: &Contents) -> Result<(), Failure> {
    let mut stored = Stored::open(path)?;
    stored.group("", &[])?;
    stored.group(
        "/Video",
        &[
            ("source", Expected::Text("cam-recorder")),
            ("cam_recorder_schema_version", Expected::Integer(4)),
        ],
    )?;
    recording(&mut stored, content, contents)?;
    configuration(&mut stored, content)?;
    trigger(&mut stored, content)?;
    rejections(&mut stored, content)?;
    for camera in &content.cameras {
        let path = format!("/Video/{}", group_name(camera.name));
        let id = Expected::Text(&camera.frames.camera_id);
        stored.group(&path, &[("id", id)])?;
        settings(&mut stored, &path, content, camera)?;
        timing(&mut stored, &path, camera)?;
        accounting(&mut stored, &path, camera)?;
        observations(&mut stored, &path, camera)?;
        image_columns(&mut stored, &path, camera)?;
        stored.images(&format!("{path}/images"))?;
        let group = group_name(camera.name);
        let images = contents.cameras.iter().find(|camera| camera.group == group);
        let images = images.and_then(|camera| camera.stored_images.as_ref());
        if !images.is_some_and(|images| is_layout_of(images, content, camera)) {
            return Err(differs(format!("the layout of {path}/images")));
        }
    }
    stored.finish()
}

fn time(ns: cam_recorder_events::HostNanos) -> Expected<'static> {
    Expected::Integer(ns.0.into())
}

fn recording(stored: &mut Stored, content: &Content, contents: &Contents) -> Result<(), Failure> {
    let state = contents
        .recording
        .text("completion_state")
        .unwrap_or_default();
    let (complete, valid) = (content.is_complete(), content.segment.outcome.is_valid());
    stored.group(
        "/Video/recording",
        &[
            // `Recording` has said what it means.
            ("completion_state", Expected::Text(state)),
            (
                "trigger_timestamp_ns",
                time(content.segment.trigger.request.detected_ns),
            ),
            ("valid", Expected::Boolean(valid)),
            ("capture_complete", Expected::Boolean(complete)),
            ("failure_cause", Expected::Text(&content.failure_cause)),
        ],
    )?;
    let losses = &content.losses;
    stored.texts(
        "/Video/recording/losses",
        losses.texts.iter().map(String::as_str),
    )?;
    stored.texts(
        "/Video/recording/evidence",
        losses.evidence.iter().map(String::as_str),
    )?;
    let entries = contents
        .evidence
        .iter()
        .flatten()
        .cloned()
        .map(Value::Object);
    if !entries.eq(losses.frames.iter().map(evidence)) {
        return Err(differs("the meaning of /Video/recording/evidence"));
    }
    Ok(())
}

/// What an entry of the evidence has to mean.
fn evidence(loss: &Loss) -> Value {
    let mut entry = match loss {
        Loss::Reported {
            camera_id,
            position,
            frame,
        } => {
            let (kind, reported) = match frame.kind {
                LossKind::Dropped => ("dropped_frame", Some(true)),
                LossKind::Corrupt => ("corrupt_frame", None),
                LossKind::Incomplete => ("incomplete_frame", None),
                LossKind::FailedBuffer => ("failed_buffer", None),
            };
            json!({
                "kind": kind,
                "source": "framegrabber_sdk",
                "camera_id": camera_id,
                "expected_position": position,
                "frame_id": frame.frame_id,
                "error_code": frame.error_code,
                "error_description": frame.error_description,
                "reported_by_transport": reported,
            })
        }
        Loss::Skipped {
            camera_id,
            position,
            frame_id,
            previous_frame_id,
            next_frame_id,
        } => json!({
            "kind": "dropped_frame",
            "source": "framegrabber_sdk",
            "camera_id": camera_id,
            "expected_position": position,
            "expected_frame_id": frame_id,
            "previous_frame_id": previous_frame_id,
            "next_frame_id": next_frame_id,
            "reported_by_transport": false,
        }),
        Loss::BrokenSequence {
            camera_id,
            previous_frame_id,
            next_frame_id,
            expected_frame_id,
        } => json!({
            "kind": "counter_mismatch",
            "source": "framegrabber_sdk",
            "camera_id": camera_id,
            "previous_frame_id": previous_frame_id,
            "next_frame_id": next_frame_id,
            "counter_name": "sdk_dma_number_sequence",
            "expected_count": expected_frame_id,
            "actual_count": next_frame_id,
        }),
        // These do not concern a frame, so the evidence must not have them.
        Loss::Acknowledgement { .. }
        | Loss::Integrity(_)
        | Loss::Correspondence(_)
        | Loss::CaptureEnded { .. } => Value::Null,
    };
    if let Some(fields) = entry.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    entry
}

fn configuration(stored: &mut Stored, content: &Content) -> Result<(), Failure> {
    let (applied, requested) = (&content.session.applied, &content.session.requested);
    let windows = content.segment.windows;
    let path = "/Video/recording/configuration";
    stored.group(
        path,
        &[
            (
                "fps",
                Expected::Real(applied.settings().hardware.frame_rate_hz),
            ),
            (
                "pre_trigger_frames",
                Expected::Integer(windows.pre_trigger_frames.into()),
            ),
            (
                "post_trigger_frames",
                Expected::Integer(windows.post_trigger_frames.get().into()),
            ),
            (
                "configuration_revision",
                Expected::Integer(content.session.revision.into()),
            ),
            (
                "resolved_configuration_json",
                Expected::Text(applied.canonical_json()),
            ),
            ("configuration_sha256", Expected::Text(applied.sha256())),
            (
                "requested_configuration_json",
                Expected::Text(requested.canonical_json()),
            ),
            (
                "requested_configuration_sha256",
                Expected::Text(requested.sha256()),
            ),
            (
                "filename_template",
                Expected::Text(applied.settings().recording.filename.as_str()),
            ),
            ("output_filename", Expected::Text(content.file_name)),
        ],
    )?;
    stored.text(
        &format!("{path}/effective-session.toml"),
        applied.effective_toml(),
    )
}

fn trigger(stored: &mut Stored, content: &Content) -> Result<(), Failure> {
    let segment = content.segment;
    let trigger = &segment.trigger;
    let route = trigger.request.route.as_ref();
    let (high, low) = (&trigger.acknowledgement.high, &trigger.acknowledgement.low);
    let path = "/Video/recording/recording_trigger";
    stored.group(
        path,
        &[
            (
                "event_id",
                Expected::Text(segment.identity.event_id.as_str()),
            ),
            (
                "request_source",
                Expected::Text(trigger.request.source.as_str()),
            ),
            ("request_detected_ns", time(trigger.request.detected_ns)),
            (
                "configured_input",
                Expected::Text(&content.configured_input),
            ),
            ("decision_timestamp_ns", time(trigger.decided_ns)),
            ("decision", Expected::Text("accepted")),
            ("boundary_committed_ns", time(trigger.committed_ns)),
            (
                "acknowledgement_route_startup_validated",
                Expected::Boolean(route.is_some_and(|route| route.validated)),
            ),
            (
                "acknowledgement_route_startup_json",
                Expected::Text(&content.route_json),
            ),
            ("acknowledgement_high_started_ns", time(high.started_ns)),
            ("acknowledgement_high_completed_ns", time(high.completed_ns)),
            ("acknowledgement_low_started_ns", time(low.started_ns)),
            ("acknowledgement_low_completed_ns", time(low.completed_ns)),
            (
                "acknowledgement_failure",
                Expected::Text(&content.acknowledgement_failure),
            ),
        ],
    )?;
    let cameras = segment
        .cameras
        .iter()
        .map(|camera| camera.camera_id.as_str());
    stored.texts(&format!("{path}/boundary_camera_id"), cameras)?;
    let ids = trigger.boundary.frame_ids.iter().copied();
    stored.numbers(&format!("{path}/boundary_frame_id"), ids)
}

fn rejections(stored: &mut Stored, content: &Content) -> Result<(), Failure> {
    let rejections = &content.segment.rejections;
    let rows = rejections.rows.iter();
    let limit = rejections.limit.as_ref().map_or("", |limit| limit.as_str());
    let path = "/Video/recording/rejected_triggers";
    stored.group(
        path,
        &[
            (
                "omitted_count",
                Expected::Integer(rejections.omitted.into()),
            ),
            ("limit", Expected::Text(limit)),
        ],
    )?;
    let column = |name| format!("{path}/{name}");
    // Times that are too large for the column cannot be stored as such, so a
    // wrapped number never equals the one in the file.
    stored.numbers(
        &column("timestamp_ns"),
        rows.clone().map(|row| row.detected_ns.0 as i64),
    )?;
    stored.numbers(
        &column("decision_timestamp_ns"),
        rows.clone().map(|row| row.decided_ns.0 as i64),
    )?;
    stored.texts(
        &column("reason"),
        rows.clone().map(|row| row.reason.as_str()),
    )?;
    stored.texts(
        &column("source"),
        rows.clone().map(|row| row.source.as_str()),
    )?;
    stored.numbers(
        &column("acknowledgement_route_startup_validated"),
        rows.clone()
            .map(|row| Flag::from(row.route.as_ref().is_some_and(|r| r.validated))),
    )?;
    let inputs = rows.clone().map(|row| &*row.configured_input);
    stored.dictionary(&column("configured_input"), inputs)?;
    let routes = rows.map(|row| row.route.as_ref().map_or("", |route| &route.details_json));
    stored.dictionary(&column("acknowledgement_route_startup_json"), routes)
}

fn settings(
    stored: &mut Stored,
    path: &str,
    content: &Content,
    camera: &CameraContent,
) -> Result<(), Failure> {
    let settings = &camera.settings.settings;
    let region = settings.readout_region;
    let [x, y, width, height] =
        [region.x(), region.y(), region.width(), region.height()].map(i128::from);
    let (format, depth) = match content.session.applied.settings().pixel_format {
        PixelFormat::Mono8 => ("Mono8", 8),
        PixelFormat::Mono10 => ("Mono10", 10),
        PixelFormat::Mono12 => ("Mono12", 12),
    };
    stored.group(
        &format!("{path}/settings"),
        &[
            ("roi", Expected::Integers(&[x, y, width, height])),
            ("image_shape", Expected::Integers(&[height, width])),
            ("pixel_format", Expected::Text(format)),
            ("bit_depth", Expected::Integer(depth)),
            (
                "exposure_time_us",
                Expected::Real(settings.exposure_time_us),
            ),
            ("gain_db", Expected::Real(settings.gain_db)),
            ("black_level", Expected::Real(settings.black_level)),
            ("gamma", Expected::Real(settings.gamma)),
            (
                "reverse_horizontal",
                Expected::Boolean(settings.reverse_horizontal),
            ),
            (
                "reverse_vertical",
                Expected::Boolean(settings.reverse_vertical),
            ),
        ],
    )
}

fn timing(stored: &mut Stored, path: &str, camera: &CameraContent) -> Result<(), Failure> {
    let timing = &camera.timing;
    let counts = [timing.frame_id_gaps, timing.longest_interval_ns];
    let texts = counts.map(|count| count.to_string());
    // Only numbers that need more than 63 bits are stored as text.
    let long = |index: usize| match i64::try_from(counts[index]) {
        Ok(count) => Expected::Integer(count.into()),
        Err(_) => Expected::Text(&texts[index]),
    };
    let mut expected = vec![
        ("clock_source", Expected::Text(&timing.clock_source)),
        (
            "observed_frames",
            Expected::Integer(timing.observed_frames.into()),
        ),
        (
            "nonmonotonic_timestamps",
            Expected::Integer(timing.nonmonotonic_timestamps.into()),
        ),
        ("stall_count", Expected::Integer(timing.stall_count.into())),
        ("frame_id_gaps", long(0)),
        ("longest_interval_ns", long(1)),
        ("drift_ns", Expected::Integer(timing.drift_ns.into())),
        ("sustained_drift", Expected::Boolean(timing.sustained_drift)),
    ];
    let known = [
        ("configured_rate_hz", timing.configured_rate_hz),
        ("observed_rate_hz", timing.observed_rate_hz),
        ("receive_rate_hz", timing.receive_rate_hz),
        ("segment_rate_hz", timing.segment_rate_hz),
        ("interval_stddev_ns", timing.interval_stddev_ns),
        ("drift_ppm", timing.drift_ppm),
    ];
    let known = known.into_iter();
    expected.extend(known.filter_map(|(name, value)| Some((name, Expected::Real(value?)))));
    stored.group(&format!("{path}/timing"), &expected)
}

fn accounting(stored: &mut Stored, path: &str, camera: &CameraContent) -> Result<(), Failure> {
    let frames = &camera.frames.frames;
    let count = |matches: fn(&Delivery<_>) -> bool| {
        let count = frames
            .iter()
            .filter(|frame| matches(&frame.delivery))
            .count();
        Expected::Integer(count as i128)
    };
    let observed = count(|_| true);
    stored.group(
        &format!("{path}/accounting"),
        &[
            ("source", Expected::Text("framegrabber_sdk")),
            ("expected_input_pulses", observed),
            ("generated_camera_triggers", observed),
            (
                "accepted_frames",
                count(|d| matches!(d, Delivery::Accepted { .. })),
            ),
            (
                "transport_events",
                count(|d| matches!(d, Delivery::Lost(_))),
            ),
            (
                "camera_dropped_frame_count",
                count(|d| matches!(d, Delivery::Lost(l) if l.kind == LossKind::Dropped)),
            ),
            (
                "camera_frame_corrupt_count",
                count(|d| matches!(d, Delivery::Lost(l) if l.kind == LossKind::Corrupt)),
            ),
            (
                "incomplete_frame_count",
                count(|d| {
                    matches!(d, Delivery::Lost(l)
                        if matches!(l.kind, LossKind::Incomplete | LossKind::FailedBuffer))
                }),
            ),
            ("trigger_count_tolerance", Expected::Integer(0)),
        ],
    )?;
    let latencies = frames.iter().map(|frame| match &frame.delivery {
        Delivery::Accepted { image, .. } => image.acquisition_latency_ns as i64,
        Delivery::Lost(_) => 0,
    });
    stored.numbers(
        &format!("{path}/accounting/acquisition_latency_ns"),
        latencies,
    )
}

const FRAME_ID_SOURCE: (&str, Expected) = ("source", Expected::Text("sdk-dma-number"));

fn observations(stored: &mut Stored, path: &str, camera: &CameraContent) -> Result<(), Failure> {
    let frames = camera.frames.frames.iter();
    let path = format!("{path}/observations");
    let column = |name| format!("{path}/{name}");
    stored.group(&path, &[])?;

    // The column has the attribute only if it is also the one of the images.
    let all_accepted = frames.clone().all(|frame| frame.image().is_some());
    let source = if all_accepted {
        &[FRAME_ID_SOURCE][..]
    } else {
        &[]
    };
    let ids = frames.clone().map(|frame| match &frame.delivery {
        Delivery::Accepted { frame_id, .. } => Some(*frame_id),
        Delivery::Lost(lost) => lost.frame_id,
    });
    stored.numbers_with(
        &column("frame_id"),
        ids.clone().map(|id| id.unwrap_or(0)),
        source,
    )?;
    let known = ids.map(|id| Flag::from(id.is_some()));
    stored.numbers(&column("frame_id_available"), known)?;

    let received = frames.clone().map(|frame| frame.received_ns.0 as i64);
    stored.numbers(&column("timestamp_ns"), received.clone())?;
    stored.numbers(&column("received_timestamp_ns"), received)?;

    let transfers = frames.clone().map(|frame| match &frame.delivery {
        Delivery::Accepted { image, .. } => image.transferred_ns.map(|time| time.0),
        Delivery::Lost(_) => None,
    });
    let known = transfers.clone().map(|time| Flag::from(time.is_some()));
    stored.numbers(&column("device_timestamp_available"), known.clone())?;
    stored.numbers(&column("raw_ticks_available"), known)?;
    let times = transfers.clone().map(|time| time.unwrap_or(0));
    stored.numbers(&column("device_timestamp_ns"), times.clone())?;
    stored.numbers(&column("raw_ticks"), times)?;
    let frequencies = transfers.clone().map(|time| match time {
        Some(_) => Bits::from(1_000_000_000.0),
        None => Bits::from(f64::NAN),
    });
    stored.numbers(&column("tick_frequency_hz"), frequencies)?;

    let statuses = frames.clone().map(|frame| match &frame.delivery {
        Delivery::Accepted { .. } => "accepted",
        Delivery::Lost(lost) => match lost.kind {
            LossKind::Dropped => "dropped",
            LossKind::Corrupt => "corrupt",
            LossKind::Incomplete => "incomplete",
            LossKind::FailedBuffer => "failed_buffer",
        },
    });
    stored.dictionary(&column("status"), statuses)?;
    stored.dictionary(
        &column("source"),
        frames.clone().map(|_| "framegrabber_sdk"),
    )?;
    stored.dictionary(&column("clock_source"), frames.map(|_| "host-monotonic"))?;
    let clocks = transfers.clone().map(|time| match time {
        Some(_) => "sdk-dma-transfer",
        None => "",
    });
    stored.dictionary(&column("device_clock_source"), clocks)?;
    let reasons = transfers.map(|time| match time {
        Some(_) => "FG_TIMESTAMP_LONG / FG_TIMESTAMP_LONG_FREQUENCY",
        None => "device timestamp unavailable",
    });
    stored.dictionary(&column("device_clock_reason"), reasons)
}

/// The columns with one row for each image.
fn image_columns(stored: &mut Stored, path: &str, camera: &CameraContent) -> Result<(), Failure> {
    let mut ids = Vec::new();
    let mut times = Vec::new();
    for frame in &camera.frames.frames {
        if let Delivery::Accepted { frame_id, .. } = frame.delivery {
            ids.push(frame_id);
            times.push(frame.received_ns.0 as i64);
        }
    }
    let ids = ids.into_iter();
    stored.numbers_with(&format!("{path}/frame_id"), ids, &[FRAME_ID_SOURCE])?;
    stored.numbers(&format!("{path}/timestamp_ns"), times.into_iter())
}

fn is_layout_of(images: &StoredImages, content: &Content, camera: &CameraContent) -> bool {
    let settings = content.session.applied.settings();
    let region = camera.settings.settings.readout_region;
    let sample_type = match settings.pixel_format {
        PixelFormat::Mono8 => "uint8",
        PixelFormat::Mono10 | PixelFormat::Mono12 => "uint16",
    };
    let (count, height, width) = (
        camera.frames.accounting.accepted,
        region.height(),
        region.width(),
    );
    let level = u32::from(settings.recording.gzip_compression_level);
    images.count == count
        && (images.height, images.width) == (height, width)
        && images.sample_type == sample_type
        && images.chunks.as_deref() == Some(&[1, height.min(256), width])
        && images.compression == Some(Compression::Gzip { level: Some(level) })
        && images.shuffled
        && images.checksums
}

//! Everything in a recording but the images.

use std::collections::HashMap;

use cam_recorder_events::{FrameIdSource, FrameSource, FrameStatus};
use cam_recorder_recording::layout::DICTIONARY;
use cam_recorder_segments::Received;
use cam_recorder_timing::TRANSFER_CLOCK;

use super::{CompletionState, images::chunk_rows};
use crate::{
    CapturedImage, Failure,
    content::{CameraContent, Content, fill_unknown},
    hdf5::{Column, Dataset, File, Group, ImageLayout, Images, Value},
};

const VIDEO: &str = "/Video";
pub(super) const RECORDING: &str = "/Video/recording";
const SOURCE: &str = "cam-recorder";
const SCHEMA_VERSION: i64 = 4;
const HOST_CLOCK: &str = "host-monotonic";
const TRANSFER_CLOCK_REASON: &str = "FG_TIMESTAMP_LONG / FG_TIMESTAMP_LONG_FREQUENCY";
const NO_TRANSFER_CLOCK_REASON: &str = "device timestamp unavailable";
const TRANSFER_CLOCK_HZ: f64 = 1e9;
/// Stands for the receive time of a frame when nobody read the clock.
const UNKNOWN_TIME: i64 = -1;

/// Writes all metadata and returns the empty image datasets of the cameras.
pub(super) fn write_metadata(file: &File, content: &Content) -> Result<Vec<Images>, Failure> {
    let video = file.create_group(VIDEO)?;
    video.set("source", Value::Text(SOURCE))?;
    video.set(
        "cam_recorder_schema_version",
        Value::Integer(SCHEMA_VERSION),
    )?;
    write_recording(file, content)?;
    write_rejections(file, content)?;
    write_configuration(file, content)?;
    write_trigger(file, content)?;
    let cameras = content.cameras.iter();
    cameras
        .map(|camera| write_camera(file, content, camera))
        .collect()
}

fn write_recording(file: &File, content: &Content) -> Result<(), Failure> {
    write_outcome(&file.create_group(RECORDING)?, content)
}

/// Writes the attributes and columns of the recording itself. They have what can
/// change after the capture.
fn write_outcome(recording: &Group, content: &Content) -> Result<(), Failure> {
    // Frames received until then are from before the trigger. The time of the
    // request stands with the trigger.
    let boundary = signed(content.segment.trigger.boundary.timestamp_ns.0)?;
    recording.set("trigger_timestamp_ns", Value::Integer(boundary))?;
    let state = CompletionState::Incomplete.as_str();
    recording.set("completion_state", Value::Text(state))?;
    recording.set("valid", Value::Boolean(content.outcome.is_valid()))?;
    recording.set("capture_complete", Value::Boolean(content.is_complete()))?;
    // It can be long, so the ones before it stay close together.
    recording.set("failure_cause", Value::Text(&content.failure_cause))?;
    recording.write_texts("losses", &content.losses.texts)?;
    recording.write_texts("evidence", &content.losses.evidence)?;
    Ok(())
}

/// Replaces what [`write_outcome`] has written before.
///
/// This makes a new group of the recording and leaves the old one as it is. So
/// one place in the group above decides which outcome the file has, and that
/// place changes last.
pub(super) fn replace_outcome(file: &File, content: &Content) -> Result<(), Failure> {
    let new = file.create_unnamed_group()?;
    write_outcome(&new, content)?;
    let old = file.group(RECORDING)?;
    for member in ["configuration", "recording_trigger", "rejected_triggers"] {
        new.share(&old, member)?;
    }
    drop(old);
    let video = file.group(VIDEO)?;
    // The library reuses the space of the old one, so nothing may be written
    // after this but the name.
    video.remove("recording")?;
    Ok(new.enter(&video, "recording")?)
}

fn write_rejections(file: &File, content: &Content) -> Result<(), Failure> {
    let rejections = &content.segment.rejections;
    let rows = &rejections.rows;
    let group = file.create_group("/Video/recording/rejected_triggers")?;
    group.set("omitted_count", Value::Integer(signed(rejections.omitted)?))?;
    let limit = rejections.limit.as_ref().map_or("", |limit| limit.as_str());
    group.set("limit", Value::Text(limit))?;

    let times = |time: fn(&cam_recorder_segments::Rejection) -> u64| {
        rows.iter()
            .map(|row| signed(time(row)))
            .collect::<Result<Vec<_>, _>>()
    };
    group.write(
        "timestamp_ns",
        Column::Signed(&times(|row| row.detected_ns.0)?),
    )?;
    group.write(
        "decision_timestamp_ns",
        Column::Signed(&times(|row| row.decided_ns.0)?),
    )?;
    let texts: Vec<_> = rows.iter().map(|row| row.reason.as_str()).collect();
    group.write_texts("reason", &texts)?;
    let texts: Vec<_> = rows.iter().map(|row| row.source.as_str()).collect();
    group.write_texts("source", &texts)?;
    let routes = || rows.iter().map(|row| row.route.as_ref());
    let validated: Vec<_> = routes()
        .map(|route| route.is_some_and(|r| r.validated))
        .collect();
    group.write(
        "acknowledgement_route_startup_validated",
        Column::Boolean(&validated),
    )?;
    let inputs = rows.iter().map(|row| &*row.configured_input);
    write_dictionary(&group, "configured_input", inputs)?;
    let details = routes().map(|route| route.map_or("", |route| &*route.details_json));
    write_dictionary(&group, "acknowledgement_route_startup_json", details)
}

fn write_configuration(file: &File, content: &Content) -> Result<(), Failure> {
    let session = content.session;
    let settings = session.applied.settings();
    let window = content.segment.window;
    let group = file.create_group("/Video/recording/configuration")?;
    group.set("fps", Value::Real(settings.hardware.frame_rate_hz))?;
    let frames = |count: u32| Value::Integer(count.into());
    group.set("pre_trigger_frames", frames(window.pre_trigger_frames()))?;
    group.set("post_trigger_frames", frames(window.post_trigger_frames()))?;
    group.set(
        "configuration_revision",
        Value::Integer(signed(session.revision)?),
    )?;
    for (name, text) in [
        (
            "resolved_configuration_json",
            session.applied.canonical_json(),
        ),
        ("configuration_sha256", session.applied.sha256()),
        (
            "requested_configuration_json",
            session.requested.canonical_json(),
        ),
        ("requested_configuration_sha256", session.requested.sha256()),
        ("filename_template", settings.recording.filename.as_str()),
        ("output_filename", content.file_name),
    ] {
        group.set(name, Value::Text(text))?;
    }
    group.write_text("effective-session.toml", session.applied.effective_toml())?;
    Ok(())
}

fn write_trigger(file: &File, content: &Content) -> Result<(), Failure> {
    let trigger = &content.segment.trigger;
    let request = &trigger.request;
    let (high, low) = (&trigger.acknowledgement.high, &trigger.acknowledgement.low);
    let group = file.create_group("/Video/recording/recording_trigger")?;
    for (name, text) in [
        ("event_id", content.segment.identity.event_id.as_str()),
        ("request_source", request.source.as_str()),
        ("configured_input", &content.configured_input),
        ("decision", "accepted"),
        ("acknowledgement_route_startup_json", &content.route_json),
        ("acknowledgement_failure", &content.acknowledgement_failure),
    ] {
        group.set(name, Value::Text(text))?;
    }
    for (name, time) in [
        ("request_detected_ns", request.detected_ns),
        ("decision_timestamp_ns", trigger.decided_ns),
        ("boundary_committed_ns", trigger.committed_ns),
        ("acknowledgement_high_started_ns", high.started_ns),
        ("acknowledgement_high_completed_ns", high.completed_ns),
        ("acknowledgement_low_started_ns", low.started_ns),
        ("acknowledgement_low_completed_ns", low.completed_ns),
    ] {
        group.set(name, Value::Integer(signed(time.0)?))?;
    }
    let validated = request.route.as_ref().is_some_and(|route| route.validated);
    group.set(
        "acknowledgement_route_startup_validated",
        Value::Boolean(validated),
    )?;

    let cameras = content.segment.cameras().iter();
    let cameras: Vec<_> = cameras.map(|camera| &camera.camera_id).collect();
    group.write_texts("boundary_camera_id", &cameras)?;
    group.write(
        "boundary_frame_id",
        Column::Unsigned(&trigger.boundary.frame_ids),
    )?;
    Ok(())
}

fn write_camera(file: &File, content: &Content, camera: &CameraContent) -> Result<Images, Failure> {
    let slot = 1 + camera.name as usize;
    let path = format!("/Video/Camera_{slot}");
    let group = file.create_group(&path)?;
    group.set("id", Value::Text(&camera.frames.camera_id))?;
    write_settings(&file.create_group(&format!("{path}/settings"))?, camera)?;
    write_timing(&file.create_group(&format!("{path}/timing"))?, camera)?;
    write_accounting(&file.create_group(&format!("{path}/accounting"))?, camera)?;

    let observations = file.create_group(&format!("{path}/observations"))?;
    let observed_ids = write_observations(&observations, camera)?;
    drop(observations);
    let (ids, times): (Vec<_>, Vec<_>) = camera
        .stored_frames()
        .map(|frame| (frame.id, frame.received_ns))
        .unzip();
    // Without a lost frame both pairs of columns are equal and are stored once.
    let frame_ids = if ids.len() == camera.frames.frames.len() {
        for name in ["frame_id", "timestamp_ns"] {
            group.link(&format!("observations/{name}"), name)?;
        }
        observed_ids
    } else {
        let times = times
            .into_iter()
            .map(signed)
            .collect::<Result<Vec<_>, _>>()?;
        group.write("timestamp_ns", Column::Signed(&times))?;
        group.write("frame_id", Column::Unsigned(&ids))?
    };
    frame_ids.set("source", Value::Text(FrameIdSource::SdkDmaNumber.as_str()))?;

    let shape = camera.shape;
    let recording = &content.session.applied.settings().recording;
    let images = group.create_images(&ImageLayout {
        images: ids.len() as u64,
        height: shape.height() as u64,
        width: shape.width() as u64,
        chunk_rows: chunk_rows(camera) as u64,
        wide: shape.format().bytes_per_sample() == 2,
        compression_level: recording.gzip_compression_level,
    })?;
    Ok(images)
}

fn write_settings(group: &Group, camera: &CameraContent) -> Result<(), Failure> {
    let settings = &camera.settings.settings;
    let region = settings.readout_region;
    let mut roi = [0; 4];
    for (stored, value) in roi.iter_mut().zip(region.to_array()) {
        *stored = signed(value)?;
    }
    group.set("roi", Value::Integers(&roi))?;
    group.set("image_shape", Value::Integers(&[roi[3], roi[2]]))?;
    let format = camera.shape.format();
    group.set("pixel_format", Value::Text(format.name()))?;
    group.set(
        "bit_depth",
        Value::Integer(format.significant_bits().into()),
    )?;
    for (name, value) in [
        ("exposure_time_us", settings.exposure_time_us),
        ("gain_db", settings.gain_db),
        ("black_level", settings.black_level),
        ("gamma", settings.gamma),
    ] {
        group.set(name, Value::Real(value))?;
    }
    group.set(
        "reverse_horizontal",
        Value::Boolean(settings.reverse_horizontal),
    )?;
    group.set(
        "reverse_vertical",
        Value::Boolean(settings.reverse_vertical),
    )?;
    Ok(())
}

/// Values that are not known are left out.
fn write_timing(group: &Group, camera: &CameraContent) -> Result<(), Failure> {
    let timing = &camera.timing;
    group.set("clock_source", Value::Text(&timing.clock_source))?;
    for (name, value) in [
        ("configured_rate_hz", timing.configured_rate_hz),
        ("observed_rate_hz", timing.observed_rate_hz),
        ("receive_rate_hz", timing.receive_rate_hz),
        ("segment_rate_hz", timing.segment_rate_hz),
        ("interval_stddev_ns", timing.interval_stddev_ns),
        ("drift_ppm", timing.drift_ppm),
    ] {
        if let Some(value) = value {
            group.set(name, Value::Real(value))?;
        }
    }
    for (name, value) in [
        ("observed_frames", timing.observed_frames),
        ("frame_id_gaps", timing.frame_id_gaps),
        ("nonmonotonic_timestamps", timing.nonmonotonic_timestamps),
        ("longest_interval_ns", timing.longest_interval_ns),
        ("stall_count", timing.stall_count),
    ] {
        match i64::try_from(value) {
            Ok(value) => group.set(name, Value::Integer(value))?,
            Err(_) => group.set(name, Value::Text(&value.to_string()))?,
        }
    }
    group.set("drift_ns", Value::Integer(timing.drift_ns))?;
    group.set("sustained_drift", Value::Boolean(timing.sustained_drift))?;
    Ok(())
}

fn write_accounting(group: &Group, camera: &CameraContent) -> Result<(), Failure> {
    let counts = &camera.frames.accounting;
    group.set("source", Value::Text(FrameSource::FramegrabberSdk.as_str()))?;
    for (name, count) in [
        ("expected_input_pulses", counts.observed),
        ("generated_camera_triggers", counts.observed),
        ("accepted_frames", counts.accepted),
        (
            "transport_events",
            counts.dropped + counts.corrupt + counts.incomplete,
        ),
        ("camera_dropped_frame_count", counts.dropped),
        ("camera_frame_corrupt_count", counts.corrupt),
        ("incomplete_frame_count", counts.incomplete),
        ("trigger_count_tolerance", 0),
    ] {
        group.set(name, Value::Integer(signed(count)?))?;
    }
    let latency = |frame: &Received<CapturedImage>| {
        let frame = frame.as_ref();
        frame.map_or(Ok(UNKNOWN_TIME), |frame| {
            signed(frame.image.acquisition_latency_ns)
        })
    };
    let latencies = camera.frames.frames.iter().map(latency);
    let latencies = latencies.collect::<Result<Vec<_>, _>>()?;
    group.write("acquisition_latency_ns", Column::Signed(&latencies))?;
    Ok(())
}

/// Returns the column with the frame IDs.
fn write_observations(group: &Group, camera: &CameraContent) -> Result<Dataset, Failure> {
    let frames = &camera.frames.frames;
    let observations = || camera.observations.iter();
    // Only accepted frames have to have a number.
    let ids: Vec<_> = observations().map(|frame| frame.id.unwrap_or(0)).collect();
    let ids = group.write("frame_id", Column::Unsigned(&ids))?;
    let available: Vec<_> = observations().map(|frame| frame.id.is_some()).collect();
    group.write("frame_id_available", Column::Boolean(&available))?;

    let received = observations().map(|frame| frame.received_ns.map_or(Ok(UNKNOWN_TIME), signed));
    let received = received.collect::<Result<Vec<_>, _>>()?;
    group.write("received_timestamp_ns", Column::Signed(&received))?;
    // Readers require that this column increases.
    let times = fill_unknown(observations().map(|frame| frame.received_ns));
    let times = times.map(signed).collect::<Result<Vec<_>, _>>()?;
    group.write("timestamp_ns", Column::Signed(&times))?;

    let transfers: Vec<_> = observations().map(|frame| frame.transferred_ns).collect();
    // The clock counts nanoseconds, so its ticks are the time. Unknown ones are
    // stored as 0.
    let times: Vec<_> = transfers.iter().map(|time| time.unwrap_or(0)).collect();
    let available: Vec<_> = transfers.iter().map(Option::is_some).collect();
    for (name, is_known) in [
        ("device_timestamp_ns", "device_timestamp_available"),
        ("raw_ticks", "raw_ticks_available"),
    ] {
        group.write(name, Column::Unsigned(&times))?;
        group.write(is_known, Column::Boolean(&available))?;
    }
    let frequency = |time: &Option<u64>| time.map_or(f64::NAN, |_| TRANSFER_CLOCK_HZ);
    let frequencies: Vec<_> = transfers.iter().map(frequency).collect();
    group.write("tick_frequency_hz", Column::Real(&frequencies))?;

    let statuses: Vec<_> = frames
        .iter()
        .map(|frame| match frame {
            Ok(_) => FrameStatus::Accepted,
            Err(failed) => failed.damage.kind.into(),
        })
        .collect();
    write_dictionary(group, "status", statuses.iter().map(FrameStatus::as_str))?;
    let constant = |text| frames.iter().map(move |_| text);
    write_dictionary(
        group,
        "source",
        constant(FrameSource::FramegrabberSdk.as_str()),
    )?;
    // The time that only keeps the order comes from no clock.
    let clocks = observations().map(|frame| frame.received_ns.map_or("", |_| HOST_CLOCK));
    write_dictionary(group, "clock_source", clocks)?;
    let known = |yes, no| {
        transfers
            .iter()
            .map(move |t| if t.is_some() { yes } else { no })
    };
    write_dictionary(group, "device_clock_source", known(TRANSFER_CLOCK, ""))?;
    let reasons = known(TRANSFER_CLOCK_REASON, NO_TRANSFER_CLOCK_REASON);
    write_dictionary(group, "device_clock_reason", reasons)?;
    Ok(ids)
}

/// Stores each different text once, with its length in front, and for every row
/// the number of its text.
fn write_dictionary<'a>(
    group: &Group,
    name: &str,
    rows: impl Iterator<Item = &'a str>,
) -> Result<(), Failure> {
    let mut numbers = HashMap::new();
    let mut entries = Vec::new();
    let mut codes = Vec::new();
    for text in rows {
        let code = match numbers.get(text) {
            Some(&code) => code,
            None => {
                let code = u32::try_from(numbers.len())?;
                entries.extend(u32::try_from(text.len())?.to_le_bytes());
                entries.extend(text.as_bytes());
                numbers.insert(text, code);
                code
            }
        };
        codes.push(code);
    }
    group.write(name, Column::Codes(&codes))?;
    group.write(&format!("{name}{DICTIONARY}"), Column::Bytes(&entries))?;
    Ok(())
}

/// Recordings store times and counts as signed numbers.
fn signed(value: u64) -> Result<i64, Failure> {
    i64::try_from(value).map_err(|_| format!("{value} is too large for a recording").into())
}

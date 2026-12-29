//! What has to be compared before a session can be called ready.

use super::Comparison;
use cam_recorder_config::Settings;

pub(super) const BOARD_INDEX: &str = "recording.acknowledgement_board_index";

/// Of the frame grabber.
const BOARD: [&str; 4] = ["applet", "model", "data_rate_hz", "front_reference_high"];

/// Of a camera that was found.
const CAMERA: [&str; 5] = [
    "model",
    "board",
    "internal_generator",
    "allocated_buffer_count",
    "capabilities",
];

/// Of a camera whose capabilities are known.
const CAPABILITIES: [&str; 17] = [
    "pixel_format",
    "offset_x",
    "offset_y",
    "width",
    "height",
    "exposure_us",
    "gain",
    "black_level",
    "gamma",
    "frame_rate_hz",
    "pulse_width_us",
    "reverse_x",
    "reverse_y",
    "roi_x_bounds",
    "roi_y_bounds",
    "data_rate_hz",
    "transfer_clock_hz",
];

/// The names of all comparisons of a session with hardware that fits, see
/// [`HardwareFindings::comparisons`](super::HardwareFindings::comparisons).
pub fn required_comparisons(settings: &Settings) -> Vec<String> {
    missing(settings, |_| true, |_| false)
}

/// The names of the comparisons that nobody made. Those that make no sense
/// without another one are left out if that one failed or is missing itself.
pub(super) fn not_compared(settings: &Settings, comparisons: &[Comparison]) -> Vec<String> {
    let find = |name: &str| {
        comparisons
            .iter()
            .find(|comparison| comparison.name == name)
    };
    missing(
        settings,
        |name| find(name).is_some_and(|comparison| comparison.passed),
        |name| find(name).is_some(),
    )
}

fn missing(
    settings: &Settings,
    passed: impl Fn(&str) -> bool,
    is_known: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut names = vec!["hardware.board_serial".to_owned()];
    let below = |first: &str, others: &[&str]| -> Vec<String> {
        let (group, _) = first.split_once('.').unwrap_or((first, ""));
        let others = others.iter().filter(|_| passed(first));
        others.map(|name| format!("{group}.{name}")).collect()
    };
    names.extend(below("hardware.board_serial", &BOARD));
    for camera in settings.cameras.keys() {
        let id = format!("{camera}.hardware_id");
        let found = below(&id, &CAMERA);
        names.push(id);
        names.extend(found);
        names.extend(below(&format!("{camera}.capabilities"), &CAPABILITIES));
    }
    if passed("hardware.board_serial") {
        names.push(BOARD_INDEX.into());
    }
    names.retain(|name| !is_known(name));
    names
}

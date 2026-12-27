//! The only place that knows the rules by which the events crate judges a log.

use cam_recorder_events::Conflict;

/// Whether only the recording is in doubt that the line is about. Every other
/// conflict, also one of a later version, is about the whole log.
pub(crate) fn is_about_one_recording(conflict: Conflict) -> bool {
    matches!(
        conflict,
        Conflict::Place
            | Conflict::NeverAccepted
            | Conflict::RepeatedAcceptance
            | Conflict::Acceptance
            | Conflict::RecordingPath
            | Conflict::Verdict
    )
}

/// Whether the end counts other results than the lines before it. That follows
/// if one of these recordings is in doubt.
pub(crate) fn is_about_counts(conflict: Conflict) -> bool {
    matches!(conflict, Conflict::Count { .. })
}

/// Whether the reason can be that a line before it is damaged. Then no other line
/// denies what it says.
pub(crate) fn only_lacks_line(conflict: Conflict, log_has_damage: bool) -> bool {
    log_has_damage
        && matches!(
            conflict,
            Conflict::Place | Conflict::NeverAccepted | Conflict::Settings | Conflict::Verdict
        )
}

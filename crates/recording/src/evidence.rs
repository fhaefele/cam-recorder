//! What a recording says about lost and damaged frames.

use crate::json::Object;
use serde_json::Value;

/// The kinds that leave a frame position without an image.
const FRAME_LOSSES: [&str; 4] = [
    "dropped_frame",
    "corrupt_frame",
    "incomplete_frame",
    "failed_buffer",
];

const DETAILS: [&str; 11] = [
    "expected_position",
    "expected_frame_id",
    "previous_frame_id",
    "next_frame_id",
    "frame_id",
    "counter_name",
    "expected_count",
    "actual_count",
    "error_code",
    "error_description",
    "reported_by_transport",
];

pub(crate) fn is_frame_loss(kind: &str) -> bool {
    FRAME_LOSSES.contains(&kind)
}

/// The text that a recording stores for an entry under `losses`, or `None` if
/// the entry does not say what happened to which camera.
pub(crate) fn describe(entry: &Object) -> Option<String> {
    let mut text = format!(
        "kind={}; source={}; camera={}",
        entry.get("kind").map(shown)?,
        entry.get("source").map(shown)?,
        entry.get("camera_id").map(shown)?
    );
    for name in DETAILS {
        if let Some(value) = entry.get(name).filter(|value| !value.is_null()) {
            text += &format!("; {name}={}", shown(value));
        }
    }
    Some(text)
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn descriptions_name_every_known_detail_in_a_fixed_order() {
        let entry = json::object(
            r#"{"camera_id": "SYN-C", "reported_by_transport": false, "frame_id": 12,
                "source": "pylon_adapter", "expected_position": 4, "kind": "dropped_frame",
                "expected_frame_id": null, "error_description": "späť", "other": 1}"#,
        )
        .unwrap();
        assert_eq!(
            describe(&entry).unwrap(),
            "kind=dropped_frame; source=pylon_adapter; camera=SYN-C; expected_position=4; \
             frame_id=12; error_description=späť; reported_by_transport=False"
        );
        assert_eq!(
            describe(&json::object(r#"{"kind": "dropped_frame"}"#).unwrap()),
            None
        );
    }
}

//! What a recording says against itself.

use cam_recorder_events::{FrameIdSource, FrameSource, FrameStatus};
use cam_recorder_recording::stored_text::{storable, storable_cause};
use cam_recorder_segments::{DamageKind, Loss};
use serde_json::{Value, json};

/// The most bytes of a list of texts that readers accept. All entries take as
/// many bytes as the longest.
const MAX_LIST_BYTES: usize = 4 << 20;
const MAX_LOSS_BYTES: usize = 4000;
/// Short enough to be cut nowhere else, also with every character escaped.
const MAX_DESCRIPTION_BYTES: usize = 600;

/// The losses of a segment as far as a recording can hold them.
pub(crate) struct Losses {
    /// One text for each loss, and one more if some had to be left out.
    pub texts: Vec<String>,
    /// The losses that concern single frames.
    pub frames: Vec<Loss>,
    /// `frames` as JSON.
    pub evidence: Vec<String>,
}

impl Losses {
    pub fn new<'a>(losses: impl Iterator<Item = &'a Loss>) -> Self {
        let mut kept = Self {
            texts: Vec::new(),
            frames: Vec::new(),
            evidence: Vec::new(),
        };
        let mut width = 100;
        let mut losses = losses.peekable();
        while let Some(loss) = losses.peek() {
            let loss = with_storable_text(loss);
            let text = storable(&loss.to_string(), MAX_LOSS_BYTES).into_owned();
            let evidence = evidence(&loss);
            width = width
                .max(text.len())
                .max(evidence.as_ref().map_or(0, String::len));
            // One place stays free for the note below.
            if (kept.texts.len() + 2) * width > MAX_LIST_BYTES {
                break;
            }
            kept.texts.push(text);
            if let Some(evidence) = evidence {
                kept.evidence.push(evidence);
                kept.frames.push(loss);
            }
            losses.next();
        }
        let omitted = losses.count();
        if omitted > 0 {
            let note = format!("{omitted} more losses do not fit into the recording");
            kept.texts.push(note);
        }
        kept
    }
}

fn with_storable_text(loss: &Loss) -> Loss {
    let mut loss = loss.clone();
    match &mut loss {
        Loss::Reported { damage, .. } => {
            if let Some(description) = &mut damage.error_description {
                *description = storable(description, MAX_DESCRIPTION_BYTES).into_owned();
            }
        }
        Loss::CaptureEnded { cause } => {
            *cause = storable_cause(cause, MAX_LOSS_BYTES).into_owned();
        }
        _ => {}
    }
    loss
}

/// A loss that concerns a single frame as JSON with sorted keys.
fn evidence(loss: &Loss) -> Option<String> {
    let (camera, mut fields) = match loss {
        Loss::Reported {
            camera_id,
            position,
            frame_id,
            damage,
        } => {
            let status = FrameStatus::from(damage.kind);
            let kind = match damage.kind {
                DamageKind::FailedBuffer => status.as_str().to_owned(),
                _ => format!("{status}_frame"),
            };
            let reported = (damage.kind == DamageKind::Dropped).then_some(true);
            let fields = vec![
                ("error_code", json!(damage.error_code)),
                ("error_description", json!(damage.error_description)),
                ("expected_position", json!(position)),
                ("frame_id", json!(frame_id)),
                ("kind", json!(kind)),
                ("reported_by_transport", json!(reported)),
            ];
            (camera_id, fields)
        }
        Loss::Skipped {
            camera_id,
            position,
            frame_id,
            previous_frame_id,
            next_frame_id,
        } => {
            let fields = vec![
                ("expected_frame_id", json!(frame_id)),
                ("expected_position", json!(position)),
                ("kind", json!("dropped_frame")),
                ("next_frame_id", json!(next_frame_id)),
                ("previous_frame_id", json!(previous_frame_id)),
                ("reported_by_transport", json!(false)),
            ];
            (camera_id, fields)
        }
        Loss::BrokenSequence {
            camera_id,
            previous_frame_id,
            next_frame_id,
            expected_frame_id,
        } => {
            let source = FrameIdSource::SdkDmaNumber.as_str().replace('-', "_");
            let fields = vec![
                ("actual_count", json!(next_frame_id)),
                ("counter_name", json!(format!("{source}_sequence"))),
                ("expected_count", json!(expected_frame_id)),
                ("kind", json!("counter_mismatch")),
                ("next_frame_id", json!(next_frame_id)),
                ("previous_frame_id", json!(previous_frame_id)),
            ];
            (camera_id, fields)
        }
        Loss::Acknowledgement { .. }
        | Loss::Integrity(_)
        | Loss::Correspondence(_)
        | Loss::CaptureEnded { .. } => return None,
    };
    fields.push(("camera_id", json!(camera)));
    fields.push(("source", json!(FrameSource::FramegrabberSdk.as_str())));
    fields.retain(|(_, value)| *value != Value::Null);
    fields.sort_by_key(|(name, _)| *name);
    let fields: Vec<_> = fields
        .iter()
        .map(|(name, value)| format!("\"{name}\": {}", ascii(&value.to_string())))
        .collect();
    Some(format!("{{{}}}", fields.join(", ")))
}

/// JSON in which every character beyond ASCII is escaped.
fn ascii(json: &str) -> String {
    let mut text = String::with_capacity(json.len());
    for character in json.chars() {
        if character.is_ascii() {
            text.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                text += &format!("\\u{unit:04x}");
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use cam_recorder_segments::Damage;

    fn corrupt(position: u64, description: &str) -> Loss {
        Loss::Reported {
            camera_id: "SYN-3".into(),
            position,
            frame_id: Some(40 + position),
            damage: Damage {
                kind: DamageKind::Corrupt,
                error_code: Some(-17),
                error_description: Some(description.into()),
            },
        }
    }

    #[test]
    fn evidence_has_sorted_keys_and_only_ascii() {
        let skipped = Loss::Skipped {
            camera_id: "SYN-5".into(),
            position: 7,
            frame_id: 107,
            previous_frame_id: 106,
            next_frame_id: 108,
        };
        let broken = Loss::BrokenSequence {
            camera_id: "SYN-5".into(),
            previous_frame_id: 9,
            next_frame_id: 4,
            expected_frame_id: 10,
        };
        let ended = Loss::CaptureEnded {
            cause: "stopped".into(),
        };
        let losses = Losses::new([corrupt(2, "müde 𝄞\n\0"), skipped, broken, ended].iter());
        assert_eq!(
            losses.evidence,
            [
                r#"{"camera_id": "SYN-3", "error_code": -17, "error_description": "m\u00fcde \ud834\udd1e\n\ufffd", "expected_position": 2, "frame_id": 42, "kind": "corrupt_frame", "source": "framegrabber_sdk"}"#,
                r#"{"camera_id": "SYN-5", "expected_frame_id": 107, "expected_position": 7, "kind": "dropped_frame", "next_frame_id": 108, "previous_frame_id": 106, "reported_by_transport": false, "source": "framegrabber_sdk"}"#,
                r#"{"actual_count": 4, "camera_id": "SYN-5", "counter_name": "sdk_dma_number_sequence", "expected_count": 10, "kind": "counter_mismatch", "next_frame_id": 4, "previous_frame_id": 9, "source": "framegrabber_sdk"}"#,
            ]
        );
        assert_eq!(losses.texts.len(), 4);
        assert_eq!(losses.texts[3], "capture incomplete: stopped");
    }

    #[test]
    fn losses_that_do_not_fit_are_counted() {
        let long = "ü".repeat(5000);
        let all: Vec<_> = (0..5000).map(|position| corrupt(position, &long)).collect();
        let losses = Losses::new(all.iter());
        let width = losses.texts.iter().map(String::len).max().unwrap();
        assert!(losses.texts.len() * width <= MAX_LIST_BYTES);
        let width = losses.evidence.iter().map(String::len).max().unwrap();
        assert!(losses.evidence.len() * width <= MAX_LIST_BYTES);
        assert_eq!(losses.frames.len(), losses.evidence.len());
        let kept = losses.evidence.len();
        assert!(kept > 1000);
        assert_eq!(losses.texts.len(), kept + 1);
        assert_eq!(
            losses.texts[kept],
            format!("{} more losses do not fit into the recording", 5000 - kept)
        );
    }
}

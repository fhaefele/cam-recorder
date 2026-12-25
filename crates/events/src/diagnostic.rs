use crate::{Fault, json::Fields};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ENTRIES: usize = 16;
const MAX_TOTAL_ENTRIES: usize = 96;
const MAX_NESTING: usize = 3;
const MAX_KEY_CHARS: usize = 128;
const MAX_TEXT_CHARS: usize = 256;
const MAX_CAUSE_CHARS: usize = 4096;

/// Facts about a failure for programs, next to its message for people.
///
/// The size is bounded because an inspector rejects a larger diagnostic: at
/// most 16 entries of at most 256 characters. Longer text is cut and further
/// entries are left out.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Diagnostic(Fields);

/// A single value of a [`Diagnostic`].
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Text(String),
    Unsigned(u64),
    Signed(i64),
    /// Stored as `null` if it is not finite.
    Real(f64),
    Unavailable,
}

impl Diagnostic {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(self, key: &str, value: impl Into<Scalar>) -> Self {
        self.insert(
            key,
            match value.into() {
                Scalar::Text(text) => text.into(),
                Scalar::Unsigned(number) => number.into(),
                Scalar::Signed(number) => number.into(),
                Scalar::Real(number) => number.into(),
                Scalar::Unavailable => Value::Null,
            },
        )
    }

    /// Adds the acquisition fault that led to the failure.
    pub fn with_fault(self, fault: &Fault) -> Self {
        let fault = serde_json::to_value(fault).expect("a fault has text keys");
        self.insert("fault", fault)
    }

    pub fn fields(&self) -> &serde_json::Map<String, Value> {
        &self.0
    }

    fn insert(mut self, key: &str, value: Value) -> Self {
        self.0.insert(key.into(), value);
        let mut remaining = MAX_TOTAL_ENTRIES;
        Self(bounded(self.0, 0, &mut remaining))
    }
}

/// Keeps scalars and nested objects within the limits.
fn bounded(fields: Fields, depth: usize, remaining: &mut usize) -> Fields {
    let kept: Vec<_> = fields
        .into_iter()
        .filter(|(key, value)| {
            key.chars().count() <= MAX_KEY_CHARS
                && match value {
                    Value::Object(_) => depth < MAX_NESTING,
                    Value::Array(_) | Value::Bool(_) => false,
                    _ => true,
                }
        })
        .take(MAX_ENTRIES.min(*remaining))
        .collect();
    *remaining -= kept.len();
    kept.into_iter()
        .map(|(key, value)| {
            let value = match value {
                Value::String(text) => {
                    let is_cause = depth == 1 && matches!(&*key, "reason" | "error_description");
                    let limit = if is_cause {
                        MAX_CAUSE_CHARS
                    } else {
                        MAX_TEXT_CHARS
                    };
                    text.chars().take(limit).collect::<String>().into()
                }
                Value::Object(nested) => bounded(nested, depth + 1, remaining).into(),
                other => other,
            };
            (key, value)
        })
        .collect()
}

impl From<&str> for Scalar {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl From<String> for Scalar {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<u64> for Scalar {
    fn from(number: u64) -> Self {
        Self::Unsigned(number)
    }
}

impl From<i64> for Scalar {
    fn from(number: i64) -> Self {
        Self::Signed(number)
    }
}

impl From<f64> for Scalar {
    fn from(number: f64) -> Self {
        Self::Real(number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FaultEvidence;
    use serde_json::json;

    #[test]
    fn large_facts_are_cut_to_what_an_inspector_accepts() {
        let mut diagnostic = Diagnostic::new()
            .with("actual", "é".repeat(300))
            .with("limit", f64::INFINITY);
        assert_eq!(diagnostic.fields()["actual"], "é".repeat(256));
        assert_eq!(diagnostic.fields()["limit"], Value::Null);
        for number in 0..30_u64 {
            diagnostic = diagnostic.with(&format!("n{number:02}"), number);
        }
        assert_eq!(diagnostic.fields().len(), 16);
    }

    #[test]
    fn a_fault_keeps_its_long_reason() {
        let fault = Fault {
            reason: "x".repeat(5000),
            evidence: FaultEvidence::MissingGroupMember {
                expected: vec!["left".into(), "right".into()],
                observed: vec!["left".into()],
            },
        };
        let diagnostic = Diagnostic::new()
            .with("episode_attempts", 5_u64)
            .with_fault(&fault);
        assert_eq!(
            serde_json::to_value(&diagnostic).unwrap(),
            json!({
                "episode_attempts": 5,
                "fault": {"kind": "missing-group-member", "reason": "x".repeat(4096)},
            })
        );
    }
}

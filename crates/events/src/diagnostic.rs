use crate::{Fault, json::Fields};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_ENTRIES: usize = 16;
/// An inspector accepts 96 entries in total. The fault is the only nested one,
/// and the entries next to it must always have room.
const MAX_FAULT_ENTRIES: usize = 96 - MAX_ENTRIES;
const MAX_NESTING: usize = 3;
const MAX_KEY_CHARS: usize = 128;
const MAX_CAUSE_CHARS: usize = 4096;

/// Facts about a failure for programs, next to its message for people.
///
/// The size is bounded because an inspector rejects a larger diagnostic: at
/// most 16 entries of at most 256 characters. Longer text is cut, and an entry
/// that is added to 16 others is left out.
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
    /// Longer text is cut.
    pub const MAX_TEXT_CHARS: usize = 256;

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
        let has_room = self.0.len() < MAX_ENTRIES || self.0.contains_key(key);
        if has_room && is_accepted(key, &value, 0) {
            let mut remaining = MAX_FAULT_ENTRIES;
            let value = bounded(key, value, 0, &mut remaining);
            self.0.insert(key.into(), value);
        }
        self
    }
}

/// Accepts scalars and nested objects, but no lists and no truth values.
fn is_accepted(key: &str, value: &Value, depth: usize) -> bool {
    key.chars().count() <= MAX_KEY_CHARS
        && match value {
            Value::Object(_) => depth < MAX_NESTING,
            Value::Array(_) | Value::Bool(_) => false,
            _ => true,
        }
}

/// Cuts long text and leaves out the nested entries for which nothing remains.
fn bounded(key: &str, value: Value, depth: usize, remaining: &mut usize) -> Value {
    match value {
        Value::String(text) => {
            let is_cause = depth == 1 && matches!(key, "reason" | "error_description");
            let limit = if is_cause {
                MAX_CAUSE_CHARS
            } else {
                Diagnostic::MAX_TEXT_CHARS
            };
            text.chars().take(limit).collect::<String>().into()
        }
        Value::Object(nested) => {
            let depth = depth + 1;
            let kept: Vec<_> = nested
                .into_iter()
                .filter(|(key, value)| is_accepted(key, value, depth))
                .take(MAX_ENTRIES.min(*remaining))
                .collect();
            *remaining -= kept.len();
            kept.into_iter()
                .map(|(key, value)| {
                    let value = bounded(&key, value, depth, remaining);
                    (key, value)
                })
                .collect::<Fields>()
                .into()
        }
        other => other,
    }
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
        // Entries that come first stay, whatever their names are.
        for number in 0..30_u64 {
            diagnostic = diagnostic.with(&format!("a{number:02}"), number);
        }
        assert_eq!(diagnostic.fields().len(), 16);
        assert_eq!(diagnostic.fields()["limit"], Value::Null);
        assert_eq!(diagnostic.fields()["a13"], 13);
        assert_eq!(diagnostic.fields().get("a14"), None);
        let replaced = diagnostic.with("actual", 7_u64);
        assert_eq!(replaced.fields()["actual"], 7);
        assert_eq!(replaced.fields().len(), 16);
    }

    #[test]
    fn a_large_fault_and_later_entries_do_not_displace_each_other() {
        let many = |prefix: &str| -> Fields {
            (0..16)
                .map(|n| (format!("{prefix}{n:02}"), n.into()))
                .collect()
        };
        let mut facts = Fields::new();
        for n in 0..14 {
            facts.insert(format!("g{n:02}"), many("v").into());
        }
        let fault = Fault {
            reason: "lens fogged".into(),
            evidence: FaultEvidence::Other {
                kind: "lens-fogged".into(),
                facts,
            },
        };
        let mut diagnostic = Diagnostic::new().with_fault(&fault);
        let stored = diagnostic.fields()["fault"].clone();
        for number in 0..15_u64 {
            diagnostic = diagnostic.with(&format!("a{number:02}"), number);
        }
        assert_eq!(diagnostic.fields()["fault"], stored);
        assert_eq!(diagnostic.fields()["a14"], 14);
        assert_eq!(count(diagnostic.fields()), 96);
    }

    fn count(fields: &Fields) -> usize {
        let nested = fields.values().filter_map(Value::as_object).map(count);
        fields.len() + nested.sum::<usize>()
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

use std::{error::Error, fmt, fmt::Write as _};

use crate::{float_text, json, number::Actual};

/// A session that cannot be used, with the key that has to change.
///
/// The message is for the operator and may be reworded. [`Self::field`] and
/// [`Self::diagnostic`] are for programs.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigError {
    field: String,
    message: String,
    diagnostic: Option<Box<Diagnostic>>,
}

/// The refused quantity and what would have been accepted.
#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostic {
    pub actual: Actual,
    pub unit: &'static str,
    pub bounds: Bounds,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bounds {
    pub minimum: Option<i64>,
    pub maximum: Option<i64>,
    pub exclusive_minimum: Option<i64>,
    pub exclusive_maximum: Option<f64>,
    pub increment: Option<i64>,
}

impl ConfigError {
    /// An error whose message is the key followed by `problem`.
    pub(crate) fn new(field: impl Into<String>, problem: impl fmt::Display) -> Self {
        let field = field.into();
        Self {
            message: format!("{field} {problem}"),
            field,
            diagnostic: None,
        }
    }

    /// An error about something larger or smaller than one key.
    pub(crate) fn with_message(field: impl Into<String>, message: String) -> Self {
        Self {
            field: field.into(),
            message,
            diagnostic: None,
        }
    }

    pub(crate) fn measured(mut self, actual: Actual, unit: &'static str, bounds: Bounds) -> Self {
        let shown = match &actual {
            Actual::Unusable => None,
            Actual::Integer(text) | Actual::Decimal(text) => Some(format!("{text} {unit}")),
            Actual::Float(value) => Some(format!("{} {unit}", float_text::shortest(*value))),
            Actual::WideInteger { bits } => Some(format!("a {bits}-bit integer")),
        };
        if let Some(shown) = shown {
            let _ = write!(self.message, " (got {shown})");
        }
        self.diagnostic = Some(Box::new(Diagnostic {
            actual,
            unit,
            bounds,
        }));
        self
    }

    /// The full path of the key, as written in the session file. An inherited
    /// value is named after the `[camera]` table that holds it.
    ///
    /// The timing limits are the exception. They apply to the settings that each
    /// camera ends up with, also after readback, so an exposure is always named
    /// after its camera, as in `camera2.exposure_time_us`.
    ///
    /// Limits that no single key breaks have names of their own:
    /// `configuration`, `camera_count` and `recording.window`. Parts of a value
    /// extend the key, as in `camera2.roi.width`.
    pub fn field(&self) -> &str {
        &self.field
    }

    /// Present when a quantity is out of its limits.
    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        self.diagnostic.as_deref()
    }

    /// The field and its diagnostic as one JSON object.
    ///
    /// `actual` is a JSON number if it is exact as such, a string with every
    /// digit if not, and null for an unusable value.
    pub fn diagnostic_json(&self) -> Option<String> {
        let Diagnostic {
            actual,
            unit,
            bounds,
        } = self.diagnostic()?;
        let (actual, actual_bits) = match actual {
            Actual::Unusable => ("null".to_owned(), None),
            Actual::Integer(digits) => (digits.clone(), None),
            Actual::Float(value) => (float_text::shortest(*value), None),
            Actual::Decimal(digits) => (json::string(digits), None),
            Actual::WideInteger { bits } => ("null".to_owned(), Some(bits.to_string())),
        };
        let integer = |bound: Option<i64>| bound.map(|bound| bound.to_string());
        let entries = [
            ("field", Some(json::string(&self.field))),
            ("actual", Some(actual)),
            ("unit", Some(json::string(unit))),
            ("minimum", integer(bounds.minimum)),
            ("maximum", integer(bounds.maximum)),
            ("exclusive_minimum", integer(bounds.exclusive_minimum)),
            (
                "exclusive_maximum",
                bounds.exclusive_maximum.map(float_text::shortest),
            ),
            ("increment", integer(bounds.increment)),
            ("actual_bits", actual_bits),
        ];
        Some(json::object(
            entries
                .iter()
                .filter_map(|(key, value)| Some((*key, value.as_deref()?))),
        ))
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for ConfigError {}

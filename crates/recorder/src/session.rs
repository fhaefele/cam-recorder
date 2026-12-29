//! Loading the session TOML of `check` and `record`.

use cam_recorder_config::{Actual, ConfigError, LoadProblem, LoadedSession, load};
use cam_recorder_events::{Diagnostic, Failure, Outcome, Scalar, error_text};
use num_bigint::BigInt;
use serde::Serialize;
use std::path::Path;

pub(crate) const CAPACITY_HELP: &str = "\
[recording].recording_capacity limits how many recordings can be capturing, waiting for a writer
or being saved at once. writer_workers limits how many can be written at the same time.
Rename boost_mode to recording_capacity in older session files.";

/// A failure in a JSON document that has more to say.
#[derive(Serialize)]
pub(crate) struct Message<'a> {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<&'a Diagnostic>,
}

impl<'a> Message<'a> {
    pub fn of(failure: &'a Failure) -> Self {
        Self {
            message: failure.to_string(),
            diagnostic: failure.diagnostic.as_ref(),
        }
    }
}

/// Its timing limits can be broken, see [`broken_timing`].
pub(crate) fn load_session(path: &Path) -> Result<LoadedSession, Failure> {
    load(path).map_err(|error| {
        let diagnostic = match &error.problem {
            LoadProblem::Config(problem) => diagnostic(problem),
            LoadProblem::Read(_) | LoadProblem::Changed => None,
        };
        invalid(error_text(&error), diagnostic)
    })
}

/// Why no camera can be started with these settings, with every broken limit. A
/// program gets the values of the first one.
pub(crate) fn broken_timing(session: &LoadedSession) -> Option<Failure> {
    let errors = session.session.settings().timing_errors();
    let first = diagnostic(errors.first()?);
    let errors: Vec<_> = errors.iter().map(ToString::to_string).collect();
    let path = session.path.display();
    Some(invalid(
        format_args!("{path}: {}", errors.join("; ")),
        first,
    ))
}

pub(crate) fn invalid(reason: impl std::fmt::Display, diagnostic: Option<Diagnostic>) -> Failure {
    Failure {
        diagnostic,
        ..Failure::new(
            Outcome::InvalidConfiguration,
            "Invalid configuration",
            reason,
        )
    }
}

/// The refused value and its limits for programs, if the problem has them.
fn diagnostic(problem: &ConfigError) -> Option<Diagnostic> {
    let facts = problem.diagnostic()?;
    let mut diagnostic = Diagnostic::new()
        .with("field", problem.field())
        .with("actual", scalar(&facts.actual))
        .with("unit", facts.unit);
    let bounds = &facts.bounds;
    for (key, bound) in [
        ("minimum", bounds.minimum),
        ("maximum", bounds.maximum),
        ("exclusive_minimum", bounds.exclusive_minimum),
        ("increment", bounds.increment),
    ] {
        if let Some(bound) = bound {
            diagnostic = diagnostic.with(key, Scalar::Signed(bound));
        }
    }
    if let Some(bound) = bounds.exclusive_maximum {
        diagnostic = diagnostic.with("exclusive_maximum", Scalar::Real(bound));
    }
    if let Some(bits) = unprintable_bits(&facts.actual) {
        diagnostic = diagnostic.with("actual_bits", bits);
    }
    Some(diagnostic)
}

/// The size of an integer that is too long for a diagnostic.
fn unprintable_bits(actual: &Actual) -> Option<u64> {
    match actual {
        Actual::WideInteger { bits } => Some(*bits),
        Actual::Integer(digits) if !fits(digits) => Some(digits.parse::<BigInt>().ok()?.bits()),
        _ => None,
    }
}

/// A diagnostic cuts longer text, which would make it another number.
fn fits(digits: &str) -> bool {
    digits.len() <= Diagnostic::MAX_TEXT_CHARS
}

/// A number that JSON readers would round is given as text with every digit, and
/// one with too many digits is left out.
fn scalar(actual: &Actual) -> Scalar {
    match actual {
        Actual::Integer(digits) | Actual::Decimal(digits) if !fits(digits) => Scalar::Unavailable,
        Actual::Unusable | Actual::WideInteger { .. } => Scalar::Unavailable,
        Actual::Integer(digits) => match digits.parse() {
            Ok(number) => Scalar::Signed(number),
            Err(_) => digits
                .parse()
                .map_or_else(|_| digits.clone().into(), Scalar::Unsigned),
        },
        Actual::Float(number) => Scalar::Real(*number),
        Actual::Decimal(digits) => digits.clone().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_exact_or_left_out() {
        let digits = |count: usize| format!("-1{}", "0".repeat(count - 2));
        for (actual, value, bits) in [
            (Actual::Integer("-7".into()), Scalar::Signed(-7), None),
            (
                Actual::Integer(u64::MAX.to_string()),
                Scalar::Unsigned(u64::MAX),
                None,
            ),
            (
                Actual::Integer(digits(256)),
                Scalar::Text(digits(256)),
                None,
            ),
            // 10 to the power of 255 has 848 bits.
            (Actual::Integer(digits(257)), Scalar::Unavailable, Some(848)),
            (
                Actual::Decimal("0.1".repeat(100)),
                Scalar::Unavailable,
                None,
            ),
            (
                Actual::WideInteger { bits: 2400 },
                Scalar::Unavailable,
                Some(2400),
            ),
        ] {
            assert_eq!(scalar(&actual), value);
            assert_eq!(unprintable_bits(&actual), bits);
        }
    }
}

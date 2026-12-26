//! Loading the session TOML of `check` and `record`.

use cam_recorder_config::{Actual, ConfigError, LoadProblem, LoadedSession, load};
use cam_recorder_events::{Diagnostic, Failure, Outcome, Scalar};
use std::path::Path;

/// Loads a session that cameras can be started with.
pub(crate) fn load_session(path: &Path) -> Result<LoadedSession, Failure> {
    let loaded = load(path).map_err(|error| {
        let diagnostic = match &error.problem {
            LoadProblem::Config(problem) => diagnostic(problem),
            LoadProblem::Read(_) | LoadProblem::Changed => None,
        };
        invalid(error, diagnostic)
    })?;
    loaded
        .session
        .settings()
        .check_timing()
        .map_err(|problem| {
            let path = loaded.path.display();
            invalid(format_args!("{path}: {problem}"), diagnostic(&problem))
        })?;
    Ok(loaded)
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
    if let Actual::WideInteger { bits } = facts.actual {
        diagnostic = diagnostic.with("actual_bits", bits);
    }
    Some(diagnostic)
}

/// A number that JSON readers would round is given as text with every digit.
fn scalar(actual: &Actual) -> Scalar {
    match actual {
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

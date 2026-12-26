//! Output of the commands that print a result and end.

use crate::{
    Failure, Outcome, json,
    style::{Role, Style, one_line},
};
use std::io::{self, ErrorKind, Write};

/// Prints a finished report and returns the exit code of the command.
///
/// A reader that has closed the pipe, such as `head`, has seen enough: the
/// command ends quietly with the code of its outcome. Any other failure is
/// named on `errors` and turns success into exit code 1.
pub fn deliver_report(
    outcome: Outcome,
    report: &[u8],
    output: &mut impl Write,
    errors: &mut impl Write,
) -> u8 {
    match write(output, report) {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => {
            let error = error.to_string();
            let line = format!("Cannot write the output: {}\n", one_line(&error));
            // Nobody is left to tell if this fails as well.
            let _ = write(errors, line.as_bytes());
            outcome.exit_code().max(1)
        }
        _ => outcome.exit_code(),
    }
}

/// Reports a failure as one line on `errors` and, for `--json`, also as a
/// document on `output`. Returns the exit code of the command.
pub fn deliver_failure(
    failure: &Failure,
    machine: bool,
    error_style: Style,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> u8 {
    let document = if machine {
        json::document(failure)
    } else {
        String::new()
    };
    let _ = write(
        errors,
        (failure_line(failure, error_style) + "\n").as_bytes(),
    );
    deliver_report(failure.outcome, document.as_bytes(), output, errors)
}

pub(crate) fn failure_line(failure: &Failure, style: Style) -> String {
    let label = one_line(&failure.label);
    match &failure.reason {
        Some(reason) => format!(
            "{} {}",
            style.paint(Role::Error, &format!("{label}:")),
            one_line(reason)
        ),
        None => style.paint(Role::Error, &label),
    }
}

fn write(output: &mut impl Write, text: &[u8]) -> io::Result<()> {
    output.write_all(text)?;
    output.flush()
}

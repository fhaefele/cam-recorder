//! The electrical settings of the front connector, as the vendor's `gpioTool` shows
//! them. The applet has no parameter for them.

use std::{
    env,
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::sdk_version::sdk_version;
use cam_recorder_camera_process::tool;
use cam_recorder_camera_protocol::CameraError;
use rustix::{
    fs::{Access, MemfdFlags, access, memfd_create},
    process::{Pid, Signal, kill_process_group},
};

const TOOL: &str = "bin/impl/gpioTool";
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// The tool prints a few hundred bytes.
const LONGEST_OUTPUT: u64 = 64 * 1024;

/// The last words of the tool in an error.
const LAST_LINES: usize = 5;
const LAST_BYTES: u64 = 500;

/// Retry an ordinary failure once. An invalid reply stops the read immediately.
///
/// After crashes only the time ends the attempts. With SDK 5.11.5 and the board open, the
/// tool crashed in 40 to 60 % of its runs, and 4 of 100 openings were refused after six crashes
/// in a row. Otherwise it crashed in 5 to 33 % of them, 40 of 240 in all, so it runs only while
/// the board is not open here. A crash takes 1.1 to 1.2 s and a good run 0.4 s.
const MOST_OTHER_FAILURES: usize = 2;

const LIMITS: Limits = Limits {
    run: Duration::from_secs(5),
    all: Duration::from_secs(12),
    pause_after_crash: Duration::from_millis(100),
    pause: Duration::from_secs(1),
};
/// How long [`read`] may take before the board is opened for a recording.
pub const LONGEST_READ: Duration = LIMITS.all;

/// How the inputs and outputs of the front connector work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpioBank {
    /// `se` for single-ended or `ds` for differential.
    pub inputs: &'static str,
    /// `pu` for pull-ups or `pd` for pull-downs.
    pub bias: &'static str,
    /// `ni` for not inverted or `in` for inverted.
    pub outputs: &'static str,
}

impl GpioBank {
    /// With other settings an output that was set to ground is not low, or the inputs
    /// mean something else.
    pub const REQUIRED: Self = Self {
        inputs: "se",
        bias: "pu",
        outputs: "ni",
    };
}

impl fmt::Display for GpioBank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{},{}", self.inputs, self.bias, self.outputs)
    }
}

/// Reads the settings within the time `longest` and changes nothing.
pub fn read(board_index: u64, longest: Duration) -> Result<GpioBank, CameraError> {
    let configured = env::var_os("BASLER_FG_SDK_DIR");
    let path = env::var_os("PATH").unwrap_or_default();
    let path = find(configured.as_deref(), Path::new("/opt/Basler"), &path)?;
    let command = || {
        let mut command = tool(&path);
        command.args(["-b", &board_index.to_string(), "-g"]);
        if let Some(libraries) = library_path(&path) {
            command.env("LD_LIBRARY_PATH", libraries);
        }
        command
    };
    let limits = Limits {
        all: longest,
        ..LIMITS
    };
    read_for_board(board_index, command, limits).map_err(|error| {
        let path = path.display();
        CameraError::failed(format_args!(
            "cannot read the front GPIO settings with {path}: {error}"
        ))
    })
}

fn find(configured: Option<&OsStr>, vendor: &Path, path: &OsStr) -> Result<PathBuf, CameraError> {
    let executable = |tool: &Path| tool.is_file() && access(tool, Access::EXEC_OK).is_ok();
    let path = candidates(configured, vendor, path)
        .into_iter()
        .find(|tool| tool.is_absolute() && executable(tool))
        .ok_or_else(|| {
            CameraError::failed(
                "cannot read the front GPIO settings: set BASLER_FG_SDK_DIR to the absolute path of a Framegrabber SDK 5.11.10 or later with executable gpioTool",
            )
        })?;
    // Only the immediate child gets the parent-death signal. Follow a link in
    // PATH to the SDK's bin directory and bypass the script there.
    let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
    check_tool_version(&path)?;
    check_tool_version(&resolved)?;
    if is_elf(&resolved) {
        return Ok(if path.ends_with(TOOL) { path } else { resolved });
    }
    if let Some(bin) = resolved.parent().filter(|dir| dir.ends_with("bin")) {
        let implementation = bin.join("impl/gpioTool");
        if executable(&implementation) && is_elf(&implementation) {
            if let Ok(target) = implementation.canonicalize() {
                check_tool_version(&target)?;
            }
            return Ok(implementation);
        }
    }
    Err(CameraError::failed(format_args!(
        "cannot read the front GPIO settings: cannot find the gpioTool executable for {}. \
         Set BASLER_FG_SDK_DIR to the SDK directory containing {TOOL}",
        path.display()
    )))
}

// An explicit root or a PATH wrapper can lead to an older tool even when
// the camera program itself was built with a supported SDK.
fn check_tool_version(path: &Path) -> Result<(), CameraError> {
    let root = if path.ends_with(TOOL) {
        path.ancestors().nth(3)
    } else if path.ends_with("bin/gpioTool") {
        path.ancestors().nth(2)
    } else {
        None
    };
    if let Some(root) = root {
        if root.ends_with("pylonCXP") {
            return Err(CameraError::failed(
                "use gpioTool from the standalone Framegrabber SDK 5.11.10 or later",
            ));
        }
        if let Some(version) = sdk_version(root)
            && !basler_framegrabber::supports_sdk(&version)
        {
            return Err(CameraError::failed(format_args!(
                "gpioTool belongs to unsupported Framegrabber SDK {version}. Set BASLER_FG_SDK_DIR to SDK 5.11.10 or later"
            )));
        }
    }
    Ok(())
}

fn is_elf(path: &Path) -> bool {
    let mut header = [0; 4];
    path.is_file()
        && File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
        && &header == b"\x7fELF"
}

/// Use an explicit SDK exclusively. Otherwise prefer the newest installed SDK.
///
/// `PATH` is the last one. An SDK has a script there that starts the tool and hides its
/// crashes, so they would not be repeated often enough.
fn candidates(configured: Option<&OsStr>, vendor: &Path, path: &OsStr) -> Vec<PathBuf> {
    if let Some(sdk) = configured {
        return vec![Path::new(sdk).join(TOOL)];
    }
    let in_path = env::split_paths(path).map(|directory| directory.join("gpioTool"));
    installed(vendor).into_iter().chain(in_path).collect()
}

/// The tools of supported installed SDKs, the newest version first.
fn installed(vendor: &Path) -> Vec<PathBuf> {
    let entries = vendor.read_dir().into_iter().flatten().flatten();
    let mut found: Vec<(Vec<u64>, PathBuf)> = entries
        .filter_map(|entry| {
            let version = sdk_version(&entry.path())?;
            if !basler_framegrabber::supports_sdk(&version) {
                return None;
            }
            let release = version.split('-').next()?;
            let numbers = release
                .split('.')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            Some((numbers, entry.path().join(TOOL)))
        })
        .collect();
    found.sort();
    found.into_iter().rev().map(|(_, path)| path).collect()
}

/// The tool does not find its libraries by itself.
fn library_path(tool: &Path) -> Option<OsString> {
    let sdk = tool.ancestors().nth(3)?;
    if sdk.join(TOOL) != tool {
        return None;
    }
    let existing = env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
    let existing = env::split_paths(&existing).filter(|path| !path.as_os_str().is_empty());
    let paths = [sdk.join("lib64"), sdk.join("bin/impl")];
    env::join_paths(paths.into_iter().chain(existing)).ok()
}

#[derive(Clone, Copy)]
struct Limits {
    run: Duration,
    /// For all attempts and the pauses between them.
    all: Duration,
    pause_after_crash: Duration,
    /// After any other failure.
    pause: Duration,
}

/// Why an attempt gave no settings.
enum Failure {
    /// A signal ended the tool before it had shown all settings.
    Crash(ExitStatus),
    /// A retry must never override conflicting evidence.
    Invalid(&'static str),
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crash(status) => {
                write!(f, "it crashed and showed no settings of bank 0, {status}")
            }
            Self::Invalid(reason) => f.write_str(reason),
            Self::Other(text) => f.write_str(text),
        }
    }
}

/// Settings that the tool has shown are final, whatever they are.
fn read_for_board(
    board_index: u64,
    command: impl Fn() -> Command,
    limits: Limits,
) -> Result<GpioBank, String> {
    let give_up = Instant::now() + limits.all;
    let mut failures = Vec::new();
    let mut others = 0;
    loop {
        let left = give_up.saturating_duration_since(Instant::now());
        let (failure, last_words) = match attempt(board_index, &mut command(), limits.run.min(left))
        {
            Ok(bank) => return Ok(bank),
            Err(failed) => failed,
        };
        let pause = match failure {
            Failure::Invalid(_) => {
                failures.push(failure.to_string());
                return Err(summary(&failures));
            }
            Failure::Crash(_) => {
                let number = failures.len() + 1;
                let _ = writeln!(
                    io::stderr(),
                    "gpioTool, attempt {number}: {failure}{}",
                    quoted(&last_words)
                );
                limits.pause_after_crash
            }
            Failure::Other(_) => {
                others += 1;
                limits.pause
            }
        };
        failures.push(failure.to_string());
        if others == MOST_OTHER_FAILURES || Instant::now() + pause >= give_up {
            return Err(format!("{}{}", summary(&failures), quoted(&last_words)));
        }
        thread::sleep(pause);
    }
}

/// An error has the last words of the tool with it.
fn attempt(
    board_index: u64,
    command: &mut Command,
    limit: Duration,
) -> Result<GpioBank, (Failure, String)> {
    let run = run(command, limit).map_err(|error| {
        let failure = Failure::Other(format!("cannot run it: {error}"));
        (failure, String::new())
    })?;
    let bank = parse_bank(board_index, &run.output)
        .map_err(|reason| (Failure::Invalid(reason), String::new()))?;
    let failure = match (run.end, bank) {
        // It also crashes when it ends, after its work is done. So the output counts.
        (Some(status), Some(bank)) => {
            if !status.success() {
                let _ = writeln!(io::stderr(), "gpioTool printed {bank}, then {status}");
            }
            return Ok(bank);
        }
        (Some(status), None) if status.signal().is_some() => Failure::Crash(status),
        (Some(status), None) => {
            Failure::Other(format!("it showed no settings of bank 0, {status}"))
        }
        (None, Some(bank)) if bank != GpioBank::REQUIRED => {
            Failure::Invalid("gpioTool timed out after reporting incompatible settings")
        }
        // What it had still to say is unknown.
        (None, _) => {
            let limit = Duration::from_millis(limit.as_millis() as u64);
            Failure::Other(format!("it did not end within {limit:?}"))
        }
    };
    Err((failure, run.last_words))
}

/// Equal failures one after the other are named once with their number.
fn summary(failures: &[String]) -> String {
    let groups = failures.chunk_by(|a, b| a == b);
    let groups = groups.map(|equal| match equal.len() {
        1 => equal[0].clone(),
        2 => format!("{}, twice", equal[0]),
        times => format!("{}, {times} times", equal[0]),
    });
    groups.collect::<Vec<_>>().join(", then ")
}

fn quoted(last_words: &str) -> String {
    if last_words.is_empty() {
        String::new()
    } else {
        format!(", its last words were \"{last_words}\"")
    }
}

struct Run {
    /// `None` if the program had to be killed.
    end: Option<ExitStatus>,
    output: String,
    /// The end of what it wrote about errors, in one line.
    last_words: String,
}

fn run(command: &mut Command, limit: Duration) -> io::Result<Run> {
    // A pipe would have to be read while the program runs.
    let mut output = File::from(memfd_create("gpioTool", MemfdFlags::CLOEXEC)?);
    let mut errors = File::from(memfd_create("gpioTool errors", MemfdFlags::CLOEXEC)?);
    let deadline = Instant::now() + limit;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(errors.try_clone()?)
        .spawn()?;
    let end = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            None => {
                // End any helpers too, without killing the camera process.
                // The group id is ours until we reap its leader.
                kill_process_group(Pid::from_child(&child), Signal::KILL)?;
                child.wait()?;
                break None;
            }
        }
    };
    output.rewind()?;
    let written = errors.metadata()?.len();
    errors.seek(SeekFrom::Start(written.saturating_sub(LAST_BYTES)))?;
    Ok(Run {
        end,
        // Include one extra byte so a truncated prefix cannot pass as a complete reply.
        output: read_text(output, LONGEST_OUTPUT + 1)?,
        last_words: last_lines(&read_text(errors, LAST_BYTES)?),
    })
}

fn read_text(file: File, most: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last lines with content as one line without control characters.
fn last_lines(text: &str) -> String {
    let lines = text.lines().map(|line| line.replace(char::is_control, " "));
    let lines: Vec<_> = lines
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(LAST_LINES)..].join("; ")
}

/// The settings of bank 0, which is the front connector, in the short or the long
/// form of the tool. A missing reply allows a retry. Conflicting or unsafe
/// evidence must never be replaced by another attempt.
///
/// Only what follows the name of this bank counts, because the tool also prints examples and
/// the settings of other banks.
fn parse_bank(board_index: u64, output: &str) -> Result<Option<GpioBank>, &'static str> {
    // All settings must come from the requested board. The short form
    // names just the bank, while long output can have a separate heading.
    if output.len() as u64 > LONGEST_OUTPUT {
        return Err("the GPIO bank reply is too long");
    }
    let mut is_front = false;
    let (mut inputs, mut bias, mut outputs) = (Once::Unseen, Once::Unseen, Once::Unseen);
    for line in output.lines() {
        let line = line.trim().to_ascii_lowercase();
        if let Some(board) = line.strip_prefix("board") {
            let number = board.trim_start().split([',', ':', ' ']).next();
            if !board.starts_with(' ') || number.and_then(|n| n.parse().ok()) != Some(board_index) {
                return Err("the GPIO reply does not identify the requested board");
            }
        }
        if let Some((bank, rest)) = named_bank(&line) {
            is_front = bank.bytes().all(|b| b == b'0');
            let short: Vec<_> = rest.split(',').map(str::trim).collect();
            if let (true, [a @ ("se" | "ds"), b @ ("pu" | "pd"), c @ ("ni" | "in")]) =
                (is_front, &short[..])
            {
                inputs.see(if *a == "se" { "se" } else { "ds" });
                bias.see(if *b == "pu" { "pu" } else { "pd" });
                outputs.see(if *c == "ni" { "ni" } else { "in" });
            } else if is_front && !rest.trim().is_empty() {
                return Err("unrecognized front bank settings");
            }
            continue;
        }
        // Something else begins here.
        if line.starts_with("bank") || (line.starts_with("board") && line.contains("bank")) {
            return Err("unrecognized GPIO bank heading");
        }
        if line.starts_with("board") {
            is_front = false;
        }
        if !is_front {
            continue;
        }
        // A long reply can append a stored default after the live value.
        // Never discard another live setting or a bank label as a comment.
        let (property, default) = match line.split_once(';') {
            Some((property, tail)) => (property, Some(tail.trim())),
            None => (line.as_str(), None),
        };
        let words: Vec<_> = property.split_ascii_whitespace().collect();
        if let Some(default) = default {
            let known = match words.as_slice() {
                ["inputs", "are", _] => {
                    matches!(default, "set to single-ended" | "set to differential")
                }
                ["inputs", "have", _] => matches!(default, "set to pull-ups" | "set to pull-downs"),
                ["outputs", "are", _] => {
                    matches!(default, "set to not-inverted" | "set to inverted")
                }
                _ => false,
            };
            if !known {
                return Err("unrecognized front bank annotation");
            }
        }
        match words[..] {
            ["inputs", "are", "single-ended"] => inputs.see("se"),
            ["inputs", "are", "differential"] => inputs.see("ds"),
            ["inputs", "have", "pull-ups"] => bias.see("pu"),
            ["inputs", "have", "pull-downs"] => bias.see("pd"),
            ["outputs", "are", "not-inverted"] => outputs.see("ni"),
            ["outputs", "are", "inverted"] => outputs.see("in"),
            [] => {}
            _ => return Err("unrecognized front bank property"),
        }
    }
    if [&inputs, &bias, &outputs]
        .iter()
        .any(|v| matches!(v, Once::Contradicted))
    {
        return Err("the GPIO reply gives conflicting settings");
    }
    match (inputs.value(), bias.value(), outputs.value()) {
        (Some(inputs), Some(bias), Some(outputs)) => Ok(Some(GpioBank {
            inputs,
            bias,
            outputs,
        })),
        (Some("ds"), _, _) | (_, Some("pd"), _) | (_, _, Some("in")) => {
            Err("the incomplete GPIO reply already shows incompatible settings")
        }
        _ => Ok(None),
    }
}

/// The number of the bank whose settings begin in this line, and what follows the colon. The
/// line begins with `Bank 0`, `Board 0, bank 0` or `0:`.
fn named_bank(line: &str) -> Option<(&str, &str)> {
    let (name, rest) = line.split_once(':').unwrap_or((line, ""));
    let name = name.trim_end();
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if is_number(name) {
        return Some((name, rest));
    }
    let name = match name.strip_prefix("board ") {
        Some(board) => {
            board
                .split_once(',')
                .filter(|(number, _)| is_number(number))?
                .1
        }
        None => name,
    };
    // Its label can follow, such as "Front GPIO".
    let bank = name.trim_start().strip_prefix("bank ")?.trim_start();
    let number = match bank.split_once(char::is_whitespace) {
        Some((number, label)) => {
            let label = label.trim().strip_prefix('"')?.strip_suffix('"')?;
            if label.contains('"') {
                return None;
            }
            number
        }
        None => bank,
    };
    is_number(number).then_some((number, rest))
}

/// A value that may be shown again but not changed.
enum Once {
    Unseen,
    Seen(&'static str),
    Contradicted,
}

impl Once {
    fn see(&mut self, value: &'static str) {
        *self = match self {
            Self::Unseen => Self::Seen(value),
            Self::Seen(seen) if *seen == value => Self::Seen(value),
            Self::Seen(_) | Self::Contradicted => Self::Contradicted,
        };
    }

    fn value(self) -> Option<&'static str> {
        match self {
            Self::Seen(value) => Some(value),
            Self::Unseen | Self::Contradicted => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use cam_recorder_camera_process::{CameraDriver, ENDING_LIMIT};

    use super::*;
    use crate::{driver::Driver, grabber::InstalledBoard};

    const QUICK: Limits = Limits {
        run: Duration::from_secs(20),
        all: Duration::from_secs(60),
        pause_after_crash: Duration::ZERO,
        pause: Duration::ZERO,
    };

    fn read_with(command: impl Fn() -> Command, limits: Limits) -> Result<GpioBank, String> {
        read_for_board(0, command, limits)
    }

    fn parse(output: &str) -> Option<GpioBank> {
        parse_bank(0, output).ok().flatten()
    }

    fn bank(inputs: &'static str, bias: &'static str, outputs: &'static str) -> Option<GpioBank> {
        Some(GpioBank {
            inputs,
            bias,
            outputs,
        })
    }

    /// A tool that runs this text, with the path of its own file as `$1`.
    fn script(text: &str, notes: &Path) -> impl Fn() -> Command {
        let (text, notes) = (text.to_owned(), notes.to_owned());
        move || {
            let mut command = tool("/bin/sh");
            command.args(["-c", &text, "sh"]).arg(&notes);
            command
        }
    }

    #[test]
    fn both_forms_of_the_settings_are_understood() {
        assert_eq!(parse("0: se,pu,ni\n"), Some(GpioBank::REQUIRED));
        assert_eq!(
            parse_bank(3, "Board 3, bank 0: DS, pd, in").unwrap(),
            bank("ds", "pd", "in")
        );
        let current = "Board 0 is a frame grabber\nBank 0 \"Front GPIO\":\n\
                       \tOutputs are not-inverted; set to not-inverted\n\
                       \tInputs have pull-ups; set to pull-ups\n\
                       \tInputs are single-ended; set to single-ended\n";
        assert_eq!(parse(current), Some(GpioBank::REQUIRED));
        // The tool of SDK 5.11.5 shows them like this. What they were set to does not count.
        let long = "Board 0 is a imaWorx CXP-12 Quad\nBank 0 \"Front GPIO\":\n\
                    \tOutputs are not-inverted; set to inverted\n\
                    \tInputs have pull-ups; set to pull-ups\n\
                    \tInputs are single-ended; set to differential\n";
        assert_eq!(parse(long), Some(GpioBank::REQUIRED));
        let long = "Bank 0:\nInputs are differential\nInputs have pull-downs\nOutputs are inverted";
        assert_eq!(parse(long), bank("ds", "pd", "in"));
    }

    #[test]
    fn explicit_board_numbers_must_match_the_request() {
        for text in [
            "Board 3, bank 0: se,pu,ni",
            "Board 3 is a frame grabber\nBank 0: se,pu,ni",
            "Board 0, bank 0: se,pu,ni\nBoard 3: something else",
            "Board\t3\nBank 0: se,pu,ni",
            "Board3\nBank 0: se,pu,ni",
            "Board 0x3\n0: se,pu,ni",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        let other = script("echo 'Board 2, bank 0: se,pu,ni'", Path::new(""));
        assert_eq!(read_for_board(2, other, QUICK), Ok(GpioBank::REQUIRED));
    }

    #[test]
    fn oversized_output_cannot_hide_a_contradictory_reading() {
        let noisy = script(
            "echo '0: se,pu,ni'; yes extra | head -c 70000; echo; echo '0: se,pu,in'",
            Path::new(""),
        );
        assert!(read_with(noisy, QUICK).is_err());
    }

    #[test]
    fn retries_cannot_erase_an_unsafe_or_untrustworthy_reading() {
        for first in [
            "echo '0: se,pu,ni'; echo '0 : se,pu,in'",
            "echo '0: se,pu,ni'; echo 'Bank 00: se,pu,in'",
            "echo '0: se,pu,ni'; echo 'Outputs are inverted (bank 0)'",
            "echo '0: se,pu,ni'; echo 'Bank 0 Outputs are inverted'",
            "echo '0: se,pu,ni'; echo 'Outputs are not-inverted; Outputs are inverted'",
            "echo '0: se,pu,ni'; echo 'Outputs are not-inverted; set to inverted; Outputs are inverted'",
            "echo '0: se,pu,ni'; echo 'Board 0 , bank 0: se,pu,in'",
            "echo '0: se,pu,ni'; echo 'Bank 0:'; echo 'Outputs are unknown'",
            "echo '0: ds,pu'",
            "echo 'Board 4, bank 0: se,pu,ni'",
            "echo 'Board 0, bank 0: se,pu,in'; echo 'Board 4'",
            "echo '0: se,pu,in'; yes extra | head -c 70000",
            "echo '0: se,pu,in'; echo '0: se,pu,ni'",
            "echo 'Bank 0:'; echo 'Outputs are inverted'; kill -KILL $$",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let runs = directory.path().join("runs");
            let reply = format!(
                r#"if test -f "$1"; then echo '0: se,pu,ni'; else touch "$1"; {first}; fi"#
            );
            assert!(read_with(script(&reply, &runs), QUICK).is_err(), "{first}");
        }
    }

    #[test]
    fn a_timeout_cannot_erase_an_incompatible_reading() {
        let directory = tempfile::tempdir().unwrap();
        let runs = directory.path().join("runs");
        let reply = script(
            r#"if test -f "$1"; then echo '0: se,pu,ni'; else touch "$1"; echo '0: se,pu,in'; exec sleep 60; fi"#,
            &runs,
        );
        let limits = Limits {
            run: Duration::from_secs(1),
            ..QUICK
        };
        let error = read_with(reply, limits).unwrap_err();
        assert!(error.contains("incompatible"), "{error}");
    }

    #[test]
    fn only_bank_0_counts() {
        let banks = "Bank 1: ds,pd,in\nBank 0: se,pu,ni\nBank 2:\nInputs are differential\n";
        assert_eq!(parse(banks), Some(GpioBank::REQUIRED));
        let long = "\nInputs are single-ended\nInputs have pull-ups\nOutputs are not-inverted";
        for other in [
            "1: ",
            "Bank1: ",
            "Bank 1: ",
            "Bank 10: ",
            "Bank: ",
            "Banks 0: ",
        ] {
            assert_eq!(parse(&format!("{other}se,pu,ni")), None, "{other}");
            assert_eq!(parse(&format!("{other}{long}")), None, "{other}");
            // Neither does another bank go on with what came before it.
            let after = format!("Bank 0:\nInputs are single-ended\n{other}{long}");
            assert_eq!(parse(&after), None, "{other}");
        }
    }

    /// Only a reading shows how the outputs work, and it names the bank.
    #[test]
    fn a_text_that_names_no_bank_is_no_reading() {
        for text in [
            "Usage example: se,pu,ni",
            "Example: gpioTool -b 0 -s 0:se,pu,ni",
            "Set GPIO bank 0 of board 0 to : se,pu,ni",
            "se,pu,ni",
            "Board 0: se,pu,ni",
            "Board 0\nInputs are single-ended\nInputs have pull-ups\nOutputs are not-inverted",
            "Bank 0: Example se,pu,ni",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
        let usage = script("echo 'Usage example: se,pu,ni'; exit 2", Path::new(""));
        assert!(read_with(usage, QUICK).is_err());
    }

    #[test]
    fn incomplete_or_contradicting_settings_are_none() {
        for output in [
            "",
            "No banks found",
            "0: se,pu",
            "0: se,pu,n",
            "Inputs are single-ended\nInputs have pull-ups\nOutputs are not-inv",
            "0: se,pu,ni\n0: se,pu,in",
            "0: se,pu,ni\nInputs have pull-downs",
        ] {
            assert_eq!(parse(output), None, "{output}");
        }
    }

    #[test]
    fn a_tool_that_crashes_after_its_work_is_believed() {
        let crash = script("echo '0: se,pu,ni'; kill -ABRT $$", Path::new(""));
        assert_eq!(read_with(crash, QUICK), Ok(GpioBank::REQUIRED));
    }

    const CRASH: &str = "echo 'pure virtual method called' >&2; kill -KILL $$; sleep 60";

    const ALWAYS: usize = 9999;

    /// Enough for many crashes, also on a busy computer.
    const SOON: Limits = Limits {
        all: Duration::from_secs(2),
        pause_after_crash: Duration::from_millis(20),
        ..QUICK
    };

    /// Runs a tool that crashes at its first `crashes` attempts and then runs `after`.
    /// Returns the result and how often it ran.
    fn crashing(crashes: usize, after: &str, limits: Limits) -> (Result<GpioBank, String>, usize) {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().join("runs");
        let text = format!(
            "echo run >>\"$1\"; [ $(wc -l <\"$1\") -gt {crashes} ] || {{ {CRASH}; }}; {after}"
        );
        let result = read_with(script(&text, &notes), limits);
        let runs = fs::read_to_string(&notes).unwrap().lines().count();
        (result, runs)
    }

    #[test]
    fn a_tool_that_crashes_before_its_work_is_tried_again() {
        for crashes in [1, 2, 9] {
            let result = crashing(crashes, "echo '0: se,pu,ni'", QUICK);
            assert_eq!(result, (Ok(GpioBank::REQUIRED), crashes + 1));
        }
    }

    #[test]
    fn a_tool_that_always_crashes_is_tried_until_the_time_is_over() {
        let (result, runs) = crashing(ALWAYS, "", SOON);
        let error = result.unwrap_err();
        assert!(runs > 6, "{runs}");
        assert!(
            error.starts_with("it crashed and showed no settings of bank 0, signal: 9"),
            "{error}"
        );
        // The time can also end during the last attempt.
        assert!(error.contains(" times"), "{error}");
    }

    #[test]
    fn all_attempts_together_have_one_limit() {
        let limits = Limits {
            all: Duration::from_millis(1500),
            pause_after_crash: Duration::from_millis(600),
            ..QUICK
        };
        let begin = Instant::now();
        let (result, runs) = crashing(ALWAYS, "", limits);
        assert!(result.is_err() && runs < 4, "{runs}");
        assert!(begin.elapsed() < Duration::from_secs(10));
        // The last attempt gets what is left.
        let begin = Instant::now();
        let (result, _) = crashing(1, "exec sleep 1000", limits);
        assert!(result.unwrap_err().contains("then it did not end within"));
        assert!(begin.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_wrong_setting_is_never_tried_again() {
        for crashes in [0, 2] {
            let shown = crashing(crashes, "echo '0: ds,pu,ni'", QUICK);
            assert_eq!(shown, (Ok(bank("ds", "pu", "ni").unwrap()), crashes + 1));
            let after = format!("echo '0: se,pu,in'; {CRASH}");
            let shown = crashing(crashes, &after, QUICK);
            assert_eq!(shown, (Ok(bank("se", "pu", "in").unwrap()), crashes + 1));
        }
    }

    #[test]
    fn other_failures_are_repeated_once_also_between_crashes() {
        let (result, runs) = crashing(2, "echo 'no board' >&2; exit 3", QUICK);
        let error = result.unwrap_err();
        assert_eq!(runs, 4);
        assert!(
            error.contains(", twice, then it showed no settings"),
            "{error}"
        );
        let end = "exit status: 3, twice, its last words were \"no board\"";
        assert!(error.ends_with(end), "{error}");
    }

    #[test]
    fn a_crash_in_the_middle_of_the_output_is_a_crash() {
        let (result, runs) = crashing(0, &format!("echo 'Bank 0'; {CRASH}"), SOON);
        assert!(result.is_err());
        // Another failure would be repeated only once.
        assert!(runs > 2, "{runs}");
    }

    #[test]
    fn the_last_words_are_one_short_line() {
        let many: String = (1..=9).map(|line| format!("line {line}\n\n")).collect();
        let lines = "line 5; line 6; line 7; line 8; line 9";
        assert_eq!(last_lines(&many), lines);
        assert_eq!(last_lines("\u{1b}[31mbad\r\n\tend"), "[31mbad; end");
        let flood = script("yes long | head -c 100000 >&2; exit 3", Path::new(""));
        let error = read_with(flood, QUICK).unwrap_err();
        assert!(error.len() < 200, "{error}");
    }

    /// Neither the recorder nor the camera process after the recorder's end may give up a
    /// board while the tool still has attempts. Without the tool a board with two cameras
    /// opens in about 2 s.
    #[test]
    fn the_attempts_fit_the_time_for_opening_the_board() {
        // A good run after eight crashes.
        let crashes = 8 * (Duration::from_millis(1200) + LIMITS.pause_after_crash);
        let crashes = crashes + Duration::from_millis(400);
        let hanging = MOST_OTHER_FAILURES as u32 * LIMITS.run + LIMITS.pause;
        for attempts in [crashes, hanging] {
            assert!(attempts < LIMITS.all, "{attempts:?}");
        }
        let longest = <Driver<InstalledBoard> as CameraDriver>::LONGEST_OPENING;
        assert!(LIMITS.all + 2 * Duration::from_secs(2) < longest);
        let recorder = cam_recorder_camera_supervisor::Limits::default().open;
        assert!(longest + ENDING_LIMIT < recorder);
    }

    #[test]
    fn an_unusable_run_is_repeated_once() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().join("runs");
        let second = script(
            "echo run >>\"$1\"; [ $(wc -l <\"$1\") = 2 ] && echo '0: ds,pu,ni'; exit 3",
            &notes,
        );
        assert_eq!(
            read_with(second, QUICK),
            Ok(bank("ds", "pu", "ni").unwrap())
        );

        fs::remove_file(&notes).unwrap();
        let never = script("echo run >>\"$1\"; exit 3", &notes);
        let error = read_with(never, QUICK).unwrap_err();
        assert!(error.contains("exit status: 3, twice"), "{error}");
        assert_eq!(fs::read_to_string(&notes).unwrap(), "run\nrun\n");
    }

    #[test]
    fn a_tool_that_hangs_is_killed() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().join("processes");
        let hanging = script(
            "echo '0: se,pu,ni'; echo $$ >>\"$1\"; exec sleep 1000",
            &notes,
        );
        let limits = Limits {
            run: Duration::from_millis(300),
            ..QUICK
        };
        let error = read_with(hanging, limits).unwrap_err();
        assert!(error.contains("did not end within 300ms, twice"), "{error}");
        for process in fs::read_to_string(&notes).unwrap_or_default().lines() {
            assert!(!fs::exists(format!("/proc/{process}")).unwrap());
        }
    }

    #[test]
    fn the_tool_behind_a_wrapper_ends_at_the_same_limit() {
        let wrapper = script("sleep 6 & echo $!; wait", Path::new(""));
        let result = run(&mut wrapper(), Duration::from_secs(1)).unwrap();
        assert!(result.end.is_none());
        assert_ended(result.output.trim().parse().unwrap());
    }

    fn assert_ended(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if stat.rsplit(") ").next().unwrap().starts_with(['Z', 'X']) {
                break;
            }
            assert!(Instant::now() < deadline, "process {pid} survived");
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn the_tool_ends_when_the_camera_group_is_killed() {
        const SDK: &str = "FAKE_GPIO_SDK";
        if let Some(sdk) = env::var_os(SDK) {
            let sdk = Path::new(&sdk);
            let path = find(None, sdk, sdk.join("path").as_os_str()).unwrap();
            let mut command = tool(path);
            command
                .args(["-c", r#"echo $$ > "$1"; exec /bin/sleep 8"#, "sh"])
                .arg(sdk.join("pid"));
            run(&mut command, QUICK.run).unwrap();
            panic!("the camera process should have been killed");
        }

        let directory = tempfile::tempdir().unwrap();
        let sdk = directory.path();
        fs::create_dir_all(sdk.join("bin/impl")).unwrap();
        fs::create_dir(sdk.join("path")).unwrap();
        symlink("/bin/sh", sdk.join(TOOL)).unwrap();
        let wrapper = sdk.join("bin/gpioTool");
        fs::write(
            &wrapper,
            "#!/bin/sh\n\"$FAKE_GPIO_SDK/bin/impl/gpioTool\" \"$@\"\nexit $?\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(wrapper, sdk.join("path/gpioTool")).unwrap();

        let mut camera = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "gpio_bank::tests::the_tool_ends_when_the_camera_group_is_killed",
            ])
            .env(SDK, sdk)
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + QUICK.run;
        let pid = loop {
            if let Ok(text) = fs::read_to_string(sdk.join("pid"))
                && let Ok(pid) = text.trim().parse()
            {
                break Some(pid);
            }
            if camera.try_wait().unwrap().is_some() {
                panic!("the camera process ended before the tool started");
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(POLL_INTERVAL);
        };
        kill_process_group(Pid::from_child(&camera), Signal::KILL).unwrap();
        assert_eq!(camera.wait().unwrap().signal(), Some(Signal::KILL.as_raw()));
        assert_ended(pid.expect("the tool did not start"));
    }

    #[test]
    fn an_unresolved_gpio_wrapper_is_not_run() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        fs::write(path.join("gpioTool"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path.join("gpioTool"), fs::Permissions::from_mode(0o755)).unwrap();
        let error = find(None, path, path.as_os_str()).unwrap_err().to_string();
        assert!(
            error.contains("gpioTool") && error.contains("BASLER_FG_SDK_DIR"),
            "{error}"
        );
    }

    #[test]
    fn an_old_bank_reader_is_rejected_even_through_a_link() {
        let vendor = tempfile::tempdir().unwrap();
        let root = vendor.path();
        let old = root.join("FramegrabberSDK5.11.9");
        let new = root.join("FramegrabberSDK5.11.10");
        let broken = root.join("FramegrabberSDK5.12.0");
        fs::create_dir_all(broken.join("bin/impl")).unwrap();
        fs::write(broken.join(TOOL), b"\x7fELF").unwrap();
        fs::set_permissions(broken.join(TOOL), fs::Permissions::from_mode(0o644)).unwrap();
        for sdk in [&old, &new] {
            fs::create_dir_all(sdk.join("bin/impl")).unwrap();
            fs::write(sdk.join(TOOL), b"\x7fELF").unwrap();
            fs::set_permissions(sdk.join(TOOL), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bundled = root.join("pylonCXP");
        fs::create_dir_all(bundled.join("bin/impl")).unwrap();
        fs::write(bundled.join(TOOL), b"\x7fELF").unwrap();
        fs::set_permissions(bundled.join(TOOL), fs::Permissions::from_mode(0o755)).unwrap();
        let error = find(Some(bundled.as_os_str()), root, OsStr::new("")).unwrap_err();
        assert!(error.to_string().contains("standalone"));
        let alias = root.join("current");
        symlink(&old, &alias).unwrap();
        for sdk in [&old, &alias, &broken] {
            let error = find(Some(sdk.as_os_str()), root, OsStr::new("")).unwrap_err();
            assert!(error.to_string().contains("5.11.10"));
        }
        assert_eq!(find(None, root, OsStr::new("")).unwrap(), new.join(TOOL));
        symlink(old.join(TOOL), root.join("gpioTool")).unwrap();
        let empty = root.join("empty");
        let error = find(None, &empty, root.as_os_str()).unwrap_err();
        assert!(error.to_string().contains("5.11.9"));
    }

    #[test]
    fn the_newest_installed_tool_comes_first_with_its_libraries() {
        let vendor = tempfile::tempdir().unwrap();
        for version in [
            "5.9.3",
            "5.11.10.100",
            "5.11.10.20",
            "5.11.9",
            "5.11.10.bad",
            "4",
        ] {
            let sdk = format!("FramegrabberSDK{version}");
            fs::create_dir(vendor.path().join(sdk)).unwrap();
        }
        fs::create_dir(vendor.path().join("pylon")).unwrap();
        let tools = installed(vendor.path());
        let expected = ["5.11.10.100", "5.11.10.20"].map(|version| {
            vendor
                .path()
                .join(format!("FramegrabberSDK{version}/{TOOL}"))
        });
        assert_eq!(tools, expected);

        // The scripts of the SDKs can be in the path.
        let own = Path::new("/synthetic/sdk");
        let path = vendor.path().join("FramegrabberSDK5.11.10.100/bin");
        let all = candidates(Some(own.as_os_str()), vendor.path(), path.as_os_str());
        assert_eq!(all, [own.join(TOOL)]);
        let automatic = candidates(None, vendor.path(), path.as_os_str());
        assert_eq!(automatic[..2], tools);
        assert_eq!(automatic[2..], [path.join("gpioTool")]);

        let libraries = library_path(&tools[0]).unwrap();
        let sdk = vendor.path().join("FramegrabberSDK5.11.10.100");
        let libraries: Vec<_> = env::split_paths(&libraries).take(2).collect();
        assert_eq!(libraries, [sdk.join("lib64"), sdk.join("bin/impl")]);
        assert_eq!(library_path(Path::new("/usr/bin/gpioTool")), None);
        assert_eq!(library_path(Path::new("gpioTool")), None);
    }
}

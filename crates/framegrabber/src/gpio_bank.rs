//! The electrical settings of the front connector, as the vendor's `gpioTool` shows
//! them. The applet has no parameter for them.

use std::{
    env,
    ffi::OsString,
    fmt,
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use cam_recorder_camera_process::tool;
use cam_recorder_camera_protocol::CameraError;
use rustix::fs::{MemfdFlags, memfd_create};

const TOOL: &str = "bin/impl/gpioTool";
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// The tool prints a few hundred bytes.
const LONGEST_OUTPUT: u64 = 64 * 1024;

const LIMITS: Limits = Limits {
    run: Duration::from_secs(5),
    pause: Duration::from_secs(1),
};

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

/// Reads the settings and changes nothing.
pub fn read(board_index: u64) -> Result<GpioBank, CameraError> {
    let path = find().ok_or_else(|| {
        CameraError::failed("cannot read the front GPIO settings: no gpioTool installation found")
    })?;
    let command = || {
        let mut command = tool(&path);
        command.args(["-b", &board_index.to_string(), "-g"]);
        if let Some(libraries) = library_path(&path) {
            command.env("LD_LIBRARY_PATH", libraries);
        }
        command
    };
    read_with(command, LIMITS).map_err(|error| {
        let path = path.display();
        CameraError::failed(format_args!(
            "cannot read the front GPIO settings with {path}: {error}"
        ))
    })
}

fn find() -> Option<PathBuf> {
    let configured = env::var_os("BASLER_FG_SDK_DIR").map(|sdk| Path::new(&sdk).join(TOOL));
    let path = env::var_os("PATH").unwrap_or_default();
    let in_path = env::split_paths(&path).map(|directory| directory.join("gpioTool"));
    configured
        .into_iter()
        .chain(in_path)
        .chain(installed(Path::new("/opt/Basler")))
        .find(|candidate| candidate.is_file())
}

/// The tools of all installed SDKs, the newest version first.
fn installed(vendor: &Path) -> Vec<PathBuf> {
    let entries = vendor.read_dir().into_iter().flatten().flatten();
    let mut found: Vec<(Vec<u64>, PathBuf)> = entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = name.strip_prefix("FramegrabberSDK")?;
            let numbers = version.split('.').map(|part| part.parse().unwrap_or(0));
            Some((numbers.collect(), entry.path().join(TOOL)))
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
    /// Before the only other attempt.
    pause: Duration,
}

fn read_with(command: impl Fn() -> Command, limits: Limits) -> Result<GpioBank, String> {
    let attempt = || {
        let (end, output) =
            run(&mut command(), limits.run).map_err(|error| format!("cannot run it: {error}"))?;
        // It often crashes when it ends, after its work is done. So the output counts.
        let bank = parse(&output);
        match (end, bank) {
            (Some(status), Some(bank)) => {
                if !status.success() {
                    let _ = writeln!(io::stderr(), "gpioTool printed {bank}, then {status}");
                }
                Ok(bank)
            }
            (Some(status), None) => Err(format!("it showed no settings of bank 0, {status}")),
            // What it had still to say is unknown.
            (None, _) => Err(format!("it did not end within {:?}", limits.run)),
        }
    };
    attempt().or_else(|first| {
        thread::sleep(limits.pause);
        attempt().map_err(|second| {
            if first == second {
                format!("{first}, twice")
            } else {
                format!("{first}, then {second}")
            }
        })
    })
}

/// The status is `None` if the program had to be killed.
fn run(command: &mut Command, limit: Duration) -> io::Result<(Option<ExitStatus>, String)> {
    // A pipe would have to be read while the program runs.
    let mut output = File::from(memfd_create("gpioTool", MemfdFlags::CLOEXEC)?);
    let deadline = Instant::now() + limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            ended => {
                child.kill()?;
                child.wait()?;
                ended?;
                break None;
            }
        }
    };
    output.rewind()?;
    let mut bytes = Vec::new();
    output.take(LONGEST_OUTPUT).read_to_end(&mut bytes)?;
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

/// The settings of bank 0, which is the front connector, in the short or the long
/// form of the tool. `None` if one is missing or shown with two values.
fn parse(output: &str) -> Option<GpioBank> {
    let mut bank = "0".to_owned();
    let (mut inputs, mut bias, mut outputs) = (Once::Unseen, Once::Unseen, Once::Unseen);
    for line in output.lines() {
        let line = line.to_ascii_lowercase();
        let words: Vec<&str> = line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .filter(|word| !word.is_empty())
            .collect();
        let named = words.windows(2).find(|pair| pair[0] == "bank");
        let named = named.map(|pair| pair[1]).or(words.first().copied());
        if let Some(number) = named.filter(|word| word.bytes().all(|byte| byte.is_ascii_digit())) {
            bank = number.to_owned();
        }
        if bank != "0" {
            continue;
        }
        for three in words.windows(3) {
            match three {
                [a @ ("se" | "ds"), b @ ("pu" | "pd"), c @ ("ni" | "in")] => {
                    inputs.see(if *a == "se" { "se" } else { "ds" });
                    bias.see(if *b == "pu" { "pu" } else { "pd" });
                    outputs.see(if *c == "ni" { "ni" } else { "in" });
                }
                ["inputs", "are", "single-ended"] => inputs.see("se"),
                ["inputs", "are", "differential"] => inputs.see("ds"),
                ["inputs", "have", "pull-ups"] => bias.see("pu"),
                ["inputs", "have", "pull-downs"] => bias.see("pd"),
                ["outputs", "are", "not-inverted"] => outputs.see("ni"),
                ["outputs", "are", "inverted"] => outputs.see("in"),
                _ => {}
            }
        }
    }
    Some(GpioBank {
        inputs: inputs.value()?,
        bias: bias.value()?,
        outputs: outputs.value()?,
    })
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
    use std::fs;

    use super::*;

    const QUICK: Limits = Limits {
        run: Duration::from_secs(20),
        pause: Duration::ZERO,
    };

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
        assert_eq!(parse("Board 3, bank 0: DS, pd, in"), bank("ds", "pd", "in"));
        let long = "Board 0\nBank 0 (front):\n Inputs are differential; set to differential\n \
                    Inputs have pull-ups\n Outputs are not-inverted\n";
        assert_eq!(parse(long), bank("ds", "pu", "ni"));
        let long = "Inputs are single-ended\nInputs have pull-downs\nOutputs are inverted";
        assert_eq!(parse(long), bank("se", "pd", "in"));
    }

    #[test]
    fn only_bank_0_counts() {
        let banks = "Bank 1: ds,pd,in\nBank 0: se,pu,ni\nBank 2:\nInputs are differential\n";
        assert_eq!(parse(banks), Some(GpioBank::REQUIRED));
        assert_eq!(parse("1: se,pu,ni"), None);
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
            pause: Duration::ZERO,
        };
        let error = read_with(hanging, limits).unwrap_err();
        assert!(error.contains("did not end within 300ms, twice"), "{error}");
        for process in fs::read_to_string(&notes).unwrap_or_default().lines() {
            assert!(!fs::exists(format!("/proc/{process}")).unwrap());
        }
    }

    #[test]
    fn the_newest_installed_tool_comes_first_with_its_libraries() {
        let vendor = tempfile::tempdir().unwrap();
        for version in ["5.9.3", "5.11.5.100", "5.11.5.20", "4"] {
            let sdk = format!("FramegrabberSDK{version}");
            fs::create_dir(vendor.path().join(sdk)).unwrap();
        }
        fs::create_dir(vendor.path().join("pylon")).unwrap();
        let tools = installed(vendor.path());
        let expected = ["5.11.5.100", "5.11.5.20", "5.9.3", "4"].map(|version| {
            vendor
                .path()
                .join(format!("FramegrabberSDK{version}/{TOOL}"))
        });
        assert_eq!(tools, expected);

        let libraries = library_path(&tools[0]).unwrap();
        let sdk = vendor.path().join("FramegrabberSDK5.11.5.100");
        let libraries: Vec<_> = env::split_paths(&libraries).take(2).collect();
        assert_eq!(libraries, [sdk.join("lib64"), sdk.join("bin/impl")]);
        assert_eq!(library_path(Path::new("/usr/bin/gpioTool")), None);
        assert_eq!(library_path(Path::new("gpioTool")), None);
    }
}

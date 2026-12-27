//! What the installer uses of the computer besides its own directory.

use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

use crate::Error;

/// Tests replace it, so that they never reach the network or the home directory.
#[derive(Clone, Debug)]
pub(crate) struct Computer {
    pub home: PathBuf,
    /// Where zsh looks for `.zshrc`.
    pub zsh: PathBuf,
    /// Where fish looks for its directory.
    pub configuration: PathBuf,
    /// The directories in which programs are looked for.
    pub search: OsString,
    /// For downloads and builds. Not in memory, because a build needs much space.
    pub temporary: PathBuf,
    /// The SDK that the operator names.
    pub sdk: Option<PathBuf>,
    /// Where the SDK is installed by default.
    pub sdk_parent: PathBuf,
    /// The address of the interface of GitHub.
    pub api: String,
}

impl Computer {
    pub fn this() -> Result<Self, Error> {
        let home = absolute("HOME").ok_or(Error::NoHome)?;
        let mut search = env::var_os("PATH").unwrap_or_default();
        // Installing Rust adds this only to shells that are started later.
        if !search.is_empty() {
            search.push(":");
        }
        search.push(home.join(".cargo/bin"));
        Ok(Self {
            zsh: absolute("ZDOTDIR").unwrap_or_else(|| home.clone()),
            configuration: absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            search,
            temporary: absolute("TMPDIR").unwrap_or_else(|| "/var/tmp".into()),
            sdk: absolute("BASLER_FG_SDK_DIR"),
            sdk_parent: "/opt/Basler".into(),
            api: env::var("CAM_RECORDER_GITHUB_API")
                .unwrap_or_else(|_| "https://api.github.com".to_owned()),
            home,
        })
    }

    /// A program from the search path, which it also gets itself.
    pub fn command(&self, name: &str) -> Command {
        let mut command = Command::new(name);
        command.env("PATH", &self.search);
        command
    }

    pub fn has_program(&self, name: &str) -> bool {
        env::split_paths(&self.search).any(|directory| directory.join(name).is_file())
    }

    pub fn finds_commands_in(&self, directory: &Path) -> bool {
        env::split_paths(&self.search).any(|found| found == directory)
    }
}

/// The directory in a variable of the environment. The standard for these
/// variables says that relative paths are ignored.
pub(crate) fn absolute(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

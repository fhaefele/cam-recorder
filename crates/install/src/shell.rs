//! Tab completion and the search path in the startup files of the shells.
//!
//! Each file gets one block between two marks. The installation remembers its
//! exact text, so that a block which a person has changed is recognised and stays
//! as it is.

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Error, Shell,
    computer::Computer,
    disk::Disk,
    ownership::{exists, is_incomplete, read_text},
};

const BEGIN: &str = "# >>> cam-recorder >>>\n";
const END: &str = "# <<< cam-recorder <<<\n";
/// The commands that can write code for the completion of their arguments.
const COMPLETED: [&str; 2] = ["cam-recorder", "cam-recorder-viewer"];

/// What a shell should be set up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellSetup {
    pub shell: Shell,
    pub completion: bool,
    pub search_path: bool,
}

/// What the installer has written into the startup file of a shell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Block {
    pub shell: Shell,
    pub file: PathBuf,
    /// With the line break before it, if the installer had to add that.
    text: String,
    /// Whether the file did not exist before.
    is_new_file: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockState {
    Intact,
    Missing,
    /// A person has changed it, so the installer leaves it alone.
    Changed,
}

/// The startup file of a shell.
pub(crate) fn file(shell: Shell, computer: &Computer) -> PathBuf {
    match shell {
        Shell::Bash => computer.home.join(".bashrc"),
        Shell::Zsh => computer.zsh.join(".zshrc"),
        // Fish reads every file in there, so no file of the person is changed.
        Shell::Fish => computer.configuration.join("fish/conf.d/cam-recorder.fish"),
    }
}

impl Block {
    /// Describes the block for a file without changing it. A block that is
    /// already there is refused, unless `before` says that it is from here. Shells
    /// look in `commands`, where others can have programs too. The active version is
    /// in `programs`.
    pub fn new(
        setup: ShellSetup,
        computer: &Computer,
        commands: &Path,
        programs: &Path,
        before: Option<&Self>,
    ) -> Result<Self, Error> {
        let file = file(setup.shell, computer);
        let mut content = read(&file)?;
        let mut is_new_file = content.is_none();
        if let Some(before) = before {
            match before.state()? {
                BlockState::Intact => {
                    content = content.map(|content| without(&content, &before.text));
                    is_new_file = before.is_new_file;
                }
                BlockState::Missing => {}
                BlockState::Changed => return Err(before.changed()),
            }
        }
        let content = content.unwrap_or_default();
        let is_open = !content.is_empty() && !content.ends_with(b"\n");
        let block = Self {
            text: format!(
                "{}{}",
                if is_open { "\n" } else { "" },
                text(setup, commands, programs)?
            ),
            shell: setup.shell,
            file,
            is_new_file,
        };
        if count(&content, BEGIN.as_bytes()) > 0 {
            return Err(block.changed());
        }
        Ok(block)
    }

    /// What the lines are for.
    pub fn setup(&self) -> ShellSetup {
        ShellSetup {
            shell: self.shell,
            completion: self.text.contains(" self completion "),
            search_path: self.text.contains("$PATH"),
        }
    }

    fn changed(&self) -> Error {
        Error::ShellFile {
            path: self.file.clone(),
            problem: format!(
                "its lines between {:?} and {:?} are not those of this installation. Remove them \
                 first",
                BEGIN.trim(),
                END.trim()
            ),
        }
    }

    pub fn state(&self) -> Result<BlockState, Error> {
        let content = read(&self.file)?.unwrap_or_default();
        Ok(
            match (
                count(&content, BEGIN.as_bytes()),
                count(&content, self.text.as_bytes()),
            ) {
                (0, _) => BlockState::Missing,
                (1, 1) => BlockState::Intact,
                _ => BlockState::Changed,
            },
        )
    }

    /// Refuses something of somebody else where the file is written.
    pub fn check(&self) -> Result<(), Error> {
        let new = Disk::unfinished(&real(&self.file)?);
        if exists(&new) && !is_incomplete(&new) && !self.is_remnant(&new)? {
            return Err(Error::Unexpected(new));
        }
        Ok(())
    }

    /// Whether a file is what an interrupted change of the startup file left. It
    /// has either the lines or only what is left without them.
    fn is_remnant(&self, new: &Path) -> Result<bool, Error> {
        let current = read(&self.file)?.unwrap_or_default();
        Ok(
            read_text(new).is_ok_and(|found| match count(&current, BEGIN.as_bytes()) {
                0 => found == self.append_to(current),
                1 if count(&current, self.text.as_bytes()) == 1 => {
                    found == without(&current, &self.text)
                }
                _ => false,
            }),
        )
    }

    /// Replaces the file if it still has the content that was read.
    fn replace(&self, disk: &Disk, before: Option<&[u8]>, content: &[u8]) -> Result<(), Error> {
        let path = real(&self.file)?;
        let is_same = |path: &Path| fs::read(path).ok().as_deref() == before;
        let is_remnant = |new: &Path| self.is_remnant(new).unwrap_or(false);
        disk.replace_file(&path, content, is_same, is_remnant)
            .map_err(|error| match error {
                Error::Unexpected(found) if found == path => self.changed_now(),
                error => error,
            })
    }

    fn changed_now(&self) -> Error {
        Error::ShellFile {
            path: self.file.clone(),
            problem: "another program changed it at the same moment. Try again".to_owned(),
        }
    }

    /// Writes the block to the end of the file, which can be another one than when the
    /// block was made.
    pub fn write(&self, disk: &Disk) -> Result<(), Error> {
        let before = read(&self.file)?;
        let content = before.clone().unwrap_or_default();
        if count(&content, BEGIN.as_bytes()) > 0 {
            return Err(self.changed());
        }
        let content = self.append_to(content);
        if let Some(parent) = real(&self.file)?.parent() {
            disk.create_directories(parent)?;
        }
        self.replace(disk, before.as_deref(), &content)
    }

    fn append_to(&self, mut content: Vec<u8>) -> Vec<u8> {
        if !content.is_empty() && !content.ends_with(b"\n") && !self.text.starts_with('\n') {
            content.push(b'\n');
        }
        content.extend_from_slice(self.text.as_bytes());
        content
    }

    /// Removes the block unless a person has changed it. Everything that a person
    /// has written stays byte for byte.
    pub fn remove(&self, disk: &Disk) -> Result<BlockState, Error> {
        let state = self.state()?;
        let path = real(&self.file)?;
        disk.remove(&Disk::unfinished(&path), |new| {
            is_incomplete(new) || self.is_remnant(new).unwrap_or(false)
        })?;
        if state != BlockState::Intact {
            return Ok(state);
        }
        let before = read(&self.file)?.unwrap_or_default();
        let rest = without(&before, &self.text);
        if !rest.is_empty() || !self.is_new_file {
            self.replace(disk, Some(&before), &rest)?;
        } else if !disk.remove(&path, |path| {
            fs::read(path).is_ok_and(|found| found == before)
        })? {
            return Err(self.changed_now());
        }
        Ok(state)
    }
}

/// The startup files with lines of the installer that none of the blocks describes,
/// for example because the settings were lost.
pub(crate) fn unknown_blocks(computer: &Computer, known: &[Block]) -> Vec<PathBuf> {
    let files = Shell::ALL.into_iter().map(|shell| file(shell, computer));
    files
        .filter(|file| !known.iter().any(|block| block.file == *file))
        .filter(
            |file| matches!(read(file), Ok(Some(content)) if count(&content, BEGIN.as_bytes()) > 0),
        )
        .collect()
}

/// Whether the operator uses this shell, as far as that can be seen.
pub(crate) fn is_used(shell: Shell, computer: &Computer) -> bool {
    computer.has_program(&shell.to_string())
}

fn text(setup: ShellSetup, commands: &Path, programs: &Path) -> Result<String, Error> {
    let shown = |path: &Path, forbidden: &[char]| {
        let text = path.to_str().filter(|text| !text.contains(forbidden));
        text.map(str::to_owned).ok_or_else(|| Error::ShellFile {
            path: path.to_owned(),
            problem: "shells cannot use a directory with this name".to_owned(),
        })
    };
    let is_fish = setup.shell == Shell::Fish;
    let quoted = |text: &str| {
        let text = if is_fish {
            text.replace('\\', "\\\\").replace('\'', "\\'")
        } else {
            text.replace('\'', "'\\''")
        };
        format!("'{text}'")
    };
    let directory = shown(programs, &['\n'])?;
    let installer = quoted(&format!("{directory}/cam-recorder-install"));
    let mut lines = vec![format!(
        "# `{installer} uninstall` removes this. It leaves the lines alone if you change them."
    )];
    if setup.search_path {
        let directory = quoted(&shown(commands, &['\n', ':'])?);
        lines.push(if is_fish {
            format!("contains -- {directory} $PATH; or set -gx PATH {directory} $PATH")
        } else {
            format!(
                "case \":$PATH:\" in *:{directory}:*) ;; *) export PATH={directory}:\"$PATH\" ;; esac"
            )
        });
    }
    if setup.completion {
        if setup.shell == Shell::Zsh {
            // The function that registers completions exists only after this.
            lines.push(
                "(( $+functions[compdef] )) || { autoload -Uz compinit && compinit -i; }"
                    .to_owned(),
            );
        }
        // Every new shell runs this, so it must not start a program of somebody else.
        for name in COMPLETED {
            let command = quoted(&format!("{directory}/{name}"));
            let shell = setup.shell;
            lines.push(if is_fish {
                format!(
                    "status is-interactive; and test -x {command}; and {command} self completion \
                     {shell} 2>/dev/null | source"
                )
            } else {
                format!(
                    "if [ -x {command} ]; then eval \"$({command} self completion {shell} \
                     2>/dev/null)\"; fi"
                )
            });
        }
    }
    Ok(format!("{BEGIN}{}\n{END}", lines.join("\n")))
}

/// The content of a startup file, or `None` if there is none. Refuses what the
/// installer cannot replace safely.
fn read(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    let refuse = |problem: &str| Error::ShellFile {
        path: path.to_owned(),
        problem: problem.to_owned(),
    };
    match path.metadata() {
        Ok(found) if !found.is_file() => Err(refuse("it is not a file")),
        Ok(found) if found.uid() != rustix::process::geteuid().as_raw() => {
            Err(refuse("it belongs to another user"))
        }
        Ok(_) => fs::read(path)
            .map(Some)
            .map_err(|error| Error::disk("read", path, error)),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if path.symlink_metadata().is_ok() {
                Err(refuse("it is a link to a file that is missing"))
            } else {
                Ok(None)
            }
        }
        Err(error) => Err(Error::disk("read", path, error)),
    }
}

/// The file behind the links, as people have them who keep their settings in a
/// repository. Replacing the link itself would separate the two.
fn real(path: &Path) -> Result<PathBuf, Error> {
    match path.canonicalize() {
        Ok(real) => Ok(real),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(Error::disk("find", path, error)),
    }
}

fn count(content: &[u8], text: &[u8]) -> usize {
    positions(content, text).count()
}

fn positions(content: &[u8], text: &[u8]) -> impl Iterator<Item = usize> {
    content
        .windows(text.len())
        .enumerate()
        .filter(move |(_, window)| *window == text)
        .map(|(position, _)| position)
}

/// A line break that the installer has added before its lines stays if a person has
/// written something after them, because it now separates two lines of that person.
fn without(content: &[u8], text: &str) -> Vec<u8> {
    let Some(start) = positions(content, text.as_bytes()).next() else {
        return content.to_vec();
    };
    let after = &content[start + text.len()..];
    let is_needed = text.starts_with('\n') && !after.is_empty();
    [&content[..start + usize::from(is_needed)], after].concat()
}

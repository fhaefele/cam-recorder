use crate::Step;
use std::{
    fs::{File, TryLockError},
    io::{self, Write},
    path::Path,
};

/// What the outputs of a simulated board do, from everything that processes did
/// to it.
///
/// As on a real board, pulses and outputs continue when a process dies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Board {
    pub pulses_running: bool,
    pub acknowledgement_high: bool,
    /// Whether an output passes the pulses on to other devices.
    pub passes_pulses_on: bool,
    /// Whether the last process that opened the board has given it back.
    pub closed: bool,
    /// All changes and calls, oldest first. Of the frequent calls, which read
    /// images and levels, it has only those with a planned fault.
    pub log: Vec<String>,
}

pub(crate) const PULSES_ON: &str = "pulses on";
pub(crate) const PULSES_OFF: &str = "pulses off";
pub(crate) const ACKNOWLEDGEMENT_HIGH: &str = "acknowledgement high";
pub(crate) const CLOSED: &str = "closed";
pub(crate) const ACKNOWLEDGEMENT_LOW: &str = "acknowledgement low";
pub(crate) const PASSES_PULSES_ON: &str = "trigger output follows the pulses";
pub(crate) const TRIGGER_OUTPUT_LOW: &str = "trigger output low";

impl Board {
    /// Reads the file that a script names.
    pub fn read(path: &Path) -> io::Result<Self> {
        let mut board = Self::default();
        for line in std::fs::read_to_string(path)?.lines() {
            match line {
                PULSES_ON => board.pulses_running = true,
                PULSES_OFF => board.pulses_running = false,
                ACKNOWLEDGEMENT_HIGH => board.acknowledgement_high = true,
                ACKNOWLEDGEMENT_LOW => board.acknowledgement_high = false,
                PASSES_PULSES_ON => board.passes_pulses_on = true,
                TRIGGER_OUTPUT_LOW => board.passes_pulses_on = false,
                CLOSED => board.closed = true,
                _ => {}
            }
            if line == begun(Step::Open) {
                board.closed = false;
            }
            board.log.push(line.to_owned());
        }
        Ok(board)
    }

    /// Whether the pulses are off and both outputs are at ground.
    pub fn is_safe(&self) -> bool {
        !self.pulses_running && !self.acknowledgement_high && !self.passes_pulses_on
    }

    /// Number of calls of this step in the log, including failed attempts.
    pub fn calls(&self, step: Step) -> usize {
        let start = begun(step);
        self.log.iter().filter(|line| **line == start).count()
    }

    /// Whether this step was begun, by its name in [`Step`].
    pub fn has_begun(&self, step: Step) -> bool {
        self.log.contains(&begun(step))
    }
}

pub(crate) fn begun(step: Step) -> String {
    format!("begin {step:?}")
}

/// The board as one process sees it.
#[derive(Debug)]
pub(crate) struct Connection(Option<File>);

impl Connection {
    pub fn new(path: Option<&str>) -> io::Result<Self> {
        let open = |path| File::options().create(true).append(true).open(path);
        Ok(Self(path.map(open).transpose()?))
    }

    /// Notices that two processes use the board, which none should. The system ends the
    /// claim with the process.
    pub fn claim(&self) -> io::Result<()> {
        match self.0.as_ref().map(File::try_lock) {
            None | Some(Ok(())) => Ok(()),
            Some(Err(TryLockError::WouldBlock)) => {
                Err(io::Error::other("another process uses the simulated board"))
            }
            Some(Err(TryLockError::Error(error))) => Err(error),
        }
    }

    pub fn note(&self, line: &str) {
        if let Some(mut file) = self.0.as_ref() {
            // One write for each line, so that lines of two threads do not mix. A
            // test that misses a line fails.
            let _ = file.write_all(format!("{line}\n").as_bytes());
        }
    }
}

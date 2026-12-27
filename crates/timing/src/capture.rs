use std::{fmt, ops::Range};

/// Tells one start of the pulses from every other.
///
/// The program that asks for the start chooses the number. The process that owns the
/// cameras returns it with every group and every reading of a counter, so that evidence
/// which arrives late cannot count for a later capture.
///
/// This protects only a program that
///
/// - passes on the number that came with the data, and not the one that it expects, and
/// - never uses a number twice, also not after a restart of either process. Data from
///   before the restart may still arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CaptureId(pub u64);

impl fmt::Display for CaptureId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Evidence of another capture was refused. It has changed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtherCapture {
    pub expected: CaptureId,
    pub received: CaptureId,
}

impl fmt::Display for OtherCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { expected, received } = self;
        write!(
            f,
            "received data of capture {received} during capture {expected}"
        )
    }
}

impl std::error::Error for OtherCapture {}

impl CaptureId {
    pub(crate) fn accept(self, received: Self) -> Result<(), OtherCapture> {
        if received == self {
            Ok(())
        } else {
            Err(OtherCapture {
                expected: self,
                received,
            })
        }
    }
}

/// Groups in a row that one run has received.
///
/// Group numbers start again with every capture. So [`PulseRun::judge`] takes these groups
/// and no plain numbers, and refuses the ones of another capture. Only
/// [`PulseRun::observe`] hands them out, for one group at a time. Keep them with the images,
/// and join the first and the last ones of a segment with [`through`](Self::through).
///
/// [`PulseRun::judge`]: crate::PulseRun::judge
/// [`PulseRun::observe`]: crate::PulseRun::observe
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureGroups {
    capture: CaptureId,
    numbers: Range<u64>,
}

impl CaptureGroups {
    pub(crate) const fn one(capture: CaptureId, number: u64) -> Self {
        Self {
            capture,
            numbers: number..number + 1,
        }
    }

    pub const fn capture(&self) -> CaptureId {
        self.capture
    }

    /// Positions of the groups since the start of the pulses, from 0.
    pub const fn numbers(&self) -> Range<u64> {
        self.numbers.start..self.numbers.end
    }

    /// From the first of these groups to the last of the others. Without any group if
    /// the others end before these begin.
    pub fn through(self, last: &Self) -> Result<Self, OtherCapture> {
        self.capture.accept(last.capture)?;
        Ok(Self {
            numbers: self.numbers.start..last.numbers.end,
            ..self
        })
    }

    /// Those of the groups that come before the one with this number, for example before
    /// the [first doubtful one](crate::PairingFault::first_group).
    #[must_use]
    pub fn before(self, number: u64) -> Self {
        Self {
            numbers: self.numbers.start..self.numbers.end.min(number),
            ..self
        }
    }
}

/// Why a run did not take what it was given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused<E> {
    /// It belongs to another capture. The run goes on as if nothing had happened.
    OtherCapture(OtherCapture),
    /// It belongs to this capture and shows that something is wrong.
    Failed(E),
}

impl<E> From<OtherCapture> for Refused<E> {
    fn from(other: OtherCapture) -> Self {
        Self::OtherCapture(other)
    }
}

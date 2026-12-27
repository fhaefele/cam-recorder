//! Which parts of a file its objects use.

use super::{Result, Unreadable};
use crate::file::PinnedFile;
use std::{collections::BTreeMap, io, ops::Range, sync::Arc};

/// A file up to the end that it declares. After an interrupted change, more can
/// follow that is not part of it.
#[derive(Clone)]
pub(super) struct Allocated {
    file: Arc<PinnedFile>,
    declared_end: u64,
}

impl Allocated {
    /// Everything, for reading what the file declares.
    pub(super) fn whole(file: &Arc<PinnedFile>) -> Self {
        Self {
            file: file.clone(),
            declared_end: file.bytes(),
        }
    }

    pub(super) fn until(mut self, end: u64, recover: bool) -> Result<Self> {
        self.declared_end = end;
        if !recover && let Some(problem) = self.cut_off() {
            return Err(Unreadable(problem));
        }
        Ok(self)
    }

    pub(super) fn cut_off(&self) -> Option<String> {
        let end = self.declared_end;
        (end > self.file.bytes())
            .then(|| format!("the file was cut off, it should have {end} bytes"))
    }

    pub(super) fn end(&self) -> u64 {
        self.declared_end.min(self.file.bytes())
    }

    /// Inside the declared length, but missing some or all of its bytes.
    pub(super) fn cut_short(&self, address: u64, bytes: u64) -> bool {
        address
            .checked_add(bytes)
            .is_some_and(|end| end > self.file.bytes() && end <= self.declared_end)
    }

    /// A part of the file, if it is one.
    pub(super) fn part(&self, address: u64, bytes: u64) -> io::Result<Range<u64>> {
        let end = address.checked_add(bytes).filter(|&end| end <= self.end());
        Ok(address..end.ok_or(io::ErrorKind::UnexpectedEof)?)
    }

    pub(super) fn read(&self, address: u64, bytes: u64) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        self.read_into(address, bytes, &mut data)?;
        Ok(data)
    }

    pub(super) fn read_into(&self, address: u64, bytes: u64, data: &mut Vec<u8>) -> io::Result<()> {
        self.part(address, bytes)?;
        self.file.read_into(address, bytes, data)
    }
}

/// What uses a part of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Use {
    Structure,
    /// The values of the dataset with this address.
    Values(u64),
}

/// The used parts. No two of them can overlap, because a file has a place of its
/// own for everything. So a wrong address shows even if it leads to sound data.
#[derive(Default)]
pub(super) struct Extents(Vec<(Range<u64>, Use)>);

impl Extents {
    pub(super) fn add(&mut self, part: Range<u64>, used: Use) {
        if !part.is_empty() {
            self.0.push((part, used));
        }
    }

    pub(super) fn parts(&self) -> impl Iterator<Item = Range<u64>> {
        self.0.iter().map(|(part, _)| part.clone())
    }

    /// Everything that shares bytes with something else is in one of these
    /// pairs.
    pub(super) fn shared(&mut self) -> Vec<(Use, Use)> {
        self.0.sort_unstable_by_key(|(part, _)| part.start);
        let mut shared = Vec::new();
        // The one that reaches furthest, which can overlap more than the next.
        let mut furthest: Option<&(Range<u64>, Use)> = None;
        for next in &self.0 {
            if let Some((part, used)) = furthest {
                if next.0.start < part.end {
                    shared.push((*used, next.1));
                }
                if next.0.end <= part.end {
                    continue;
                }
            }
            furthest = Some(next);
        }
        shared
    }

    /// The first thing that each dataset shares bytes with, by the address of the
    /// dataset. Fails if two parts of the structure overlap.
    pub(super) fn partners(&mut self) -> Result<BTreeMap<u64, Use>> {
        let mut partners = BTreeMap::new();
        for pair in self.shared() {
            for (used, other) in [pair, (pair.1, pair.0)] {
                match (used, other) {
                    (Use::Structure, Use::Structure) => {
                        return Err("two HDF5 objects share a part of the file".into());
                    }
                    (Use::Structure, Use::Values(_)) => {}
                    (Use::Values(address), other) => {
                        partners.entry(address).or_insert(other);
                    }
                }
            }
        }
        Ok(partners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn everything_that_overlaps_is_named(parts in prop::collection::vec((0_u64..60, 0_u64..12), 0..12)) {
            let parts: Vec<_> = parts.into_iter().map(|(start, bytes)| start..start + bytes).collect();
            let mut extents = Extents::default();
            for (number, part) in (0..).zip(&parts) {
                extents.add(part.clone(), Use::Values(number));
            }
            let mut named: Vec<_> = extents.shared().into_iter().flat_map(|(a, b)| [a, b]).collect();
            named.sort_by_key(|used| match used {
                Use::Structure => u64::MAX,
                Use::Values(number) => *number,
            });
            named.dedup();
            let overlaps = |(index, part): (usize, &Range<u64>)| {
                let others = parts.iter().enumerate().filter(|(other, _)| *other != index);
                let mut others = others.filter(|(_, other)| !other.is_empty() && !part.is_empty());
                others.any(|(_, other)| other.start < part.end && part.start < other.end)
            };
            let expected = parts.iter().enumerate().filter(|part| overlaps(*part));
            let expected: Vec<_> = expected.map(|(index, _)| Use::Values(index as u64)).collect();
            prop_assert_eq!(named, expected);
        }
    }
}

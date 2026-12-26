//! How much may be read to describe a file.

use crate::container::Unreadable;

/// One text, column, attribute or block of the HDF5 structure.
pub(crate) const MAX_VALUE_BYTES: u64 = 4 << 20;
/// Everything that is read to describe one file.
pub(crate) const MAX_METADATA_BYTES: u64 = 64 << 20;

/// How much was read, and the first value that was too large.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetadataUse {
    pub bytes_read: u64,
    pub exhausted: bool,
    pub first_refusal: Option<RefusedValue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusedValue {
    pub requested_bytes: u64,
    pub available_bytes: u64,
}

impl MetadataUse {
    /// Must succeed before the memory for a value is allocated.
    pub(crate) fn reserve(&mut self, bytes: u64) -> Result<(), Unreadable> {
        if bytes > MAX_VALUE_BYTES {
            self.refuse(bytes);
            return Err("metadata value exceeds bounded inspection size".into());
        }
        self.reserve_parsed(bytes)
    }

    /// For what is made of values that are already in memory.
    pub(crate) fn reserve_parsed(&mut self, bytes: u64) -> Result<(), Unreadable> {
        if bytes <= MAX_METADATA_BYTES - self.bytes_read {
            self.bytes_read += bytes;
            return Ok(());
        }
        self.refuse(bytes);
        self.exhausted = true;
        Err("metadata exceeds bounded inspection budget".into())
    }

    fn refuse(&mut self, requested_bytes: u64) {
        let remaining = MAX_METADATA_BYTES - self.bytes_read;
        self.first_refusal.get_or_insert(RefusedValue {
            requested_bytes,
            available_bytes: remaining.min(MAX_VALUE_BYTES),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_is_too_large_costs_nothing_and_is_remembered() {
        let mut used = MetadataUse::default();
        assert!(used.reserve(MAX_VALUE_BYTES + 1).is_err());
        assert!(!used.exhausted);
        for _ in 0..16 {
            used.reserve(MAX_VALUE_BYTES).unwrap();
        }
        assert!(used.reserve(1).is_err());
        assert_eq!(
            used,
            MetadataUse {
                bytes_read: MAX_METADATA_BYTES,
                exhausted: true,
                first_refusal: Some(RefusedValue {
                    requested_bytes: MAX_VALUE_BYTES + 1,
                    available_bytes: MAX_VALUE_BYTES,
                }),
            }
        );
    }
}
